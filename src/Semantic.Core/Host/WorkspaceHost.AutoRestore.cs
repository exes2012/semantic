using Semantic.Core.Process;

namespace Semantic.Core;

/// <summary>
/// Outcome of automatic non-interactive <c>dotnet restore</c> attempted when opening an
/// unrestored .NET solution (e.g. a fresh git worktree with missing <c>obj/project.assets.json</c>).
/// </summary>
/// <param name="Attempted">True when auto-restore ran or attempted to acquire the lock.</param>
/// <param name="Succeeded">True when <c>dotnet restore</c> exited 0.</param>
/// <param name="DurationSeconds">Elapsed seconds for the restore attempt.</param>
/// <param name="Summary">Short human-readable outcome summary.</param>
/// <param name="Error">Optional concise failure/skip reason.</param>
public sealed record AutoRestoreInfo(
    bool Attempted,
    bool Succeeded,
    double DurationSeconds,
    string Summary,
    string? Error = null);

public sealed partial class WorkspaceHost
{
    private const int DefaultAutoRestoreTimeoutSeconds = 45;

    /// <summary>Gets the outcome of automatic <c>dotnet restore</c> (if attempted during load or reload).</summary>
    public AutoRestoreInfo? AutoRestore { get; private set; }

    /// <summary>
    /// True when initial workspace load ran with <c>allowAutoRestore=false</c> (e.g. a <c>preview</c> call)
    /// and encountered unrestored packages so the first non-preview call can trigger safe auto-restore.
    /// </summary>
    public bool DeferredAutoRestore { get; private set; }

    /// <summary>
    /// If the host started in deferred-auto-restore mode (to keep a <c>preview</c> call side-effect-free)
    /// and is currently degraded, performs a single safe auto-restore + reload now.
    /// </summary>
    /// <param name="ct">Cancellation token.</param>
    public async Task EnsureAutoRestoredIfDeferredAsync(CancellationToken ct = default)
    {
        await _reloadGate.WaitAsync(ct).ConfigureAwait(false);
        try
        {
            if (!DeferredAutoRestore || !Degraded)
            {
                return;
            }
            DeferredAutoRestore = false;
            await ReloadSolutionCoreAsync(Configuration, allowAutoRestore: true, ct).ConfigureAwait(false);
        }
        finally
        {
            _reloadGate.Release();
        }
    }

    private static bool IsAutoRestoreDisabledByEnv()
    {
        string? raw = Environment.GetEnvironmentVariable("SEMANTIC_AUTO_RESTORE");
        if (string.IsNullOrWhiteSpace(raw))
        {
            return false;
        }
        string trimmed = raw.Trim();
        return string.Equals(trimmed, "0", StringComparison.Ordinal) ||
            string.Equals(trimmed, "false", StringComparison.OrdinalIgnoreCase) ||
            string.Equals(trimmed, "no", StringComparison.OrdinalIgnoreCase);
    }

    private static TimeSpan ResolveAutoRestoreTimeout()
    {
        string? raw = Environment.GetEnvironmentVariable("SEMANTIC_AUTO_RESTORE_TIMEOUT_SEC");
        int secs = int.TryParse(raw, out int parsed) ? parsed : DefaultAutoRestoreTimeoutSeconds;
        return TimeSpan.FromSeconds(Math.Clamp(secs, 5, 180));
    }

    /// <summary>
    /// Runs a strictly non-interactive, <c>obj/</c>-only <c>dotnet restore</c> guarded by both
    /// <see cref="RunnerConcurrencyGate"/> and <see cref="SolutionBuildLock"/> so it never races
    /// with a parallel build and never prompts for credentials.
    /// </summary>
    private static async Task<AutoRestoreInfo?> TryAutoRestoreForUnrestoredSolutionAsync(
        string slnPath,
        string msbuildConfiguration,
        List<string> warnings,
        CancellationToken ct)
    {
        if (IsAutoRestoreDisabledByEnv())
        {
            return null;
        }

        var sw = Stopwatch.StartNew();
        using IDisposable? solutionLock = await SolutionBuildLock.TryAcquireAsync(
            slnPath, TimeSpan.FromMilliseconds(500), ct).ConfigureAwait(false);
        if (solutionLock is null)
        {
            sw.Stop();
            const string busyMsg = "Auto dotnet restore skipped: another build or restore holds the solution lock.";
            warnings.Add(busyMsg);
            await Console.Error.WriteLineAsync($"[restore] {busyMsg}").ConfigureAwait(false);
            return new AutoRestoreInfo(
                Attempted: true,
                Succeeded: false,
                DurationSeconds: Math.Round(sw.Elapsed.TotalSeconds, 1),
                Summary: busyMsg,
                Error: "lock_busy");
        }

        using IDisposable runnerLease = await RunnerConcurrencyGate.AcquireAsync(ct).ConfigureAwait(false);

        ProcessStartInfo psi = CreateAutoRestoreStartInfo(slnPath, msbuildConfiguration);
        TimeSpan timeout = ResolveAutoRestoreTimeout();
        TimeSpan pipeGrace = BoundedProcessRunner.ResolvePipeGrace();
        await Console.Error.WriteLineAsync(
            $"[restore] running bounded dotnet restore for '{slnPath}' (config={msbuildConfiguration}, timeout={timeout.TotalSeconds:F0}s) ...")
            .ConfigureAwait(false);
        BoundedProcessResult run;
        try
        {
            run = await BoundedProcessRunner.RunAsync(psi, timeout, pipeGrace, ct).ConfigureAwait(false);
        }
        catch (Exception ex) when (ex is InvalidOperationException or System.ComponentModel.Win32Exception or IOException)
        {
            sw.Stop();
            string failMsg = $"Auto dotnet restore failed to launch: {ex.Message}";
            warnings.Add(failMsg);
            await Console.Error.WriteLineAsync($"[restore] {failMsg}").ConfigureAwait(false);
            return new AutoRestoreInfo(
                Attempted: true,
                Succeeded: false,
                DurationSeconds: Math.Round(sw.Elapsed.TotalSeconds, 1),
                Summary: failMsg,
                Error: ex.Message);
        }

        sw.Stop();
        double dur = Math.Round(sw.Elapsed.TotalSeconds, 1);
        AutoRestoreInfo outcome = SummarizeAutoRestoreOutcome(run, timeout, dur, msbuildConfiguration);
        warnings.Add(outcome.Summary);
        await Console.Error.WriteLineAsync($"[restore] {outcome.Summary}").ConfigureAwait(false);
        return outcome;
    }

    private static ProcessStartInfo CreateAutoRestoreStartInfo(string slnPath, string msbuildConfiguration)
    {
        var psi = new ProcessStartInfo("dotnet")
        {
            WorkingDirectory = Path.GetDirectoryName(slnPath) ?? string.Empty,
            RedirectStandardOutput = true,
            RedirectStandardError = true,
            RedirectStandardInput = true,
            UseShellExecute = false,
            CreateNoWindow = true,
        };
        psi.ArgumentList.Add("restore");
        psi.ArgumentList.Add(slnPath);
        psi.ArgumentList.Add("--nologo");
        psi.ArgumentList.Add($"-p:Configuration={msbuildConfiguration}");
        psi.ArgumentList.Add("-p:NuGetInteractive=false");
        psi.ArgumentList.Add("-nr:false");
        psi.Environment["DOTNET_CLI_TELEMETRY_OPTOUT"] = "1";
        psi.Environment["NUGET_CLI_TELEMETRY_OPTOUT"] = "1";
        return psi;
    }

    private static AutoRestoreInfo SummarizeAutoRestoreOutcome(
        BoundedProcessResult run,
        TimeSpan timeout,
        double dur,
        string msbuildConfiguration)
    {
        if (run.TimedOut)
        {
            string msg = FormattableString.Invariant(
                $"Auto dotnet restore timed out after {timeout.TotalSeconds:F0}s (obj/ restore incomplete).");
            return new AutoRestoreInfo(true, false, dur, msg, "timeout");
        }

        if (run.ExitCode == 0)
        {
            string msg = FormattableString.Invariant(
                $"Auto dotnet restore succeeded in {dur:F1}s (obj/ restored for {msbuildConfiguration}).");
            return new AutoRestoreInfo(true, true, dur, msg);
        }

        string? firstError = run.Output
            .Split('\n')
            .Select(l => l.Trim())
            .FirstOrDefault(l => l.Contains(": error ", StringComparison.OrdinalIgnoreCase));
        if (firstError is { Length: > 240 })
        {
            firstError = firstError[..240] + "...";
        }
        string summary = firstError is null
            ? FormattableString.Invariant($"Auto dotnet restore failed (exit {run.ExitCode}) in {dur:F1}s.")
            : FormattableString.Invariant($"Auto dotnet restore failed (exit {run.ExitCode}): {firstError}");
        return new AutoRestoreInfo(true, false, dur, summary, firstError ?? $"exit {run.ExitCode}");
    }
}
