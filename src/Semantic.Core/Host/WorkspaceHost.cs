#pragma warning disable CA1506 // Workspace loading coordinates MSBuild, pooled references, incremental index store, and degraded fallback.
using Semantic.Core.Indexing;
using Semantic.Core.Workspace;

namespace Semantic.Core;

/// <summary>Warm Roslyn workspace host for a single .NET solution or project.</summary>
public sealed partial class WorkspaceHost : IDisposable
{
    private static readonly SymbolDisplayFormat _signatureFormat = SymbolDisplayFormat.MinimallyQualifiedFormat
        .WithMemberOptions(SymbolDisplayMemberOptions.IncludeParameters
                           | SymbolDisplayMemberOptions.IncludeType
                           | SymbolDisplayMemberOptions.IncludeContainingType
                           | SymbolDisplayMemberOptions.IncludeModifiers);

    private static readonly UTF8Encoding _utf8NoBom = new(encoderShouldEmitUTF8Identifier: false);

    private Microsoft.CodeAnalysis.Workspace _workspace;
    private const int RetainedWorkspaceCount = 1;

    private readonly List<Microsoft.CodeAnalysis.Workspace> _retiredWorkspaces = [];
    private readonly SemaphoreSlim _reloadGate = new(1, 1);
    private readonly object _solutionGate = new();
    private readonly ConcurrentDictionary<string, SemaphoreSlim> _fileLocks = new(StringComparer.OrdinalIgnoreCase);
    private readonly ConcurrentDictionary<string, IReadOnlyList<CodeFixProvider>> _codeFixProviders =
        new(StringComparer.OrdinalIgnoreCase);
    private readonly ConcurrentDictionary<string, AnalyzerLoadContext> _analyzerLoadContexts =
        new(StringComparer.OrdinalIgnoreCase);
    private readonly ConcurrentDictionary<string, (long Epoch, ISymbol? Symbol, SyntaxNode? Node)> _resolveCache =
        new(StringComparer.Ordinal);
    private readonly ConcurrentDictionary<string, (long Epoch, Task<DiagnosticReport> Task)> _diagnosticsCache =
        new(StringComparer.OrdinalIgnoreCase);
    private readonly ConcurrentDictionary<string, (long LastWriteTicks, long Length)> _knownFileStamps =
        new(StringComparer.OrdinalIgnoreCase);
    private readonly ConcurrentDictionary<string, byte> _pendingDiskSync = new(StringComparer.OrdinalIgnoreCase);
    private readonly DocumentIndexStore _indexStore;

    private Solution _solution;
    private long _solutionEpoch = 1;

    /// <summary>Gets the canonical solution path.</summary>
    public string SolutionPath { get; }
    /// <summary>Gets the active solution configuration.</summary>
    public string Configuration { get; private set; }
    /// <summary>Gets the solution load duration in seconds.</summary>
    public double LoadSeconds { get; }
    /// <summary>Gets non-fatal solution load warnings.</summary>
    public IReadOnlyList<string> LoadWarnings { get; private set; }
    /// <summary>Gets the number of projects in the current solution.</summary>
    public int ProjectCount => CurrentSolution.ProjectIds.Count;
    /// <summary>Non-test projects whose package restore output is missing or unusable.</summary>
    public IReadOnlyList<string> UnresolvedProjects { get; private set; }
    /// <summary>Gets the loaded repository manifest.</summary>
    public SolutionManifest Manifest { get; }
    /// <summary>Gets whether the host uses degraded syntax-only analysis.</summary>
    public bool Degraded { get; private set; }
    /// <summary>Gets whether the per-document semantic index is warm.</summary>
    public bool IndexesWarm => _indexStore.IsWarm;
    /// <summary>Gets the monotonic solution epoch counter.</summary>
    public long SolutionEpoch => Volatile.Read(ref _solutionEpoch);

    internal DocumentIndexStore IndexStore => _indexStore;

    private WorkspaceHost(Microsoft.CodeAnalysis.Workspace workspace, Solution solution, string slnPath,
        string configuration, double loadSeconds, IReadOnlyList<string> warnings, IReadOnlyList<string> unresolvedProjects,
        SolutionManifest manifest, bool degraded, AutoRestoreInfo? autoRestore, bool deferredAutoRestore)
    {
        _workspace = workspace;
        _solution = solution;
        SolutionPath = slnPath;
        Configuration = configuration;
        LoadSeconds = loadSeconds;
        LoadWarnings = warnings;
        UnresolvedProjects = unresolvedProjects;
        Manifest = manifest;
        Degraded = degraded;
        AutoRestore = autoRestore;
        DeferredAutoRestore = deferredAutoRestore;
        _indexStore = new DocumentIndexStore(slnPath, configuration);
        RecordKnownFileStamps(solution);
        SeedEpochHistory();
    }

    /// <summary>Loads a solution into a warm workspace host.</summary>
    /// <param name="slnPath">Solution path.</param>
    /// <param name="configuration">Optional configuration.</param>
    /// <param name="ct">Cancellation token.</param>
    public static Task<WorkspaceHost> LoadAsync(string slnPath, string? configuration = null,
        CancellationToken ct = default) =>
        LoadAsync(slnPath, configuration, allowAutoRestore: true, ct);

    /// <summary>Loads a solution into a warm workspace host with explicit auto-restore control.</summary>
    /// <param name="slnPath">Solution path.</param>
    /// <param name="configuration">Optional configuration.</param>
    /// <param name="allowAutoRestore">When false (e.g. preview calls), never runs automatic <c>dotnet restore</c>.</param>
    /// <param name="ct">Cancellation token.</param>
    public static async Task<WorkspaceHost> LoadAsync(string slnPath, string? configuration,
        bool allowAutoRestore, CancellationToken ct = default)
    {
        var phases = Stopwatch.StartNew();
        void Phase(string name)
        {
            Console.Error.WriteLine($"[load] {name} {phases.Elapsed.TotalSeconds:F1}s");
            phases.Restart();
        }
        MSBuildBootstrap.EnsureRegistered();
        slnPath = Path.GetFullPath(slnPath);
        SolutionManifest manifest = SolutionManifest.Load(slnPath);
        configuration ??= manifest.Configuration;
        configuration ??= DetectDefaultConfiguration(slnPath);
        Phase("manifest+configuration");

        string msbuildConfiguration = MsBuildConfiguration(slnPath, configuration);
        _ = SharedHostServices.Value;
        Phase("mef");

        var sw = Stopwatch.StartNew();
        WorkspaceOpenOutcome opened = await OpenWorkspaceCoreAsync(
            slnPath, configuration, msbuildConfiguration, allowAutoRestore, ct).ConfigureAwait(false);
        sw.Stop();
        Phase("msbuild-open");

        await MaterializeDocumentTextsAsync(opened.Solution, ct).ConfigureAwait(false);
        Phase("document-texts");
        return new WorkspaceHost(opened.Workspace, opened.Solution, slnPath, configuration,
            sw.Elapsed.TotalSeconds, opened.Warnings, opened.UnresolvedProjects, manifest, opened.Degraded,
            opened.AutoRestore, opened.DeferredAutoRestore);
    }

    private sealed record WorkspaceOpenOutcome(
        Microsoft.CodeAnalysis.Workspace Workspace,
        Solution Solution,
        List<string> Warnings,
        IReadOnlyList<string> UnresolvedProjects,
        bool Degraded,
        AutoRestoreInfo? AutoRestore,
        bool DeferredAutoRestore);

    private static async Task<WorkspaceOpenOutcome> OpenWorkspaceCoreAsync(
        string slnPath, string configuration, string msbuildConfiguration, bool allowAutoRestore, CancellationToken ct)
    {
        var warnings = new List<string>();
        Microsoft.CodeAnalysis.Workspace workspace;
        Solution solution;
        bool degraded = false;
        AutoRestoreInfo? autoRestore = null;
        bool deferredAutoRestore = false;
        IReadOnlyList<string> unresolvedProjects = Array.Empty<string>();
        MSBuildWorkspace? msbuildWorkspace = null;
        try
        {
            msbuildWorkspace = CreateConfiguredMsBuildWorkspace(msbuildConfiguration, warnings);
            using var loadCts = CancellationTokenSource.CreateLinkedTokenSource(ct);
            loadCts.CancelAfter(LoadTimeout);
            solution = await OpenEntryPointAsync(msbuildWorkspace, slnPath, warnings, loadCts.Token).ConfigureAwait(false);

            List<string> unrestored = GetUnrestoredProjects(solution);
            int packageProjects = CountPackageConsumingProjects(solution);
            List<string> otherConfiguration = GetOtherConfigurationRestores(solution, msbuildConfiguration);
            bool everyPackageProjectUnrestored = packageProjects > 0 && unrestored.Count >= packageProjects;
            if (NeedsSolutionRestore(solution, everyPackageProjectUnrestored, otherConfiguration))
            {
                if (allowAutoRestore)
                {
                    autoRestore = await TryAutoRestoreForUnrestoredSolutionAsync(
                        slnPath, msbuildConfiguration, warnings, ct).ConfigureAwait(false);
                    if (autoRestore is { Succeeded: true })
                    {
                        msbuildWorkspace.Dispose();
                        msbuildWorkspace = CreateConfiguredMsBuildWorkspace(msbuildConfiguration, warnings);
                        using var reloadCts = CancellationTokenSource.CreateLinkedTokenSource(ct);
                        reloadCts.CancelAfter(LoadTimeout);
                        solution = await OpenEntryPointAsync(msbuildWorkspace, slnPath, warnings, reloadCts.Token).ConfigureAwait(false);
                        unrestored = GetUnrestoredProjects(solution);
                        packageProjects = CountPackageConsumingProjects(solution);
                        otherConfiguration = GetOtherConfigurationRestores(solution, msbuildConfiguration);
                        everyPackageProjectUnrestored = packageProjects > 0 && unrestored.Count >= packageProjects;
                    }
                }
                else
                {
                    deferredAutoRestore = true;
                }
            }

            unresolvedProjects = [.. unrestored, .. otherConfiguration];
            warnings.AddRange(unrestored);
            warnings.AddRange(otherConfiguration);
            if (solution.ProjectIds.Count == 0 || solution.Projects.All(project => !project.SupportsCompilation) ||
                everyPackageProjectUnrestored)
            {
                AddRestoreFailureDegradedWarning(autoRestore, warnings);
                warnings.Add("MSBuild solution is incomplete or has unresolved packages; using degraded syntax-only workspace.");
                msbuildWorkspace.Dispose();
                (workspace, solution) = CreateDegradedWorkspace(slnPath, warnings);
                degraded = true;
            }
            else
            {
                solution = MetadataReferencePool.DeduplicateReferences(solution);
                workspace = msbuildWorkspace;
            }
        }
        catch (Exception ex) when ((!ct.IsCancellationRequested && ex is OperationCanceledException) ||
            ex is InvalidOperationException or IOException or
            UnauthorizedAccessException or ArgumentException or NotSupportedException or AggregateException)
        {
            msbuildWorkspace?.Dispose();
            warnings.Add($"MSBuild solution load failed or timed out: {ex.GetType().Name}: {ex.Message}");
            warnings.Add("Using degraded syntax-only workspace; semantic operations require a successful solution load.");
            (workspace, solution) = CreateDegradedWorkspace(slnPath, warnings);
            degraded = true;
        }

        AddRestoreHint(warnings, configuration);
        return new WorkspaceOpenOutcome(workspace, solution, warnings, unresolvedProjects, degraded, autoRestore, deferredAutoRestore);
    }

    private static bool NeedsSolutionRestore(
        Solution solution,
        bool everyPackageProjectUnrestored,
        List<string> otherConfiguration) =>
        everyPackageProjectUnrestored
        || otherConfiguration.Count > 0
        || (solution.ProjectIds.Count > 0 && solution.Projects.All(project => !project.SupportsCompilation));

    private static void AddRestoreFailureDegradedWarning(AutoRestoreInfo? autoRestore, List<string> warnings)
    {
        if (autoRestore is not { Attempted: true, Succeeded: false })
        {
            return;
        }
        string reason = !string.IsNullOrWhiteSpace(autoRestore.Error)
            ? autoRestore.Error
            : autoRestore.Summary;
        warnings.Add($"degraded: restore failed ({reason})");
    }

    private static MSBuildWorkspace CreateConfiguredMsBuildWorkspace(string msbuildConfiguration, List<string> warnings)
    {
        var msbuildWorkspace = MSBuildWorkspace.Create(new Dictionary<string, string>
        {
            ["Configuration"] = msbuildConfiguration,
            ["WarningsNotAsErrors"] = "NU1603",
        }, SharedHostServices.Value);
        msbuildWorkspace.WorkspaceFailed += (_, e) => warnings.Add($"[{e.Diagnostic.Kind}] {e.Diagnostic.Message}");
        return msbuildWorkspace;
    }

    private static async Task<Solution> OpenEntryPointAsync(
        MSBuildWorkspace workspace, string slnPath, List<string> warnings, CancellationToken ct)
    {
        if (IsSlnxEntryPoint(slnPath))
        {
            SlnxSolutionLoader.Result slnxLoad = await SlnxSolutionLoader.LoadAsync(workspace, slnPath, ct)
                .ConfigureAwait(false);
            warnings.AddRange(slnxLoad.Warnings);
            return slnxLoad.Solution;
        }
        if (slnPath.EndsWith(".csproj", StringComparison.OrdinalIgnoreCase))
        {
            Project project = await workspace.OpenProjectAsync(slnPath, cancellationToken: ct).ConfigureAwait(false);
            return project.Solution;
        }
        return await workspace.OpenSolutionAsync(slnPath, cancellationToken: ct).ConfigureAwait(false);
    }

    private static Task MaterializeDocumentTextsAsync(Solution solution, CancellationToken ct) =>
        Parallel.ForEachAsync(solution.Projects.SelectMany(project => project.Documents),
            new ParallelOptions { CancellationToken = ct, MaxDegreeOfParallelism = Environment.ProcessorCount },
            async (document, token) => await document.GetTextAsync(token).ConfigureAwait(false));

    /// <summary>Reloads the solution atomically with timeout, cleanup on error, and degraded fallback.</summary>
    /// <param name="configuration">Optional configuration.</param>
    /// <param name="ct">Cancellation token.</param>
    public Task ReloadSolutionAsync(string? configuration = null, CancellationToken ct = default) =>
        ReloadSolutionAsync(configuration, allowAutoRestore: true, ct);

    /// <summary>Reloads the solution atomically with explicit auto-restore control.</summary>
    /// <param name="configuration">Optional configuration.</param>
    /// <param name="allowAutoRestore">Whether to attempt automatic <c>dotnet restore</c> if packages are unrestored.</param>
    /// <param name="ct">Cancellation token.</param>
    public async Task ReloadSolutionAsync(string? configuration, bool allowAutoRestore, CancellationToken ct = default)
    {
        await _reloadGate.WaitAsync(ct).ConfigureAwait(false);
        try
        {
            await ReloadSolutionCoreAsync(configuration, allowAutoRestore, ct).ConfigureAwait(false);
        }
        finally { _reloadGate.Release(); }
    }

    private async Task ReloadSolutionCoreAsync(string? configuration, bool allowAutoRestore, CancellationToken ct)
    {
        configuration = string.IsNullOrWhiteSpace(configuration) ? Configuration : configuration;
        string msbuildConfiguration = MsBuildConfiguration(SolutionPath, configuration);
        WorkspaceOpenOutcome opened = await OpenWorkspaceCoreAsync(
            SolutionPath, configuration, msbuildConfiguration, allowAutoRestore, ct).ConfigureAwait(false);
        await MaterializeDocumentTextsAsync(opened.Solution, ct).ConfigureAwait(false);

        long nextEpoch;
        lock (_solutionGate)
        {
            _retiredWorkspaces.Add(_workspace);
            while (_retiredWorkspaces.Count > RetainedWorkspaceCount)
            {
                _retiredWorkspaces[0].Dispose();
                _retiredWorkspaces.RemoveAt(0);
            }
            _workspace = opened.Workspace;
            _solution = opened.Solution;
            Configuration = configuration;
            LoadWarnings = opened.Warnings;
            UnresolvedProjects = opened.UnresolvedProjects;
            Degraded = opened.Degraded;
            if (opened.AutoRestore is not null)
            {
                AutoRestore = opened.AutoRestore;
            }
            DeferredAutoRestore = opened.DeferredAutoRestore;
            nextEpoch = ++_solutionEpoch;
        }

        PruneEpochCaches(nextEpoch);
        RecordKnownFileStamps(opened.Solution);
        RecordEpochChange(nextEpoch, opened.Solution.Projects.SelectMany(p => p.Documents)
            .Select(d => d.FilePath).Where(p => p is not null).Cast<string>());
        await _indexStore.ResetForReloadAsync(opened.Solution, configuration, ct).ConfigureAwait(false);
    }

    internal static bool IsSlnxEntryPoint(string path) =>
        path.EndsWith(".slnx", StringComparison.OrdinalIgnoreCase);

    private Solution CurrentSolution
    {
        get
        {
            lock (_solutionGate)
                return _solution;
        }
    }

    /// <summary>Warms the per-document flat index from disk cache, indexing only changed documents.</summary>
    /// <param name="ct">Cancellation token.</param>
    public async Task WarmIndexesAsync(CancellationToken ct = default)
    {
        var sw = Stopwatch.StartNew();
        await _indexStore.WarmAsync(CurrentSolution, Configuration, ct).ConfigureAwait(false);
        await Console.Error.WriteLineAsync(
            $"[warm] document-index {sw.Elapsed.TotalMilliseconds:F0}ms (cacheHits={_indexStore.CacheHits}, cacheMisses={_indexStore.CacheMisses})")
            .ConfigureAwait(false);
    }

    private Task<IndexSnapshot> GetIndexSnapshotAsync(CancellationToken ct) =>
        _indexStore.EnsureFreshAsync(CurrentSolution, Configuration, ct);

    private void RecordKnownFileStamps(Solution solution)
    {
        _knownFileStamps.Clear();
        foreach (Document doc in solution.Projects.SelectMany(p => p.Documents))
        {
            if (doc.FilePath is not null)
                UpdateFileStamp(doc.FilePath);
        }
    }

    private void UpdateFileStamp(string filePath)
    {
        try
        {
            string full = Path.GetFullPath(filePath);
            var info = new FileInfo(full);
            if (info.Exists)
                _knownFileStamps[full] = (info.LastWriteTimeUtc.Ticks, info.Length);
            else
                _knownFileStamps.TryRemove(full, out _);
        }
        catch (Exception ex) when (ex is IOException or UnauthorizedAccessException or ArgumentException)
        {
            Console.Error.WriteLine($"[stamp] failed for '{filePath}': {ex.Message}");
        }
    }
}
