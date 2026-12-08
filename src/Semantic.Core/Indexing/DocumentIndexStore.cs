#pragma warning disable CA1502, CA1506 // Document indexing bridges Roslyn symbols, syntax nodes, parallel compilation, and flat record extraction.
namespace Semantic.Core.Indexing;

/// <summary>
/// Per-document incremental semantic index holding flat <see cref="SymbolRecord"/> and <see cref="CallEdge"/>
/// entries with zero <see cref="ISymbol"/> or <see cref="SyntaxNode"/> references retained across epochs.
/// Supports disk cache hydration, single-document incremental updates, and signature-change propagation.
/// </summary>
internal sealed class DocumentIndexStore : IDisposable
{
    private readonly string _solutionPath;
    private readonly string _solutionDir;
    private readonly ConcurrentDictionary<DocumentId, DocumentIndexEntry> _entries = new();
    private readonly ConcurrentDictionary<DocumentId, ProjectId> _docProjects = new();
    private readonly ConcurrentDictionary<DocumentId, byte> _dirtyDocuments = new();
    private readonly ConcurrentDictionary<DocumentId, Task> _inFlightDocUpdates = new();
    private readonly object _warmGate = new();
    private readonly object _saveGate = new();
    private Task? _warmTask;
    private DebounceToken? _pendingSave;
    private volatile IndexSnapshot _snapshot = IndexSnapshot.Empty;
    private volatile bool _isWarm;
    private string _configuration;
    private int _cacheHits;
    private int _cacheMisses;
    private int _incrementalReindexCount;
    private int _dependentProjectReindexCount;
    private int _disposed;

    public DocumentIndexStore(string solutionPath, string configuration)
    {
        _solutionPath = Path.GetFullPath(solutionPath);
        _solutionDir = Path.GetDirectoryName(_solutionPath)!;
        _configuration = configuration;
    }

    public bool IsWarm => _isWarm;
    public int CacheHits => Volatile.Read(ref _cacheHits);
    public int CacheMisses => Volatile.Read(ref _cacheMisses);
    public int IncrementalReindexCount => Volatile.Read(ref _incrementalReindexCount);
    public int DependentProjectReindexCount => Volatile.Read(ref _dependentProjectReindexCount);
    public IndexSnapshot CurrentSnapshot => _snapshot;

    public bool TryGetLocation(string docId, out ProjectId projectId, out DocumentId documentId)
    {
        if (_snapshot.DocIdLocations.TryGetValue(docId, out var loc))
        {
            projectId = loc.ProjectId;
            documentId = loc.DocumentId;
            return true;
        }
        projectId = null!;
        documentId = null!;
        return false;
    }

    public bool TryExpandHandle(string handle, out string docId) =>
        _snapshot.HandleToDocId.TryGetValue(handle, out docId!);

    /// <summary>Warms the index using the on-disk cache and indexing only documents whose ContentHash changed.</summary>
    public Task WarmAsync(Solution solution, string configuration, CancellationToken ct = default)
    {
        if (_isWarm) return Task.CompletedTask;
        lock (_warmGate)
        {
            if (_isWarm) return Task.CompletedTask;
            _configuration = configuration;
            _warmTask ??= BuildInitialIndexAsync(solution, configuration, useCache: true, ct);
            return _warmTask;
        }
    }

    /// <summary>Resets and rebuilds the index after a full solution/project reload (bypassing stale disk cache).</summary>
    public Task ResetForReloadAsync(Solution solution, string configuration, CancellationToken ct = default)
    {
        lock (_warmGate)
        {
            _isWarm = false;
            _configuration = configuration;
            _entries.Clear();
            _docProjects.Clear();
            _dirtyDocuments.Clear();
            _warmTask = BuildInitialIndexAsync(solution, configuration, useCache: false, ct);
            return _warmTask;
        }
    }

    /// <summary>Returns an up-to-date snapshot, warming initially or flushing only dirty documents.</summary>
    public async Task<IndexSnapshot> EnsureFreshAsync(Solution solution, string configuration, CancellationToken ct)
    {
        if (!_isWarm)
            await WarmAsync(solution, configuration, ct).ConfigureAwait(false);

        if (_dirtyDocuments.IsEmpty) return _snapshot;

        DocumentId[] dirtyIds = [.. _dirtyDocuments.Keys];
        foreach (DocumentId docId in dirtyIds)
        {
            if (_inFlightDocUpdates.TryGetValue(docId, out Task? running))
                await running.WaitAsync(ct).ConfigureAwait(false);

            if (_dirtyDocuments.ContainsKey(docId))
                await ReindexDocumentAsync(solution, docId, scheduleDependents: false, ct).ConfigureAwait(false);
        }

        return _snapshot;
    }

    /// <summary>Marks a single document dirty and triggers an asynchronous incremental re-index outside any solution lock.</summary>
    public void NotifyDocumentChanged(Func<Solution> getSolution, DocumentId documentId)
    {
        if (Volatile.Read(ref _disposed) != 0) return;
        _dirtyDocuments[documentId] = 0;
        if (!_isWarm) return;

        Task updateTask = Task.Run(async () =>
        {
            try
            {
                await ReindexDocumentAsync(getSolution(), documentId, scheduleDependents: true, CancellationToken.None)
                    .ConfigureAwait(false);
            }
            catch (OperationCanceledException) { }
#pragma warning disable CA1031 // Background incremental index updates log failures instead of crashing the daemon.
            catch (Exception ex)
            {
                await Console.Error.WriteLineAsync($"[index] incremental update failed: {ex.GetType().Name}: {ex.Message}")
                    .ConfigureAwait(false);
            }
#pragma warning restore CA1031
        });
        _inFlightDocUpdates[documentId] = updateTask;
        _ = updateTask.ContinueWith(
            static (completed, state) =>
            {
                var (store, id) = ((DocumentIndexStore, DocumentId))state!;
                store._inFlightDocUpdates.TryRemove(new KeyValuePair<DocumentId, Task>(id, completed));
            },
            (this, documentId),
            CancellationToken.None,
            TaskContinuationOptions.ExecuteSynchronously,
            TaskScheduler.Default);
    }

    /// <summary>Removes a deleted document from the store without touching any other document.</summary>
    public void NotifyDocumentRemoved(DocumentId documentId)
    {
        _dirtyDocuments.TryRemove(documentId, out _);
        bool removed = _entries.TryRemove(documentId, out _);
        _docProjects.TryRemove(documentId, out _);
        if (removed)
        {
            RebuildSnapshot();
            ScheduleDebouncedSave();
        }
    }

    /// <summary>Flushes the index cache synchronously to disk (used by tests and graceful shutdown).</summary>
    public void SaveCacheNow()
    {
        if (!_isWarm) return;
        DocumentIndexCache.SaveAtomic(_solutionPath, _configuration, _entries.Values);
    }

    private async Task BuildInitialIndexAsync(Solution solution, string configuration, bool useCache, CancellationToken ct)
    {
        Dictionary<DocumentIndexCache.CacheKey, DocumentIndexEntry>? cached = useCache
            ? DocumentIndexCache.TryLoad(_solutionPath, configuration)
            : null;

        Dictionary<ProjectId, string> projectFingerprints = ComputeProjectFingerprints(solution);
        var documents = CollectSourceDocuments(solution);
        var toIndex = new List<(Document Document, string RelativePath, string ContentHash, string Fingerprint)>();
        int hits = 0;

        foreach (Document doc in documents)
        {
            string relative = ToRelativePath(doc.FilePath!);
            SourceText text = await doc.GetTextAsync(ct).ConfigureAwait(false);
            string hash = ComputeSha256Hex(text.ToString());
            string fingerprint = projectFingerprints.GetValueOrDefault(doc.Project.Id, "");
            var key = new DocumentIndexCache.CacheKey(doc.Project.Name, relative);

            if (cached is not null && cached.TryGetValue(key, out DocumentIndexEntry? cachedEntry) &&
                string.Equals(cachedEntry.ContentHash, hash, StringComparison.Ordinal) &&
                string.Equals(cachedEntry.CompilationFingerprint, fingerprint, StringComparison.Ordinal))
            {
                DocumentIndexEntry rebound = RebindIds(cachedEntry, doc.Project.Id, doc.Id);
                _entries[doc.Id] = rebound;
                _docProjects[doc.Id] = doc.Project.Id;
                hits++;
            }
            else
            {
                toIndex.Add((doc, relative, hash, fingerprint));
            }
        }

        if (toIndex.Count > 0)
        {
            var options = new ParallelOptions
            {
                CancellationToken = ct,
                MaxDegreeOfParallelism = Environment.ProcessorCount,
            };
            await Parallel.ForEachAsync(toIndex, options, async (item, token) =>
            {
                DocumentIndexEntry entry = await ExtractEntryAsync(
                    item.Document, item.RelativePath, item.ContentHash, item.Fingerprint, token).ConfigureAwait(false);
                _entries[item.Document.Id] = entry;
                _docProjects[item.Document.Id] = item.Document.Project.Id;
            }).ConfigureAwait(false);
        }

        Interlocked.Exchange(ref _cacheHits, hits);
        Interlocked.Exchange(ref _cacheMisses, toIndex.Count);
        RebuildSnapshot();
        _isWarm = true;

        if (!useCache || cached is null || toIndex.Count > 0 || cached.Count != documents.Count)
            DocumentIndexCache.SaveAtomic(_solutionPath, configuration, _entries.Values);
    }

    private async Task ReindexDocumentAsync(Solution solution, DocumentId documentId, bool scheduleDependents, CancellationToken ct)
    {
        Document? document = solution.GetDocument(documentId);
        if (document?.FilePath is null || IsBuildOutputPath(document.FilePath))
        {
            NotifyDocumentRemoved(documentId);
            return;
        }

        string relative = ToRelativePath(document.FilePath);
        SourceText text = await document.GetTextAsync(ct).ConfigureAwait(false);
        string contentHash = ComputeSha256Hex(text.ToString());

        _entries.TryGetValue(documentId, out DocumentIndexEntry? previous);
        if (previous is not null && string.Equals(previous.ContentHash, contentHash, StringComparison.Ordinal))
        {
            _dirtyDocuments.TryRemove(documentId, out _);
            return;
        }

        string fingerprint = ComputeProjectFingerprint(solution, document.Project);
        DocumentIndexEntry updated = await ExtractEntryAsync(document, relative, contentHash, fingerprint, ct)
            .ConfigureAwait(false);
        _entries[documentId] = updated;
        _docProjects[documentId] = document.Project.Id;
        _dirtyDocuments.TryRemove(documentId, out _);
        Interlocked.Increment(ref _incrementalReindexCount);
        RebuildSnapshot();
        ScheduleDebouncedSave();

        bool signatureChanged = previous is not null &&
            !string.Equals(previous.PublicSignatureHash, updated.PublicSignatureHash, StringComparison.Ordinal);
        if (scheduleDependents && signatureChanged)
        {
            _ = Task.Run(() => ReindexDependentProjectsAsync(solution, document.Project.Id, documentId), CancellationToken.None);
        }
    }

    private async Task ReindexDependentProjectsAsync(Solution solution, ProjectId changedProjectId, DocumentId alreadyIndexedDocId)
    {
        try
        {
            ProjectDependencyGraph graph = solution.GetProjectDependencyGraph();
            HashSet<ProjectId> dependentIds = [.. graph.GetProjectsThatTransitivelyDependOnThisProject(changedProjectId)];
            if (dependentIds.Count == 0) return;

            List<Document> targetDocs = [];
            foreach (ProjectId projectId in dependentIds)
            {
                Project? project = solution.GetProject(projectId);
                if (project is null || !project.SupportsCompilation) continue;
                foreach (Document doc in project.Documents)
                {
                    if (doc.Id != alreadyIndexedDocId && doc.FilePath is not null && !IsBuildOutputPath(doc.FilePath))
                        targetDocs.Add(doc);
                }
            }

            if (targetDocs.Count == 0) return;

            await Parallel.ForEachAsync(
                targetDocs,
                new ParallelOptions { MaxDegreeOfParallelism = Environment.ProcessorCount },
                async (doc, token) =>
                {
                    SourceText text = await doc.GetTextAsync(token).ConfigureAwait(false);
                    string hash = ComputeSha256Hex(text.ToString());
                    string fp = ComputeProjectFingerprint(solution, doc.Project);
                    DocumentIndexEntry entry = await ExtractEntryAsync(doc, ToRelativePath(doc.FilePath!), hash, fp, token)
                        .ConfigureAwait(false);
                    _entries[doc.Id] = entry;
                    _docProjects[doc.Id] = doc.Project.Id;
                }).ConfigureAwait(false);

            Interlocked.Add(ref _dependentProjectReindexCount, dependentIds.Count);
            RebuildSnapshot();
            ScheduleDebouncedSave();
        }
        catch (OperationCanceledException) { }
#pragma warning disable CA1031 // Dependent re-indexing runs in background and logs failures.
        catch (Exception ex)
        {
            await Console.Error.WriteLineAsync($"[index] dependent project re-index failed: {ex.GetType().Name}: {ex.Message}")
                .ConfigureAwait(false);
        }
#pragma warning restore CA1031
    }

    private void RebuildSnapshot()
    {
        var allSymbols = new List<SymbolRecord>();
        var primaryByDocId = new Dictionary<string, SymbolRecord>(StringComparer.Ordinal);
        var filesByDocId = new Dictionary<string, HashSet<string>>(StringComparer.Ordinal);
        var docIdLocations = new Dictionary<string, (ProjectId ProjectId, DocumentId DocumentId)>(StringComparer.Ordinal);
        var handleToDocId = new Dictionary<string, string>(StringComparer.Ordinal);
        var callersMap = new Dictionary<string, HashSet<string>>(StringComparer.Ordinal);
        var calleesMap = new Dictionary<string, HashSet<string>>(StringComparer.Ordinal);

        foreach (KeyValuePair<DocumentId, DocumentIndexEntry> pair in _entries)
        {
            DocumentId docId = pair.Key;
            DocumentIndexEntry entry = pair.Value;
            _docProjects.TryGetValue(docId, out ProjectId? projectId);

            foreach (SymbolRecord symbol in entry.Symbols)
            {
                allSymbols.Add(symbol);
                primaryByDocId.TryAdd(symbol.DocId, symbol);
                handleToDocId.TryAdd(symbol.Handle, symbol.DocId);
                if (projectId is not null)
                    docIdLocations.TryAdd(symbol.DocId, (projectId, docId));

                if (symbol.Kind == nameof(SymbolKind.NamedType))
                {
                    if (!filesByDocId.TryGetValue(symbol.DocId, out HashSet<string>? files))
                        filesByDocId[symbol.DocId] = files = new HashSet<string>(StringComparer.OrdinalIgnoreCase);
                    files.Add(symbol.File);
                }
            }

            foreach (CallEdge edge in entry.CallEdges)
            {
                if (!calleesMap.TryGetValue(edge.CallerDocId, out HashSet<string>? outgoing))
                    calleesMap[edge.CallerDocId] = outgoing = new HashSet<string>(StringComparer.Ordinal);
                if (!callersMap.TryGetValue(edge.CalleeDocId, out HashSet<string>? incoming))
                    callersMap[edge.CalleeDocId] = incoming = new HashSet<string>(StringComparer.Ordinal);
                outgoing.Add(edge.CalleeDocId);
                incoming.Add(edge.CallerDocId);
            }
        }

        var partFiles = new Dictionary<string, string[]>(StringComparer.Ordinal);
        foreach (KeyValuePair<string, HashSet<string>> pair in filesByDocId)
        {
            if (pair.Value.Count > 1)
                partFiles[pair.Key] = pair.Value.Order(StringComparer.OrdinalIgnoreCase).ToArray();
        }

        _snapshot = new IndexSnapshot(
            allSymbols,
            primaryByDocId,
            partFiles,
            docIdLocations,
            handleToDocId,
            callersMap.ToDictionary(p => p.Key, p => p.Value.ToArray(), StringComparer.Ordinal),
            calleesMap.ToDictionary(p => p.Key, p => p.Value.ToArray(), StringComparer.Ordinal));
    }

    private void ScheduleDebouncedSave()
    {
        if (Volatile.Read(ref _disposed) != 0) return;
        var next = new DebounceToken();
        CancellationToken token = next.Token;
        DebounceToken? previous;
        lock (_saveGate)
        {
            if (Volatile.Read(ref _disposed) != 0)
            {
                next.Dispose();
                return;
            }
            previous = _pendingSave;
            _pendingSave = next;
        }
        previous?.Cancel();

        _ = Task.Run(async () =>
        {
            try
            {
                await Task.Delay(500, token).ConfigureAwait(false);
                if (Volatile.Read(ref _disposed) == 0 && _isWarm)
                    DocumentIndexCache.SaveAtomic(_solutionPath, _configuration, _entries.Values);
            }
            catch (OperationCanceledException) { }
#pragma warning disable CA1031 // Background cache persistence logs failures instead of crashing the daemon.
            catch (Exception ex)
            {
                await Console.Error.WriteLineAsync($"[index] debounced cache save failed: {ex.GetType().Name}: {ex.Message}")
                    .ConfigureAwait(false);
            }
#pragma warning restore CA1031
            finally
            {
                lock (_saveGate)
                {
                    if (ReferenceEquals(_pendingSave, next))
                        _pendingSave = null;
                }
                next.Dispose();
            }
        }, CancellationToken.None);
    }

    private static List<Document> CollectSourceDocuments(Solution solution)
    {
        var list = new List<Document>();
        foreach (Project project in solution.Projects)
        {
            foreach (Document doc in project.Documents)
            {
                if (doc.FilePath is not null && !IsBuildOutputPath(doc.FilePath))
                    list.Add(doc);
            }
        }
        return list;
    }

    private static Dictionary<ProjectId, string> ComputeProjectFingerprints(Solution solution)
    {
        var map = new Dictionary<ProjectId, string>();
        foreach (Project project in solution.Projects)
            map[project.Id] = ComputeProjectFingerprint(solution, project);
        return map;
    }

    private static string ComputeProjectFingerprint(Solution solution, Project project)
    {
        var sb = new StringBuilder();
        sb.Append(project.Name).Append('|');
        if (project.ParseOptions is CSharpParseOptions csOpts)
        {
            sb.Append(csOpts.LanguageVersion).Append('|');
            foreach (string symbol in csOpts.PreprocessorSymbolNames.Order(StringComparer.Ordinal))
                sb.Append(symbol).Append(',');
        }
        sb.Append('|');
        if (project.CompilationOptions is CSharpCompilationOptions compOpts)
            sb.Append(compOpts.NullableContextOptions).Append('|');
        sb.Append(project.MetadataReferences.Count).Append('|');
        foreach (string refName in project.ProjectReferences
            .Select(pr => solution.GetProject(pr.ProjectId)?.Name)
            .Where(name => !string.IsNullOrWhiteSpace(name))
            .Cast<string>()
            .Order(StringComparer.OrdinalIgnoreCase))
        {
            sb.Append(refName).Append(',');
        }
        if (project.FilePath is not null && File.Exists(project.FilePath))
        {
            try { sb.Append('|').Append(ComputeSha256Hex(File.ReadAllText(project.FilePath))); }
            catch (Exception ex) when (ex is IOException or UnauthorizedAccessException)
            {
                sb.Append('|').Append(ex.GetType().Name);
            }
        }
        return ComputeSha256Hex(sb.ToString())[..16];
    }

    private static async Task<DocumentIndexEntry> ExtractEntryAsync(
        Document document, string relativePath, string contentHash, string compilationFingerprint, CancellationToken ct)
    {
        SyntaxNode? root = await document.GetSyntaxRootAsync(ct).ConfigureAwait(false);
        SemanticModel? model = await document.GetSemanticModelAsync(ct).ConfigureAwait(false);
        if (root is null || model is null)
        {
            return new DocumentIndexEntry(relativePath, document.Project.Name, contentHash, "",
                Array.Empty<SymbolRecord>(), Array.Empty<CallEdge>(), compilationFingerprint);
        }

        string projectIdStr = document.Project.Id.Id.ToString("N");
        string docIdStr = document.Id.Id.ToString("N");
        var symbols = new List<SymbolRecord>();
        var edges = new List<CallEdge>();
        var publicSignatures = new List<string>();
        var seenSymbols = new HashSet<string>(StringComparer.Ordinal);

        foreach (SyntaxNode node in root.DescendantNodes())
        {
            if (!IsDeclarationNode(node)) continue;
            ISymbol? symbol = model.GetDeclaredSymbol(node, ct);
            if (symbol is null || symbol.IsImplicitlyDeclared) continue;
            string? docCommentId = symbol.GetDocumentationCommentId();
            if (string.IsNullOrEmpty(docCommentId)) continue;

            if (seenSymbols.Add(docCommentId))
            {
                SymbolRecord record = BuildSymbolRecord(symbol, node, docCommentId, relativePath,
                    document.Project.Name, projectIdStr, docIdStr);
                symbols.Add(record);

                if (IsExternallyVisible(symbol))
                    publicSignatures.Add($"{docCommentId}|{record.Accessibility}|{string.Join(",", record.Modifiers)}|{record.ReturnType}|{string.Join(",", record.ParamTypes)}|{string.Join(",", record.BaseTypes)}");
            }

            if (node is BaseMethodDeclarationSyntax methodDecl)
                CollectCallEdges(methodDecl, docCommentId, model, edges, ct);
        }

        publicSignatures.Sort(StringComparer.Ordinal);
        string sigHash = publicSignatures.Count == 0
            ? ""
            : ComputeSha256Hex(string.Join('\n', publicSignatures));

        return new DocumentIndexEntry(relativePath, document.Project.Name, contentHash, sigHash,
            symbols.ToArray(), edges.ToArray(), compilationFingerprint);
    }

    private static SymbolRecord BuildSymbolRecord(
        ISymbol symbol, SyntaxNode node, string docCommentId, string relativePath,
        string projectName, string projectId, string documentId)
    {
        FileLinePositionSpan span = node.GetLocation().GetLineSpan();
        int startLine = span.StartLinePosition.Line + 1;
        int endLine = span.EndLinePosition.Line + 1;
        string handle = "sym:" + ShortHash(docCommentId);

        INamedTypeSymbol? namedType = symbol as INamedTypeSymbol;
        INamedTypeSymbol? typeForBases = namedType ?? symbol.ContainingType;
        string typeKind = DescribeTypeKind(symbol);
        bool isTopLevelType = namedType is { ContainingType: null };
        int memberCount = isTopLevelType
            ? namedType!.GetMembers().Count(m => !m.IsImplicitlyDeclared && m is not INamedTypeSymbol)
            : 0;

        string? returnType = symbol is IMethodSymbol m ? m.ReturnType.ToDisplayString() : null;
        string[] paramTypes = symbol is IMethodSymbol pm
            ? pm.Parameters.Select(p => p.Type.ToDisplayString()).ToArray()
            : Array.Empty<string>();

        return new SymbolRecord(
            DocId: docCommentId,
            Handle: handle,
            Name: symbol.Name,
            DisplayName: symbol.ToDisplayString(),
            Kind: symbol.Kind.ToString(),
            TypeKind: typeKind,
            ContainingTypeName: symbol.ContainingType?.Name ?? "",
            IsTopLevelType: isTopLevelType,
            MemberCount: memberCount,
            File: relativePath,
            StartLine: startLine,
            EndLine: endLine,
            Accessibility: symbol.DeclaredAccessibility.ToString(),
            Modifiers: CollectModifiers(symbol),
            BaseTypes: CollectBaseTypes(typeForBases),
            Attributes: CollectAttributes(symbol),
            ReturnType: returnType,
            ParamTypes: paramTypes,
            ProjectName: projectName,
            ProjectId: projectId,
            DocumentId: documentId);
    }

    private static void CollectCallEdges(
        BaseMethodDeclarationSyntax methodDecl, string callerDocId, SemanticModel model,
        List<CallEdge> edges, CancellationToken ct)
    {
        var seen = new HashSet<string>(StringComparer.Ordinal);
        foreach (SyntaxNode candidate in methodDecl.DescendantNodes())
        {
            if (candidate is not (SimpleNameSyntax or BaseObjectCreationExpressionSyntax or ConstructorInitializerSyntax))
                continue;
            if (model.GetSymbolInfo(candidate, ct).Symbol is not IMethodSymbol method) continue;
            string? calleeId = (method.ReducedFrom ?? method).OriginalDefinition.GetDocumentationCommentId();
            if (calleeId is not null && seen.Add(calleeId))
                edges.Add(new CallEdge(callerDocId, calleeId));
        }
    }

    private static bool IsDeclarationNode(SyntaxNode node) =>
        node is BaseTypeDeclarationSyntax or DelegateDeclarationSyntax or BaseMethodDeclarationSyntax
            or PropertyDeclarationSyntax or EventDeclarationSyntax or IndexerDeclarationSyntax
            or VariableDeclaratorSyntax or EnumMemberDeclarationSyntax;

    private static bool IsExternallyVisible(ISymbol symbol) =>
        symbol.DeclaredAccessibility is Accessibility.Public or Accessibility.Internal
            or Accessibility.Protected or Accessibility.ProtectedOrInternal or Accessibility.ProtectedAndInternal;

    private static string DescribeTypeKind(ISymbol symbol) => symbol switch
    {
        INamedTypeSymbol { TypeKind: TypeKind.Interface } => "Interface",
        INamedTypeSymbol { TypeKind: TypeKind.Enum } => "Enum",
        INamedTypeSymbol { TypeKind: TypeKind.Delegate } => "Delegate",
        INamedTypeSymbol { TypeKind: TypeKind.Struct, IsRecord: true } => "RecordStruct",
        INamedTypeSymbol { TypeKind: TypeKind.Struct } => "Struct",
        INamedTypeSymbol { TypeKind: TypeKind.Class, IsRecord: true } => "Record",
        INamedTypeSymbol { TypeKind: TypeKind.Class } => "Class",
        IMethodSymbol { MethodKind: MethodKind.Constructor or MethodKind.StaticConstructor } => "Constructor",
        _ => "",
    };

    private static string[] CollectModifiers(ISymbol symbol)
    {
        var list = new List<string>(4);
        if (symbol.IsStatic) list.Add("static");
        if (symbol.IsAbstract) list.Add("abstract");
        if (symbol.IsVirtual) list.Add("virtual");
        if (symbol.IsOverride) list.Add("override");
        if (symbol.IsSealed) list.Add("sealed");
        if (symbol is IMethodSymbol { IsAsync: true }) list.Add("async");
        if (symbol is IFieldSymbol { IsReadOnly: true } or IMethodSymbol { IsReadOnly: true }) list.Add("readonly");
        if (symbol is IFieldSymbol { IsConst: true }) list.Add("const");
        return list.Count == 0 ? Array.Empty<string>() : list.ToArray();
    }

    private static string[] CollectBaseTypes(INamedTypeSymbol? type)
    {
        if (type is null) return Array.Empty<string>();
        var set = new HashSet<string>(StringComparer.Ordinal);
        for (INamedTypeSymbol? current = type.BaseType; current is not null; current = current.BaseType)
            AddTypeIdentifiers(current, set);
        foreach (INamedTypeSymbol iface in type.AllInterfaces)
            AddTypeIdentifiers(iface, set);
        return set.Count == 0 ? Array.Empty<string>() : set.ToArray();
    }

    private static void AddTypeIdentifiers(INamedTypeSymbol type, HashSet<string> set)
    {
        set.Add(type.ToDisplayString());
        if (type.GetDocumentationCommentId() is { Length: > 0 } id) set.Add(id);
        if (!SymbolEqualityComparer.Default.Equals(type, type.OriginalDefinition))
            set.Add(type.OriginalDefinition.ToDisplayString());
    }

    private static string[] CollectAttributes(ISymbol symbol)
    {
        ImmutableArray<AttributeData> attrs = symbol.GetAttributes();
        if (attrs.IsDefaultOrEmpty) return Array.Empty<string>();
        var set = new HashSet<string>(StringComparer.Ordinal);
        foreach (AttributeData attr in attrs)
        {
            if (attr.AttributeClass is null) continue;
            string name = attr.AttributeClass.Name;
            set.Add(name);
            if (name.EndsWith("Attribute", StringComparison.Ordinal) && name.Length > 9)
                set.Add(name[..^9]);
            set.Add(attr.AttributeClass.ToDisplayString());
        }
        return set.Count == 0 ? Array.Empty<string>() : set.ToArray();
    }

    private static DocumentIndexEntry RebindIds(DocumentIndexEntry entry, ProjectId projectId, DocumentId documentId)
    {
        string projStr = projectId.Id.ToString("N");
        string docStr = documentId.Id.ToString("N");
        SymbolRecord[] rebound = entry.Symbols
            .Select(s => s with { ProjectId = projStr, DocumentId = docStr })
            .ToArray();
        return entry with { Symbols = rebound };
    }

    private string ToRelativePath(string fullPath) =>
        Path.GetRelativePath(_solutionDir, fullPath).Replace('\\', '/');

    internal static bool IsBuildOutputPath(string path) =>
        path.Contains(@"\obj\", StringComparison.OrdinalIgnoreCase) ||
        path.Contains("/obj/", StringComparison.OrdinalIgnoreCase);

    internal static string ComputeSha256Hex(string text) =>
        Convert.ToHexString(SHA256.HashData(Encoding.UTF8.GetBytes(text))).ToLowerInvariant();

    internal static string ShortHash(string text) => ComputeSha256Hex(text)[..12];

    public void Dispose()
    {
        if (Interlocked.Exchange(ref _disposed, 1) != 0) return;
        DebounceToken? pending;
        lock (_saveGate)
        {
            pending = _pendingSave;
            _pendingSave = null;
        }
        pending?.Cancel();
    }
}
