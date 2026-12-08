#pragma warning disable CA1506 // File adapters coordinate disk sync, lock-free document publishing, and analyzer loading.
namespace Semantic.Core;

public sealed partial class WorkspaceHost
{
    private IReadOnlyList<CodeFixProvider> LoadCodeFixProviders(Project project)
    {
        string[] references = project.AnalyzerReferences.Select(x => x.FullPath)
            .Where(x => !string.IsNullOrWhiteSpace(x) && File.Exists(x)).Order().ToArray()!;
        string key = project.Id + ":" + string.Join("|", references.Select(path =>
            path + ":" + File.GetLastWriteTimeUtc(path).Ticks));
        return _codeFixProviders.GetOrAdd(key, _ => Load());

        IReadOnlyList<CodeFixProvider> Load()
        {
            var result = new List<CodeFixProvider>();
            foreach (string path in references)
            {
                Assembly assembly;
                try
                {
                    string fullPath = Path.GetFullPath(path);
                    string contextKey = fullPath + ":" + File.GetLastWriteTimeUtc(fullPath).Ticks;
                    AnalyzerLoadContext context = _analyzerLoadContexts.GetOrAdd(contextKey,
                        _ => new AnalyzerLoadContext(fullPath));
                    assembly = context.LoadMainAssembly();
                }
                catch (Exception ex) when (ex is FileLoadException or BadImageFormatException or
                    FileNotFoundException or InvalidOperationException)
                {
                    continue;
                }
                Type[] types;
                try { types = assembly.GetTypes(); }
                catch (ReflectionTypeLoadException ex) { types = ex.Types.Where(t => t is not null).Cast<Type>().ToArray(); }
                foreach (Type type in types.Where(t => !t.IsAbstract && typeof(CodeFixProvider).IsAssignableFrom(t)))
                {
                    try
                    {
                        if (Activator.CreateInstance(type) is CodeFixProvider provider)
                            result.Add(provider);
                    }
                    catch (Exception ex) when (ex is TargetInvocationException or MemberAccessException or
                        MissingMethodException or InvalidOperationException or ArgumentException)
                    {
                        Console.Error.WriteLine($"[code-fix] skipped '{type.FullName}': {ex.Message}");
                    }
                }
            }
            return result;
        }
    }

    private sealed class AnalyzerLoadContext : AssemblyLoadContext
    {
        private static readonly string[] _sharedPrefixes =
        [
            "Microsoft.CodeAnalysis", "System.Composition", "System.Collections.Immutable",
        ];
        private readonly AssemblyDependencyResolver _resolver;
        private readonly string _mainPath;
        private readonly object _gate = new();
        private Assembly? _mainAssembly;

        public AnalyzerLoadContext(string mainPath)
            : base($"mcp-analyzer:{Path.GetFileName(mainPath)}:{Guid.NewGuid():N}", isCollectible: true)
        {
            _mainPath = mainPath;
            _resolver = new AssemblyDependencyResolver(mainPath);
        }

        public Assembly LoadMainAssembly()
        {
            lock (_gate)
                return _mainAssembly ??= LoadFromAssemblyPath(_mainPath);
        }

        protected override Assembly? Load(AssemblyName assemblyName)
        {
            if (_sharedPrefixes.Any(prefix => assemblyName.Name?.StartsWith(prefix,
                        StringComparison.OrdinalIgnoreCase) == true))
                return AssemblyLoadContext.Default.Assemblies.FirstOrDefault(assembly =>
                    AssemblyName.ReferenceMatchesDefinition(assembly.GetName(), assemblyName));
            string? path = _resolver.ResolveAssemblyToPath(assemblyName);
            return path is null ? null : LoadFromAssemblyPath(path);
        }

        protected override nint LoadUnmanagedDll(string unmanagedDllName)
        {
            string? path = _resolver.ResolveUnmanagedDllToPath(unmanagedDllName);
            return path is null ? nint.Zero : LoadUnmanagedDllFromPath(path);
        }
    }

    private string SolutionDirectory => Path.GetDirectoryName(SolutionPath)!;

    /// <summary>Records an observed disk change path for immediate synchronization before the next RPC request.</summary>
    /// <param name="fullPath">Changed file path.</param>
    public void NotifyDiskChange(string fullPath)
    {
        if (string.IsNullOrWhiteSpace(fullPath)) return;
        if (Path.GetExtension(fullPath).Equals(".cs", StringComparison.OrdinalIgnoreCase) &&
            WorkspaceFileFilter.ShouldObserve(fullPath, SolutionDirectory))
        {
            _pendingDiskSync[Path.GetFullPath(fullPath)] = 0;
        }
    }

    /// <summary>Flushes any pending watched `.cs` disk changes into the workspace immediately.</summary>
    public void FlushPendingDiskChanges()
    {
        if (_pendingDiskSync.IsEmpty) return;
        foreach (string path in _pendingDiskSync.Keys.ToArray())
        {
            if (_pendingDiskSync.TryRemove(path, out _))
                ReloadFromDisk(path);
        }
    }

    /// <summary>Checks whether a specific document changed on disk since last loaded and reloads it immediately if so.</summary>
    internal void SyncDocumentIfChangedOnDisk(string? filePath)
    {
        if (string.IsNullOrWhiteSpace(filePath)) return;
        List<Document> docs = FindDocuments(filePath);
        string? resolved = docs.FirstOrDefault(d => d.FilePath is not null)?.FilePath;
        if (resolved is not null)
            SyncTrackedFileIfChanged(resolved);
    }

    /// <summary>Checks mtime/length of documents in <paramref name="projects"/> and reloads any externally modified files.</summary>
    internal void SyncProjectsIfChangedOnDisk(IEnumerable<Project> projects)
    {
        var checkedPaths = new HashSet<string>(StringComparer.OrdinalIgnoreCase);
        foreach (Project project in projects)
        {
            foreach (Document doc in project.Documents)
            {
                if (doc.FilePath is not null && checkedPaths.Add(doc.FilePath))
                    SyncTrackedFileIfChanged(doc.FilePath);
            }
        }
    }

    private void SyncTrackedFileIfChanged(string docFilePath)
    {
        string full = Path.GetFullPath(docFilePath);
        try
        {
            var info = new FileInfo(full);
            if (!info.Exists)
            {
                ReloadFromDisk(full);
                return;
            }
            if (_knownFileStamps.TryGetValue(full, out var stamp) &&
                stamp.LastWriteTicks == info.LastWriteTimeUtc.Ticks &&
                stamp.Length == info.Length)
            {
                return;
            }
            ReloadFromDisk(full);
        }
        catch (Exception ex) when (ex is IOException or UnauthorizedAccessException)
        {
            Console.Error.WriteLine($"[disk-sync] stat failed for '{full}': {ex.Message}");
        }
    }

    /// <summary>Watcher hook: re-reads a file from disk into all matching TFM projects without holding semantic locks.</summary>
    /// <param name="filePath">Changed or created file path.</param>
    public void ReloadFromDisk(string filePath)
    {
        if (string.IsNullOrWhiteSpace(filePath)) return;
        string fullPath = Path.IsPathRooted(filePath)
            ? Path.GetFullPath(filePath)
            : Path.GetFullPath(Path.Combine(SolutionDirectory, filePath));

        _pendingDiskSync.TryRemove(fullPath, out _);
        if (!WorkspaceFileFilter.ShouldObserve(fullPath, SolutionDirectory)) return;

        List<Document> documents = FindDocuments(fullPath);
        if (documents.Count == 0)
        {
            if (!File.Exists(fullPath) || !Path.GetExtension(fullPath).Equals(".cs", StringComparison.OrdinalIgnoreCase))
                return;
            AddDocumentFromDisk(fullPath);
            return;
        }

        if (!File.Exists(fullPath))
        {
            RemoveDocumentsFromSolution(documents.Select(d => d.Id).ToArray(), fullPath);
            return;
        }

        string text;
        try { text = File.ReadAllText(fullPath); }
        catch (IOException) { return; } // mid-write by another process; the next event will catch it

        PublishDocuments(documents.Select(d => d.Id).ToArray(), text);
    }

    /// <summary>Renames a tracked source file on disk across all matching TFM projects.</summary>
    /// <param name="oldPath">Existing path.</param>
    /// <param name="newPath">New path.</param>
    public void RenameOnDisk(string oldPath, string newPath)
    {
        if (!WorkspaceFileFilter.ShouldObserve(oldPath, SolutionDirectory) &&
            !WorkspaceFileFilter.ShouldObserve(newPath, SolutionDirectory))
            return;
        List<Document> oldDocuments = FindDocuments(oldPath);
        if (oldDocuments.Count == 0) { ReloadFromDisk(newPath); return; }

        DocumentId[] oldIds = oldDocuments.Select(d => d.Id).ToArray();
        long epoch;
        lock (_solutionGate)
        {
            foreach (DocumentId id in oldIds)
            {
                if (_solution.GetDocument(id) is not null)
                    _solution = _solution.RemoveDocument(id);
            }
            epoch = ++_solutionEpoch;
        }

        PruneEpochCaches(epoch);
        _knownFileStamps.TryRemove(Path.GetFullPath(oldPath), out _);
        foreach (DocumentId id in oldIds)
            _indexStore.NotifyDocumentRemoved(id);
        RecordEpochChange(epoch, [oldPath, newPath], addedFiles: [newPath], removedFiles: [oldPath]);
        ReloadFromDisk(newPath);
    }

    private void AddDocumentFromDisk(string fullPath)
    {
        string addedText;
        try { addedText = File.ReadAllText(fullPath); }
        catch (IOException) { return; }

        Solution current = CurrentSolution;
        List<Project> candidates = current.Projects
            .Where(p => p.FilePath is not null &&
                fullPath.StartsWith(Path.TrimEndingDirectorySeparator(Path.GetDirectoryName(p.FilePath)!) + Path.DirectorySeparatorChar, StringComparison.OrdinalIgnoreCase))
            .ToList();
        if (candidates.Count == 0) return; // Never inject stray .cs files outside any loaded project directory.

        int deepestDirLength = candidates.Max(p => Path.GetDirectoryName(p.FilePath)!.Length);
        List<Project> targetProjects = candidates
            .Where(p => Path.GetDirectoryName(p.FilePath)!.Length == deepestDirLength)
            .ToList();

        var addedIds = new List<DocumentId>(targetProjects.Count);
        long epoch = 0;
        SourceText sourceText = SourceText.From(addedText, _utf8NoBom);
        lock (_solutionGate)
        {
            foreach (Project targetProject in targetProjects)
            {
                Project? liveProject = _solution.GetProject(targetProject.Id);
                if (liveProject is null) continue;
                bool alreadyPresent = liveProject.Documents.Any(d =>
                    d.FilePath is not null && PathMatches(NormalizePath(d.FilePath), NormalizePath(fullPath)));
                if (alreadyPresent) continue;

                DocumentId addedId = DocumentId.CreateNewId(targetProject.Id, debugName: Path.GetFileName(fullPath));
                _solution = _solution.AddDocument(addedId, Path.GetFileName(fullPath), sourceText, filePath: fullPath);
                addedIds.Add(addedId);
            }
            if (addedIds.Count == 0) return;
            epoch = ++_solutionEpoch;
        }

        UpdateFileStamp(fullPath);
        PruneEpochCaches(epoch);
        RecordEpochChange(epoch, [fullPath], ChangedSymbolsSyntaxOnly(null, addedText, fullPath), addedFiles: [fullPath]);
        foreach (DocumentId id in addedIds)
            _indexStore.NotifyDocumentChanged(() => CurrentSolution, id);
    }

    private void RemoveDocumentsFromSolution(DocumentId[] documentIds, string fullPath)
    {
        Document? firstRemoved = null;
        var removedIds = new List<DocumentId>(documentIds.Length);
        long epoch;
        lock (_solutionGate)
        {
            foreach (DocumentId id in documentIds)
            {
                Document? doc = _solution.GetDocument(id);
                if (doc is null) continue;
                firstRemoved ??= doc;
                _solution = _solution.RemoveDocument(id);
                removedIds.Add(id);
            }
            if (removedIds.Count == 0) return;
            epoch = ++_solutionEpoch;
        }

        string? beforeText = TryGetCachedText(firstRemoved);
        _knownFileStamps.TryRemove(fullPath, out _);
        PruneEpochCaches(epoch);
        foreach (DocumentId id in removedIds)
            _indexStore.NotifyDocumentRemoved(id);
        RecordEpochChange(epoch, [fullPath], ChangedSymbolsSyntaxOnly(beforeText, null, fullPath), removedFiles: [fullPath]);
    }

    /// <summary>
    /// Lock-free document publication (P3): inside <c>_solutionGate</c>, ONLY swap <c>_solution</c> and
    /// increment <c>_solutionEpoch</c>. Never parse syntax trees or build semantic models while holding the lock.
    /// </summary>
    internal void PublishDocument(DocumentId id, string text) => PublishDocuments([id], text);

    /// <summary>Lock-free publication across all matching TFM documents sharing a file path.</summary>
    internal void PublishDocuments(IReadOnlyList<DocumentId> ids, string text)
    {
        if (ids.Count == 0) return;
        Document? before = null;
        Document? after = null;
        var updatedIds = new List<DocumentId>(ids.Count);
        long epoch;
        SourceText sourceText = SourceText.From(text, _utf8NoBom);

        lock (_solutionGate)
        {
            foreach (DocumentId id in ids)
            {
                Document? current = _solution.GetDocument(id);
                if (current is null) continue;
                before ??= current;
                _solution = _solution.WithDocumentText(id, sourceText);
                after ??= _solution.GetDocument(id);
                updatedIds.Add(id);
            }
            if (updatedIds.Count == 0) return;
            epoch = ++_solutionEpoch;
        }

        // Everything below executes OUTSIDE _solutionGate.
        string? filePath = after?.FilePath ?? before?.FilePath;
        if (filePath is not null) UpdateFileStamp(filePath);
        PruneEpochCaches(epoch);

        string? beforeText = TryGetCachedText(before);
        IReadOnlyList<ChangedSymbol> changedSymbols = filePath is null
            ? Array.Empty<ChangedSymbol>()
            : ChangedSymbolsSyntaxOnly(beforeText, text, filePath);
        string[] files = filePath is null ? Array.Empty<string>() : [filePath];
        RecordEpochChange(epoch, files, changedSymbols);

        foreach (DocumentId id in updatedIds)
            _indexStore.NotifyDocumentChanged(() => CurrentSolution, id);
    }

    private static string? TryGetCachedText(Document? document)
    {
        if (document is null) return null;
        return document.TryGetText(out SourceText? text) ? text.ToString() : null;
    }
}
