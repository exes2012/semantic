#pragma warning disable CA1506 // The runner gate lease adds one collaborator to the already broad external-process contract.
namespace Semantic.Core.Process;

internal readonly record struct DotnetRunOutcome(
    int ExitCode,
    List<string> Important,
    string Output,
    bool TimedOut,
    bool PipeForceClosed);

internal readonly record struct DotnetSoftRunOutcome(
    bool StillRunning,
    DotnetRunOutcome? Completed,
    string? PartialOutput,
    List<string>? PartialImportant,
    double ElapsedSeconds,
    TimeSpan HardTimeout,
    RunningProcessHandle? BackgroundHandle,
    string? TrxPath);

internal static class DotnetRunner
{
    public static async Task<(int ExitCode, List<string> Important, string Output)> RunAsync(
        string verb, string target, string configuration, bool rebuild, string? filter, CancellationToken ct,
        bool noRestore = false, bool noBuild = false, int? timeoutSeconds = null)
    {
        DotnetRunOutcome outcome = await RunBoundedAsync(
            verb, target, configuration, rebuild, filter, ct, noRestore, noBuild, timeoutSeconds).ConfigureAwait(false);
        return (outcome.ExitCode, outcome.Important, outcome.Output);
    }

    public static async Task<DotnetRunOutcome> RunBoundedAsync(
        string verb, string target, string configuration, bool rebuild, string? filter, CancellationToken ct,
        bool noRestore = false, bool noBuild = false, int? timeoutSeconds = null)
    {
        using IDisposable? solutionLock = await SolutionBuildLock.AcquireAsync(target, ct).ConfigureAwait(false);
        using IDisposable runnerLease = await RunnerConcurrencyGate.AcquireAsync(ct).ConfigureAwait(false);
        string? trxPath = verb == "test"
            ? Path.Combine(Path.GetTempPath(), $"semantic-{Guid.NewGuid():N}.trx") : null;
        ProcessStartInfo psi = CreateStartInfo(verb, target, configuration, rebuild, trxPath, filter, noRestore, noBuild);
        TimeSpan timeout = BoundedProcessRunner.ResolveTimeout(timeoutSeconds);
        TimeSpan pipeGrace = BoundedProcessRunner.ResolvePipeGrace();
        BoundedProcessResult run = await BoundedProcessRunner.RunAsync(psi, timeout, pipeGrace, ct).ConfigureAwait(false);
        return FinalizeRunOutcome(run, trxPath);
    }

    public static async Task<DotnetSoftRunOutcome> RunSoftBoundedAsync(
        string verb, string target, string configuration, bool rebuild, string? filter, CancellationToken ct,
        bool noRestore = false, bool noBuild = false, int? timeoutSeconds = null, TimeSpan? softTimeoutOverride = null)
    {
        IDisposable? solutionLock = await SolutionBuildLock.AcquireAsync(target, ct).ConfigureAwait(false);
        IDisposable? runnerLease = null;
        try
        {
            runnerLease = await RunnerConcurrencyGate.AcquireAsync(ct).ConfigureAwait(false);
        }
        catch
        {
            solutionLock?.Dispose();
            throw;
        }

        string? trxPath = verb == "test"
            ? Path.Combine(Path.GetTempPath(), $"semantic-{Guid.NewGuid():N}.trx") : null;
        ProcessStartInfo psi = CreateStartInfo(verb, target, configuration, rebuild, trxPath, filter, noRestore, noBuild);
        TimeSpan hardTimeout = BoundedProcessRunner.ResolveTimeout(timeoutSeconds);
        TimeSpan softTimeout = softTimeoutOverride ?? BoundedProcessRunner.ResolveSoftTimeout();
        TimeSpan pipeGrace = BoundedProcessRunner.ResolvePipeGrace();

        SoftBoundedProcessResult soft = await BoundedProcessRunner.RunSoftBoundedAsync(
            psi, softTimeout, hardTimeout, pipeGrace, runnerLease, solutionLock, ct).ConfigureAwait(false);

        if (soft.StillRunning)
        {
            string partial = soft.PartialOutput ?? string.Empty;
            return new DotnetSoftRunOutcome(
                StillRunning: true,
                Completed: null,
                PartialOutput: partial,
                PartialImportant: ExtractImportantLines(partial),
                ElapsedSeconds: soft.ElapsedSeconds,
                HardTimeout: hardTimeout,
                BackgroundHandle: soft.Handle,
                TrxPath: trxPath);
        }

        DotnetRunOutcome completed = FinalizeRunOutcome(soft.Completed!.Value, trxPath);
        return new DotnetSoftRunOutcome(
            StillRunning: false,
            Completed: completed,
            PartialOutput: null,
            PartialImportant: null,
            ElapsedSeconds: soft.ElapsedSeconds,
            HardTimeout: hardTimeout,
            BackgroundHandle: null,
            TrxPath: null);
    }

    public static DotnetRunOutcome FinalizeRunOutcome(BoundedProcessResult run, string? trxPath)
    {
        string output = run.Output;
        List<string> important = ExtractImportantLines(output);
        if (trxPath is not null && File.Exists(trxPath))
        {
            important.InsertRange(0, ParseTrxFailures(trxPath));
            try
            {
                File.Delete(trxPath);
            }
            catch (IOException)
            {
                // Best-effort cleanup: a stale test report must not hide the test result.
            }
            catch (UnauthorizedAccessException)
            {
                // Best-effort cleanup: a stale test report must not hide the test result.
            }
        }
        return new DotnetRunOutcome(run.ExitCode, important, output, run.TimedOut, run.PipeForceClosed);
    }

    public static List<string> ExtractImportantLines(string output) =>
        output.Split('\n').Select(line => line.Trim()).Where(line =>
            line.Contains(": error ", StringComparison.OrdinalIgnoreCase) ||
            line.StartsWith("error ", StringComparison.OrdinalIgnoreCase) ||
            line.Contains(": warning ", StringComparison.OrdinalIgnoreCase) ||
            line.Contains("Warning(s)", StringComparison.OrdinalIgnoreCase) ||
            line.Contains("Error(s)", StringComparison.OrdinalIgnoreCase) ||
            line.Contains("Build succeeded", StringComparison.OrdinalIgnoreCase) ||
            line.Contains("Build FAILED", StringComparison.OrdinalIgnoreCase) ||
            line.Contains("Passed!", StringComparison.OrdinalIgnoreCase) ||
            line.Contains("Failed!", StringComparison.OrdinalIgnoreCase) ||
            line.Contains("Time Elapsed", StringComparison.OrdinalIgnoreCase)).Distinct().Take(100).ToList();

    public static IReadOnlyList<string> ParseTrxFailures(string path)
    {
        try
        {
            XDocument document = XDocument.Load(path);
            return document.Descendants().Where(element => element.Name.LocalName == "UnitTestResult" &&
                    string.Equals((string?)element.Attribute("outcome"), "Failed", StringComparison.OrdinalIgnoreCase))
                .Select(element =>
                {
                    string name = (string?)element.Attribute("testName") ?? "unknown test";
                    string? message = element.Descendants()
                        .FirstOrDefault(item => item.Name.LocalName == "Message")?.Value.Trim();
                    return $"FAILED {name}: {Clip(message ?? "No failure message.", 500)}";
                }).Distinct().Take(100).ToArray();
        }
        catch (System.Xml.XmlException ex)
        {
            return new[] { $"TRX parse failed: {ex.Message}" };
        }
        catch (IOException ex)
        {
            return new[] { $"TRX parse failed: {ex.Message}" };
        }
    }

    /// <summary>Builds the dotnet CLI argument list for a verb.</summary>
    /// <remarks>
    /// <c>restore</c> does not accept <c>-c</c>. Repositories whose target framework is selected by
    /// configuration — such as multi-version plugin builds — restore into the wrong intermediate
    /// directory without the MSBuild property and fail with NU1201.
    /// </remarks>
    /// <param name="verb">dotnet verb.</param>
    /// <param name="target">Solution or project path.</param>
    /// <param name="configuration">Active solution configuration.</param>
    /// <param name="rebuild">Whether to force a rebuild.</param>
    /// <param name="trxPath">Optional TRX log path for <c>test</c>.</param>
    /// <param name="filter">Optional <c>dotnet test --filter</c> expression.</param>
    /// <param name="noRestore">Pass <c>--no-restore</c> to skip NuGet restore.</param>
    /// <param name="noBuild">Pass <c>--no-build</c> on <c>dotnet test</c>.</param>
    public static IReadOnlyList<string> BuildArguments(string verb, string target,
        string configuration, bool rebuild, string? trxPath = null, string? filter = null,
        bool noRestore = false, bool noBuild = false)
    {
        var arguments = new List<string> { verb, target, "--nologo" };
        if (verb == "restore")
        {
            arguments.Add($"-p:Configuration={configuration}");
        }
        else
        {
            arguments.Add("-c");
            arguments.Add(configuration);
        }
        if (rebuild) arguments.Add("-t:Rebuild");
        AddMsBuildFlags(arguments, verb, noRestore, noBuild);
        AddTestFlags(arguments, verb, trxPath, filter, noBuild);
        return arguments;
    }

    private static void AddMsBuildFlags(List<string> arguments, string verb, bool noRestore, bool noBuild)
    {
        if (noRestore && verb is "build" or "test") arguments.Add("--no-restore");
        if (verb is "build" or "restore" || (verb == "test" && !noBuild))
        {
            arguments.Add("-nr:false");
        }
        if (verb is "build" or "test" && !noBuild)
        {
            string binlogDir = Path.Combine(
                Environment.GetFolderPath(Environment.SpecialFolder.LocalApplicationData),
                "semantic", "artifacts");
            Directory.CreateDirectory(binlogDir);
            arguments.Add($"-bl:{Path.Combine(binlogDir, Guid.NewGuid().ToString("N") + ".binlog")}");
        }
    }

    private static void AddTestFlags(List<string> arguments, string verb, string? trxPath, string? filter, bool noBuild)
    {
        if (verb != "test") return;
        if (noBuild) arguments.Add("--no-build");
        if (trxPath is not null)
        {
            arguments.Add("--logger");
            arguments.Add($"trx;LogFileName={trxPath}");
        }
        if (!string.IsNullOrWhiteSpace(filter))
        {
            arguments.Add("--filter");
            arguments.Add(filter);
        }
    }

    public static ProcessStartInfo CreateStartInfo(string verb, string target,
        string configuration, bool rebuild, string? trxPath = null, string? filter = null,
        bool noRestore = false, bool noBuild = false)
    {
        var psi = new ProcessStartInfo("dotnet")
        {
            RedirectStandardOutput = true,
            RedirectStandardError = true,
            UseShellExecute = false,
        };
        foreach (string argument in BuildArguments(verb, target, configuration, rebuild, trxPath, filter, noRestore, noBuild))
            psi.ArgumentList.Add(argument);
        return psi;
    }

    public static async Task CaptureBuildLogAsync(System.Diagnostics.Process process, string logPath)
    {
        try
        {
            Task<string> stdout = process.StandardOutput.ReadToEndAsync();
            Task<string> stderr = process.StandardError.ReadToEndAsync();
            await process.WaitForExitAsync().ConfigureAwait(false);
            await File.WriteAllTextAsync(logPath, (await stdout.ConfigureAwait(false)) + Environment.NewLine + (await stderr.ConfigureAwait(false))).ConfigureAwait(false);
        }
        catch (Exception ex) when (ex is ObjectDisposedException or InvalidOperationException or IOException)
        {
            await Console.Error.WriteLineAsync($"[build-log] capture stopped for '{logPath}': {ex.Message}").ConfigureAwait(false);
        }
    }

    private static string Clip(string text, int max) => text.Length <= max ? text : text[..max] + "…";
}
