namespace Semantic.Core;

public sealed partial class WorkspaceHost
{
    private static Task<Semantic.Core.Process.DotnetRunOutcome> RunDotnetBoundedAsync(
        string verb, string target, string configuration, bool rebuild, string? filter, CancellationToken ct,
        bool noRestore = false, bool noBuild = false, int? timeoutSeconds = null) =>
        Semantic.Core.Process.DotnetRunner.RunBoundedAsync(
            verb, target, configuration, rebuild, filter, ct, noRestore, noBuild, timeoutSeconds);

    private static Task<Semantic.Core.Process.DotnetSoftRunOutcome> RunDotnetSoftBoundedAsync(
        string verb, string target, string configuration, bool rebuild, string? filter, CancellationToken ct,
        bool noRestore = false, bool noBuild = false, int? timeoutSeconds = null, TimeSpan? softTimeoutOverride = null) =>
        Semantic.Core.Process.DotnetRunner.RunSoftBoundedAsync(
            verb, target, configuration, rebuild, filter, ct, noRestore, noBuild, timeoutSeconds, softTimeoutOverride);

    private static Task<(int exitCode, List<string> important, string output)> RunDotnetAsync(
        string verb, string target, string configuration, bool rebuild, string? filter, CancellationToken ct,
        bool noRestore = false, bool noBuild = false) =>
        Semantic.Core.Process.DotnetRunner.RunAsync(verb, target, configuration, rebuild, filter, ct, noRestore, noBuild);

    private static ProcessStartInfo CreateDotnetStartInfo(string verb, string target,
        string configuration, bool rebuild, string? trxPath = null) =>
        Semantic.Core.Process.DotnetRunner.CreateStartInfo(verb, target, configuration, rebuild, trxPath);

    private static Task CaptureBuildLogAsync(System.Diagnostics.Process process, string logPath) =>
        Semantic.Core.Process.DotnetRunner.CaptureBuildLogAsync(process, logPath);

    /// <summary>Extracts compact failed-test descriptions from a TRX file.</summary>
    /// <param name="path">TRX file path.</param>
    public static IReadOnlyList<string> ParseTrxFailures(string path) =>
        Semantic.Core.Process.DotnetRunner.ParseTrxFailures(path);

    /// <summary>Builds the dotnet CLI argument list for a verb.</summary>
    /// <param name="verb">dotnet verb.</param>
    /// <param name="target">Solution or project path.</param>
    /// <param name="configuration">Active solution configuration.</param>
    /// <param name="rebuild">Whether to force a rebuild.</param>
    public static IReadOnlyList<string> BuildDotnetArguments(string verb, string target,
        string configuration, bool rebuild) =>
        Semantic.Core.Process.DotnetRunner.BuildArguments(verb, target, configuration, rebuild);
}
