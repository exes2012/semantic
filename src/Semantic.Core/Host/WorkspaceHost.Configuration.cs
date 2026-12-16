#pragma warning disable CA1506 // Configuration discovery and resource cleanup coordinate MSBuild, MEF, and analyzer contexts.
namespace Semantic.Core;

public sealed partial class WorkspaceHost
{
    private static string DetectDefaultConfiguration(string slnPath)
    {
        string text = File.ReadAllText(slnPath);
        string solutionDirectory = Path.GetDirectoryName(slnPath)!;
        string overridePath = SolutionManifest.ResolveOverridePath(solutionDirectory);
        if (File.Exists(overridePath))
        {
            try
            {
                using JsonDocument json = JsonDocument.Parse(File.ReadAllText(overridePath));
                if (json.RootElement.TryGetProperty("configuration", out JsonElement configured) &&
                    !string.IsNullOrWhiteSpace(configured.GetString()))
                    return configured.GetString()!;
            }
            catch (JsonException ex)
            {
                Console.Error.WriteLine($"[config] ignoring invalid '{overridePath}': {ex.Message}");
            }
        }
        IReadOnlyList<string> configurations = SolutionConfigurationDiscovery.Parse(text);
        List<string> binDirectories = FindBinDirectories(solutionDirectory);
        Dictionary<string, DateTime> timestamps = configurations.ToDictionary(configuration => configuration, configuration =>
            binDirectories
                .Select(bin => Path.Combine(bin, configuration))
                .Where(Directory.Exists)
                .SelectMany(BuildOutputs)
                .Select(File.GetLastWriteTimeUtc).DefaultIfEmpty(DateTime.MinValue).Max(),
            StringComparer.OrdinalIgnoreCase);
        return timestamps.Values.Any(timestamp => timestamp > DateTime.MinValue)
            ? SolutionConfigurationDiscovery.SelectDefault(configurations, configuration => timestamps[configuration])
            : SolutionConfigurationDiscovery.SelectDefault(configurations);
    }

    private static readonly Lazy<MefHostServices> SharedHostServices = new(() => MefHostServices.Create(
        MefHostServices.DefaultAssemblies.Concat(
        [
            Assembly.Load("Microsoft.CodeAnalysis.CSharp.Workspaces"),
            Assembly.Load("Microsoft.CodeAnalysis.Features"),
            Assembly.Load("Microsoft.CodeAnalysis.CSharp.Features"),
        ])));

    private static string MsBuildConfiguration(string entryPoint, string configuration)
    {
        if (!entryPoint.EndsWith(".sln", StringComparison.OrdinalIgnoreCase)) return configuration;
        try
        {
            return Workspace.SolutionConfigurationMap.ProjectConfiguration(File.ReadAllText(entryPoint), configuration)
                ?? configuration;
        }
        catch (Exception ex) when (ex is IOException or UnauthorizedAccessException)
        {
            Console.Error.WriteLine($"[load] solution configuration map unreadable, using '{configuration}': {ex.Message}");
            return configuration;
        }
    }

    private static TimeSpan LoadTimeout =>
        int.TryParse(Environment.GetEnvironmentVariable("SEMANTIC_LOAD_TIMEOUT_SECONDS"), out int seconds) && seconds > 0
            ? TimeSpan.FromSeconds(seconds)
            : TimeSpan.FromSeconds(180);

    private const int MaxBinSearchDepth = 6;
    private static readonly HashSet<string> _notProjectDirectories = new(StringComparer.OrdinalIgnoreCase)
        { "node_modules", ".git", ".worktrees", ".vs", ".idea", "obj", "packages", "TestResults" };
    private static readonly EnumerationOptions _shallow = new() { IgnoreInaccessible = true, RecurseSubdirectories = false };

    private static List<string> FindBinDirectories(string root)
    {
        var found = new List<string>();
        var pending = new Stack<(string Path, int Depth)>();
        pending.Push((root, 0));
        while (pending.Count > 0)
        {
            (string directory, int depth) = pending.Pop();
            foreach (string child in Directory.EnumerateDirectories(directory, "*", _shallow))
            {
                string name = Path.GetFileName(child);
                if (string.Equals(name, "bin", StringComparison.OrdinalIgnoreCase)) found.Add(child);
                else if (depth < MaxBinSearchDepth && !_notProjectDirectories.Contains(name)) pending.Push((child, depth + 1));
            }
        }
        return found;
    }

    private static IEnumerable<string> BuildOutputs(string configurationDirectory) =>
        new[] { configurationDirectory }.Concat(Directory.EnumerateDirectories(configurationDirectory, "*", _shallow))
            .SelectMany(directory => Directory.EnumerateFiles(directory, "*.dll", _shallow)
                .Concat(Directory.EnumerateFiles(directory, "*.exe", _shallow)));

    private int _disposed;

    /// <summary>Releases workspace, index store, running builds, and analyzer resources.</summary>
    public void Dispose()
    {
        if (Interlocked.Exchange(ref _disposed, 1) != 0) return;
        StopAndDisposeBuilds();
        _indexStore.Dispose();
        _workspace.Dispose();
        foreach (Microsoft.CodeAnalysis.Workspace workspace in _retiredWorkspaces) workspace.Dispose();
        _codeFixProviders.Clear();
        foreach (AnalyzerLoadContext context in _analyzerLoadContexts.Values) context.Unload();
        _analyzerLoadContexts.Clear();
        _reloadGate.Dispose();
        _transactionGate.Dispose();
        _mutationGate.Dispose();
    }
}
