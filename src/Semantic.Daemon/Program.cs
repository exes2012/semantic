#pragma warning disable CA1506 // Daemon entrypoint coordinates WorkspaceHost, NamedPipeRpcServer, watcher, registry, and idle lifecycle.
using System.Diagnostics;
using Semantic.Core;
using Semantic.Daemon;

string? logArg = args.FirstOrDefault(a => a.StartsWith("--log=", StringComparison.Ordinal));
StreamWriter? daemonLog = null;
if (logArg is not null)
{
    string logPath = logArg["--log=".Length..];
    string? logDir = Path.GetDirectoryName(Path.GetFullPath(logPath));
    if (!string.IsNullOrEmpty(logDir)) Directory.CreateDirectory(logDir);
    daemonLog = new StreamWriter(new FileStream(logPath, FileMode.Append, FileAccess.Write, FileShare.ReadWrite))
    {
        AutoFlush = true,
    };
    Console.SetOut(daemonLog);
    Console.SetError(daemonLog);
}

string slnPath = args.ElementAtOrDefault(0)
    ?? Environment.GetEnvironmentVariable("SEMANTIC_SLN")
    ?? throw new InvalidOperationException("No solution specified. Pass a .sln path or set SEMANTIC_SLN.");
slnPath = Path.GetFullPath(slnPath);
string? configuration = args.Skip(1).FirstOrDefault(a => !a.StartsWith("--", StringComparison.Ordinal));
bool allowAutoRestore = !args.Any(a => string.Equals(a, "--no-auto-restore", StringComparison.OrdinalIgnoreCase));
string slnHash = DaemonRegistry.HashSolution(slnPath);

using DaemonInstanceLock? instanceLock = DaemonInstanceLock.TryAcquire(slnHash);
if (instanceLock is null)
{
    await Console.Error.WriteLineAsync($"[daemon] another daemon already owns Local\\semantic-v2-{slnHash}; exiting cleanly.");
    if (daemonLog is not null) await daemonLog.DisposeAsync();
    return;
}

using var shutdownCts = new CancellationTokenSource();
Console.CancelKeyPress += (_, e) =>
{
    e.Cancel = true;
    shutdownCts.Cancel();
};
AppDomain.CurrentDomain.ProcessExit += (_, _) =>
{
    DaemonRegistry.Unregister(slnPath);
    DaemonStartup.ClearLoading(slnPath, Environment.ProcessId);
};

await Console.Error.WriteLineAsync($"[daemon] loading {slnPath} ...");
DaemonStartup.MarkLoading(slnPath, Environment.ProcessId);

WorkspaceHost host;
try
{
    host = await WorkspaceHost.LoadAsync(slnPath, configuration, allowAutoRestore, shutdownCts.Token);
}
catch
{
    DaemonStartup.ClearLoading(slnPath, Environment.ProcessId);
    throw;
}

await Console.Error.WriteLineAsync(
    $"[daemon] warm in {host.LoadSeconds:F1}s  config={host.Configuration}  warnings={host.LoadWarnings.Count}  projects={host.ProjectCount}");

TimeSpan idleTimeout = TimeSpan.FromMinutes(
    double.TryParse(Environment.GetEnvironmentVariable("SEMANTIC_IDLE_TIMEOUT_MINUTES"), out double idleMinutes) && idleMinutes > 0
        ? idleMinutes
        : 30);
TimeSpan orphanGrace = DaemonLeaseManager.ResolveOrphanGrace();
var leases = new DaemonLeaseManager(TimeSpan.FromSeconds(90), idleTimeout, orphanGrace);

string pipeName = DaemonRegistry.PipeName(slnPath);
string buildId = DaemonRegistry.ComputeBuildId(typeof(RpcDispatcher).Assembly.Location);

var dispatcher = new RpcDispatcher(host, leases.RecordActivity, leases);
await using var server = new NamedPipeRpcServer(pipeName, dispatcher, () => shutdownCts.Cancel());

// Bind the named pipe listener BEFORE publishing the registry file or clearing the loading marker.
server.Start(shutdownCts.Token);
DaemonRegistry.Register(slnPath, host.Configuration, pipeName, buildId);
DaemonStartup.ClearLoading(slnPath, Environment.ProcessId);
await Console.Error.WriteLineAsync($"[daemon] listening \\\\.\\pipe\\{pipeName}  sln-hash={DaemonRegistry.HashSolution(slnPath)}");

_ = Task.Run(async () =>
{
    var started = Stopwatch.StartNew();
    try
    {
        await host.WarmIndexesAsync(shutdownCts.Token);
        await Console.Error.WriteLineAsync($"[daemon] indexes warm in {started.Elapsed.TotalMilliseconds:F0}ms");
    }
    catch (OperationCanceledException) { }
#pragma warning disable CA1031 // Background warm-up failures are logged to stderr without killing the daemon.
    catch (Exception ex)
    {
        await Console.Error.WriteLineAsync($"[daemon] index warm-up failed: {ex.GetType().Name}: {ex.Message}");
    }
#pragma warning restore CA1031
});

TimeSpan sweepInterval = DaemonLifecycle.ComputeSweepInterval(idleTimeout, orphanGrace);
using var lifecycle = DaemonLifecycle.CreateLifecycleTimer(host, dispatcher, leases, idleTimeout, orphanGrace, sweepInterval, shutdownCts);

using var watcher = new WorkspaceFileWatcher(
    Path.GetDirectoryName(slnPath)!,
    host,
    () => DaemonRegistry.Register(slnPath, host.Configuration, pipeName, buildId));

try
{
    await Task.Delay(Timeout.InfiniteTimeSpan, shutdownCts.Token);
}
catch (OperationCanceledException) { }
finally
{
    lifecycle.Change(Timeout.InfiniteTimeSpan, Timeout.InfiniteTimeSpan);
    watcher.Dispose();
    await server.DisposeAsync();
    host.IndexStore.SaveCacheNow();
    DaemonRegistry.Unregister(slnPath);
    DaemonStartup.ClearLoading(slnPath, Environment.ProcessId);
    host.Dispose();
    if (daemonLog is not null) await daemonLog.DisposeAsync();
}

#pragma warning restore CA1506

internal static class DaemonLifecycle
{
    public static TimeSpan ComputeSweepInterval(TimeSpan idleTimeout, TimeSpan orphanGrace)
    {
        TimeSpan interval = DaemonLeaseManager.HubSweepInterval;
        if (orphanGrace < TimeSpan.FromSeconds(20))
        {
            double ms = Math.Clamp(orphanGrace.TotalMilliseconds / 4.0, 100.0, interval.TotalMilliseconds);
            interval = TimeSpan.FromMilliseconds(ms);
        }
        if (idleTimeout < TimeSpan.FromSeconds(40))
        {
            double ms = Math.Clamp(idleTimeout.TotalMilliseconds / 4.0, 100.0, interval.TotalMilliseconds);
            interval = TimeSpan.FromMilliseconds(ms);
        }
        return interval;
    }

    public static Timer CreateLifecycleTimer(
        WorkspaceHost host,
        RpcDispatcher dispatcher,
        DaemonLeaseManager leases,
        TimeSpan idleTimeout,
        TimeSpan orphanGrace,
        TimeSpan sweepInterval,
        CancellationTokenSource shutdownCts)
    {
        int sweeping = 0;
        return new Timer(_ =>
        {
            if (Interlocked.Exchange(ref sweeping, 1) != 0) return;
            try
            {
                bool activeBuilds = host.HasActiveBuilds || dispatcher.InFlightCount > 0;
                if (!leases.SweepAndShouldStop(activeBuilds)) return;

                string reason = leases.EverLeasedHub
                    ? FormattableString.Invariant($"all hub leases empty for >= {orphanGrace.TotalSeconds:F0}s")
                    : $"idle timeout ({idleTimeout})";
                Console.Error.WriteLine($"[daemon] {reason}; stopping");
                try
                {
                    shutdownCts.Cancel();
                }
                catch (ObjectDisposedException ex)
                {
                    Console.Error.WriteLine($"[daemon] shutdown signal skipped: {ex.Message}");
                }
            }
#pragma warning disable CA1031 // Keep periodic sweep alive and diagnostic on unexpected failures.
            catch (Exception ex)
            {
                Console.Error.WriteLine($"[daemon] lifecycle sweep error: {ex.GetType().Name}: {ex.Message}");
            }
#pragma warning restore CA1031
            finally
            {
                Interlocked.Exchange(ref sweeping, 0);
            }
        }, null, sweepInterval, sweepInterval);
    }
}
