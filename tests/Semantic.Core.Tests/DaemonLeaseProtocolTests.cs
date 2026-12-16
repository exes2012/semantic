#pragma warning disable CS1591 // Test fixtures are executable contracts, not public library API.
using System.Diagnostics;
using System.IO.Pipes;
using System.Text;
using System.Text.Json;
using Semantic.Daemon;
using Xunit;

namespace Semantic.Core.Tests;

public sealed class DaemonLeaseProtocolTests
{
    private sealed class ManualTimeProvider(DateTimeOffset current) : TimeProvider
    {
        public override DateTimeOffset GetUtcNow() => current;
        public void Advance(TimeSpan duration) => current += duration;
    }

    [Fact]
    public void LeaseManagerDropsDeadPidAndRequestsShutdownAfterGrace()
    {
        var time = new ManualTimeProvider(DateTimeOffset.UtcNow);
        var alivePids = new HashSet<int> { 101 };
        var debugLogs = new List<string>();
        var leases = new DaemonLeaseManager(
            leaseTtl: TimeSpan.FromSeconds(90),
            idleTimeout: TimeSpan.FromMinutes(30),
            orphanGrace: TimeSpan.FromSeconds(120),
            time: time,
            isPidAlive: alivePids.Contains,
            debugLog: debugLogs.Add);

        Assert.False(leases.EverLeasedHub);
        Assert.Equal(1, leases.AcquireHub(101));
        Assert.Equal(1, leases.AcquireHub(101)); // idempotent per PID
        Assert.Equal(2, leases.AcquireHub(202));
        Assert.True(leases.EverLeasedHub);

        // Sweep drops dead PID 202 while keeping live PID 101 -> no shutdown.
        time.Advance(TimeSpan.FromSeconds(10));
        Assert.False(leases.SweepAndShouldStop(hasActiveBuilds: false));
        Assert.Equal(1, leases.ActiveHubCount);
        Assert.Contains(debugLogs, msg => msg.Contains("202", StringComparison.Ordinal));

        // PID 101 exits -> next sweep drops 101 and starts 120s grace timer.
        alivePids.Remove(101);
        time.Advance(TimeSpan.FromSeconds(10));
        Assert.False(leases.SweepAndShouldStop(hasActiveBuilds: false));
        Assert.Equal(0, leases.ActiveHubCount);

        // Just before grace expires -> must NOT stop.
        time.Advance(TimeSpan.FromSeconds(119));
        Assert.False(leases.SweepAndShouldStop(hasActiveBuilds: false));

        // Exactly at 120s grace -> shutdown requested.
        time.Advance(TimeSpan.FromSeconds(1));
        Assert.True(leases.SweepAndShouldStop(hasActiveBuilds: false));
    }

    [Fact]
    public void LeaseManagerCancelsGraceShutdownWhenNewLeaseArrives()
    {
        var time = new ManualTimeProvider(DateTimeOffset.UtcNow);
        var alivePids = new HashSet<int> { 101, 303 };
        var leases = new DaemonLeaseManager(
            leaseTtl: TimeSpan.FromSeconds(90),
            idleTimeout: TimeSpan.FromMinutes(30),
            orphanGrace: TimeSpan.FromSeconds(120),
            time: time,
            isPidAlive: alivePids.Contains,
            debugLog: _ => { });

        Assert.Equal(1, leases.AcquireHub(101));
        Assert.Equal(0, leases.ReleaseHub(101));

        time.Advance(TimeSpan.FromSeconds(100));
        Assert.False(leases.SweepAndShouldStop(hasActiveBuilds: false));

        // New hub connects before grace expires -> resets empty state.
        Assert.Equal(1, leases.AcquireHub(303));
        time.Advance(TimeSpan.FromSeconds(200));
        Assert.False(leases.SweepAndShouldStop(hasActiveBuilds: false));

        // Release 303 and wait full grace -> stops.
        Assert.Equal(0, leases.ReleaseHub(303));
        time.Advance(TimeSpan.FromSeconds(119));
        Assert.False(leases.SweepAndShouldStop(hasActiveBuilds: false));
        time.Advance(TimeSpan.FromSeconds(1));
        Assert.True(leases.SweepAndShouldStop(hasActiveBuilds: false));
    }

    [Fact]
    public void LeaseManagerKeepsIdleTimeoutPathWhenNeverLeased()
    {
        var time = new ManualTimeProvider(DateTimeOffset.UtcNow);
        var leases = new DaemonLeaseManager(
            leaseTtl: TimeSpan.FromSeconds(90),
            idleTimeout: TimeSpan.FromMinutes(30),
            orphanGrace: TimeSpan.FromSeconds(120),
            time: time,
            isPidAlive: _ => false,
            debugLog: _ => { });

        Assert.False(leases.EverLeasedHub);

        // Orphan grace duration must NOT stop a never-leased daemon.
        time.Advance(TimeSpan.FromMinutes(5));
        Assert.False(leases.SweepAndShouldStop(hasActiveBuilds: false));

        // Active build blocks idle shutdown and refreshes activity.
        time.Advance(TimeSpan.FromMinutes(25));
        Assert.False(leases.SweepAndShouldStop(hasActiveBuilds: true));

        // After active build completes, full 30m idle window applies cleanly.
        time.Advance(TimeSpan.FromMinutes(29));
        Assert.False(leases.SweepAndShouldStop(hasActiveBuilds: false));
        time.Advance(TimeSpan.FromMinutes(1));
        Assert.True(leases.SweepAndShouldStop(hasActiveBuilds: false));
    }

    [Fact]
    public void LeaseManagerBlocksShutdownWhileBuildIsActive()
    {
        var time = new ManualTimeProvider(DateTimeOffset.UtcNow);
        var leases = new DaemonLeaseManager(
            leaseTtl: TimeSpan.FromSeconds(90),
            idleTimeout: TimeSpan.FromMinutes(30),
            orphanGrace: TimeSpan.FromSeconds(120),
            time: time,
            isPidAlive: _ => true,
            debugLog: _ => { });

        Assert.Equal(1, leases.AcquireHub(101));
        Assert.Equal(0, leases.ReleaseHub(101));

        // Past orphan grace, active build still blocks shutdown.
        time.Advance(TimeSpan.FromSeconds(150));
        Assert.False(leases.SweepAndShouldStop(hasActiveBuilds: true));

        // Once build finishes, shutdown is requested immediately.
        Assert.True(leases.SweepAndShouldStop(hasActiveBuilds: false));
    }

    [Fact]
    public void LeaseManagerDetectsLiveAndExitedOsProcesses()
    {
        var debugLogs = new List<string>();
        Assert.True(DaemonLeaseManager.IsProcessAlive(Environment.ProcessId, debugLogs.Add));

        ProcessStartInfo psi = OperatingSystem.IsWindows()
            ? new ProcessStartInfo("cmd.exe", "/C exit 0") { UseShellExecute = false, CreateNoWindow = true }
            : new ProcessStartInfo("true") { UseShellExecute = false };
        using System.Diagnostics.Process child = System.Diagnostics.Process.Start(psi)
            ?? throw new InvalidOperationException("Failed to start probe process.");
        int deadPid = child.Id;
        child.WaitForExit();

        Assert.False(DaemonLeaseManager.IsProcessAlive(deadPid, debugLogs.Add));
        Assert.NotEmpty(debugLogs);
    }

    [Fact]
    public async Task RpcDispatcherHandlesLeaseAndReleaseAndTracksActiveCount()
    {
        string root = Path.Combine(Path.GetTempPath(), "semantic-lease-rpc-" + Guid.NewGuid().ToString("N"));
        Directory.CreateDirectory(root);
        try
        {
            string coreLibPath = typeof(object).Assembly.Location;
            string csprojPath = Path.Combine(root, "Probe.csproj");
            await File.WriteAllTextAsync(csprojPath, $"""
                <Project Sdk="Microsoft.NET.Sdk">
                  <PropertyGroup>
                    <TargetFramework>net8.0</TargetFramework>
                    <DisableImplicitFrameworkReferences>true</DisableImplicitFrameworkReferences>
                  </PropertyGroup>
                  <ItemGroup>
                    <Reference Include="System.Private.CoreLib"><HintPath>{coreLibPath}</HintPath></Reference>
                  </ItemGroup>
                </Project>
                """);
            await File.WriteAllTextAsync(Path.Combine(root, "Probe.cs"), "namespace Probe; public sealed class Item { }\n");
            string slnPath = Path.Combine(root, "Probe.sln");
            await File.WriteAllTextAsync(slnPath, """
                Microsoft Visual Studio Solution File, Format Version 12.00
                # Visual Studio Version 17
                Project("{FAE04EC0-301F-11D3-BF4B-00C04F79EFBC}") = "Probe", "Probe.csproj", "{11111111-1111-1111-1111-111111111111}"
                EndProject
                Global
                GlobalSection(SolutionConfigurationPlatforms) = preSolution
                Debug|Any CPU = Debug|Any CPU
                EndGlobalSection
                GlobalSection(ProjectConfigurationPlatforms) = postSolution
                {11111111-1111-1111-1111-111111111111}.Debug|Any CPU.ActiveCfg = Debug|Any CPU
                {11111111-1111-1111-1111-111111111111}.Debug|Any CPU.Build.0 = Debug|Any CPU
                EndGlobalSection
                EndGlobal
                """);

            using WorkspaceHost host = await WorkspaceHost.LoadAsync(slnPath, "Debug", allowAutoRestore: false);
            var time = new ManualTimeProvider(DateTimeOffset.UtcNow);
            var leases = new DaemonLeaseManager(
                TimeSpan.FromSeconds(90),
                TimeSpan.FromMinutes(30),
                TimeSpan.FromSeconds(120),
                time,
                pid => pid == Environment.ProcessId);

            string pipeName = "semantic-lease-test-" + Guid.NewGuid().ToString("N")[..16];
            using var serverCts = new CancellationTokenSource();
            var dispatcher = new RpcDispatcher(host, leases.RecordActivity, leases);
            await using var server = new NamedPipeRpcServer(pipeName, dispatcher, () => serverCts.Cancel());
            server.Start(serverCts.Token);

            var utf8NoBom = new UTF8Encoding(false);
            await using var client = new NamedPipeClientStream(".", pipeName, PipeDirection.InOut, PipeOptions.Asynchronous);
            await client.ConnectAsync(5000);
            using var reader = new StreamReader(client, utf8NoBom, leaveOpen: true);
            await using var writer = new StreamWriter(client, utf8NoBom, leaveOpen: true) { NewLine = "\n", AutoFlush = true };

            // Invalid hubPid returns error without setting EverLeasedHub.
            await writer.WriteLineAsync("""{"id":"bad","method":"lease","params":{"hubPid":0}}""");
            string? badResp = await reader.ReadLineAsync();
            Assert.NotNull(badResp);
            using (JsonDocument doc = JsonDocument.Parse(badResp!))
            {
                Assert.Equal("error", doc.RootElement.GetProperty("result").GetProperty("status").GetString());
            }
            Assert.False(leases.EverLeasedHub);

            // Valid lease registers PID and returns { ok: true, leases: 1 }.
            await writer.WriteLineAsync($$$"""{"id":"l1","method":"lease","params":{"hubPid":{{{Environment.ProcessId}}}}}""");
            string? leaseResp = await reader.ReadLineAsync();
            Assert.NotNull(leaseResp);
            using (JsonDocument doc = JsonDocument.Parse(leaseResp!))
            {
                JsonElement data = doc.RootElement.GetProperty("result").GetProperty("data");
                Assert.True(data.GetProperty("ok").GetBoolean());
                Assert.Equal(1, data.GetProperty("leases").GetInt32());
            }
            Assert.True(leases.EverLeasedHub);
            Assert.Equal(1, leases.ActiveHubCount);

            // Health reports leases=1.
            await writer.WriteLineAsync("""{"id":"h1","method":"health","params":{}}""");
            string? healthResp = await reader.ReadLineAsync();
            Assert.NotNull(healthResp);
            using (JsonDocument doc = JsonDocument.Parse(healthResp!))
            {
                Assert.Equal(1, doc.RootElement.GetProperty("result").GetProperty("data").GetProperty("leases").GetInt32());
            }

            // Release drops PID and returns { ok: true }.
            await writer.WriteLineAsync($$$"""{"id":"r1","method":"release","params":{"hubPid":{{{Environment.ProcessId}}}}}""");
            string? releaseResp = await reader.ReadLineAsync();
            Assert.NotNull(releaseResp);
            using (JsonDocument doc = JsonDocument.Parse(releaseResp!))
            {
                JsonElement data = doc.RootElement.GetProperty("result").GetProperty("data");
                Assert.True(data.GetProperty("ok").GetBoolean());
            }
            Assert.Equal(0, leases.ActiveHubCount);

            await serverCts.CancelAsync();
        }
        finally
        {
            try { if (Directory.Exists(root)) Directory.Delete(root, recursive: true); }
            catch (IOException) { }
            catch (UnauthorizedAccessException) { }
        }
    }
}

#pragma warning restore CS1591
