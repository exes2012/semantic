#pragma warning disable CA1502, CA1506 // Read and diagnostics adapters combine semantic queries, parallel compilation, and file-scoped diagnostics.
using Semantic.Core.Operations;

namespace Semantic.Core;

public sealed partial class WorkspaceHost
{
    private static readonly string[] _noDiagnostics = ["No errors or warnings."];

    /// <summary>Returns the semantic outline for a source file.</summary>
    /// <param name="filePath">File path.</param>
    /// <param name="ct">Cancellation token.</param>
    public async Task<IReadOnlyList<SymbolOutlineEntry>> OutlineAsync(string filePath, CancellationToken ct = default)
    {
        SyncDocumentIfChangedOnDisk(filePath);
        Document document = FindDocument(filePath)
            ?? throw new FileNotFoundException($"No document in workspace matches '{filePath}'.");

        SemanticModel model = await document.GetSemanticModelAsync(ct).ConfigureAwait(false)
            ?? throw new InvalidOperationException($"No semantic model for '{document.Name}'.");
        SyntaxNode? root = await document.GetSyntaxRootAsync(ct).ConfigureAwait(false);
        if (root is null) return Array.Empty<SymbolOutlineEntry>();

        var entries = new List<SymbolOutlineEntry>();
        foreach (SyntaxNode node in root.DescendantNodes())
        {
            ISymbol? symbol = node switch
            {
                BaseTypeDeclarationSyntax or DelegateDeclarationSyntax => model.GetDeclaredSymbol(node, ct),
                MethodDeclarationSyntax or ConstructorDeclarationSyntax or PropertyDeclarationSyntax
                    or EventDeclarationSyntax or IndexerDeclarationSyntax or VariableDeclaratorSyntax
                    => model.GetDeclaredSymbol(node, ct),
                _ => null,
            };
            if (symbol is null) continue;
            SymbolOutlineEntry? entry = ToOutline(symbol, node);
            if (entry is not null) entries.Add(entry);
        }
        return entries;
    }

    /// <summary>Gets semantic details for a symbol handle.</summary>
    /// <param name="symbolId">Symbol handle.</param>
    /// <param name="includeBody">Whether to include source body text.</param>
    /// <param name="ct">Cancellation token.</param>
    public async Task<SymbolDetail?> GetSymbolAsync(string symbolId, bool includeBody, CancellationToken ct = default)
    {
        (ISymbol? symbol, SyntaxNode? node) = await ResolveAsync(symbolId, ct).ConfigureAwait(false);
        if (symbol is null || node is null) return null;

        FileLinePositionSpan span = node.GetLocation().GetLineSpan();
        string filePath = node.SyntaxTree.FilePath;
        string? body = null;
        if (includeBody)
        {
            body = symbol is INamedTypeSymbol type && IsSkeletonType(type)
                ? await SkeletonGenerator.GenerateTypeSkeletonAsync(type, ct).ConfigureAwait(false)
                : node.ToString();
        }

        return new SymbolDetail(
            Id: symbolId,
            Kind: symbol.Kind.ToString(),
            Signature: symbol.ToDisplayString(_signatureFormat),
            FilePath: Relative(filePath),
            StartLine: span.StartLinePosition.Line + 1,
            EndLine: span.EndLinePosition.Line + 1,
            Version: MemberVersion(node),
            Body: body);
    }

    private static bool IsSkeletonType(INamedTypeSymbol type) =>
        type.TypeKind is TypeKind.Class or TypeKind.Struct or TypeKind.Interface;

    /// <summary>Finds semantic references to a symbol.</summary>
    /// <param name="symbolId">Symbol handle.</param>
    /// <param name="offset">Page offset.</param>
    /// <param name="limit">Page size.</param>
    /// <param name="ct">Cancellation token.</param>
    public async Task<ResultPage<ReferenceHit>> FindReferencesAsync(string symbolId, int offset = 0, int limit = 100,
        CancellationToken ct = default)
    {
        (ISymbol? symbol, _) = await ResolveAsync(symbolId, ct).ConfigureAwait(false);
        if (symbol is null) return ResultPage<ReferenceHit>.Create(Array.Empty<ReferenceHit>(), offset, limit);

        IEnumerable<ReferencedSymbol> found = await SymbolFinder.FindReferencesAsync(symbol, CurrentSolution, ct)
            .ConfigureAwait(false);
        var results = new List<ReferenceHit>();
        foreach (ReferencedSymbol reference in found)
            foreach (ReferenceLocation loc in reference.Locations)
            {
                FileLinePositionSpan span = loc.Location.GetLineSpan();
                int line = span.StartLinePosition.Line + 1;
                string file = span.Path;
                string text = (await loc.Document.GetTextAsync(ct).ConfigureAwait(false))
                    .Lines[span.StartLinePosition.Line].ToString().Trim();
                SemanticModel? model = await loc.Document.GetSemanticModelAsync(ct).ConfigureAwait(false);
                ISymbol? enclosing = model?.GetEnclosingSymbol(loc.Location.SourceSpan.Start, ct);
                string? containingId = enclosing?.GetDocumentationCommentId();
                results.Add(new ReferenceHit(Relative(file), line, text,
                    containingId is null ? null : Handle(containingId), enclosing?.ToDisplayString()));
            }
        return ResultPage<ReferenceHit>.Create(results, offset, limit);
    }

    /// <summary>Gets filtered diagnostics as compact strings.</summary>
    /// <param name="scope">Diagnostic scope.</param>
    /// <param name="path">Optional path.</param>
    /// <param name="severity">Optional severity filter.</param>
    /// <param name="code">Optional diagnostic code.</param>
    /// <param name="ct">Cancellation token.</param>
    public async Task<IReadOnlyList<string>> GetDiagnosticsAsync(string scope, string? path,
        string? severity = null, string? code = null, CancellationToken ct = default)
        => (await GetDiagnosticsReportAsync(scope, path, severity, code, level: "semantic", ct).ConfigureAwait(false)).Items;

    /// <summary>Gets filtered diagnostics with suppression counts (P4: single pass, per-file SemanticModel, parallel projects).</summary>
    /// <param name="scope">Diagnostic scope (<c>file</c>, <c>project</c>, <c>solution</c>).</param>
    /// <param name="path">Optional path or project name.</param>
    /// <param name="severity">Optional severity filter.</param>
    /// <param name="code">Optional diagnostic code.</param>
    /// <param name="level">Verification level (<c>syntax</c>, <c>semantic</c>, <c>analyzers</c>).</param>
    /// <param name="ct">Cancellation token.</param>
    public async Task<DiagnosticReport> GetDiagnosticsReportAsync(string scope, string? path,
        string? severity = null, string? code = null, string level = "semantic", CancellationToken ct = default)
    {
        if (string.Equals(scope, "solution", StringComparison.OrdinalIgnoreCase))
            SyncProjectsIfChangedOnDisk(CurrentSolution.Projects);
        else if (string.Equals(scope, "project", StringComparison.OrdinalIgnoreCase) && !string.IsNullOrWhiteSpace(path))
            SyncProjectsIfChangedOnDisk([ResolveProject(path)]);
        else if (!string.IsNullOrWhiteSpace(path))
            SyncDocumentIfChangedOnDisk(path);

        long epoch = SolutionEpoch;
        string normalizedLevel = string.IsNullOrWhiteSpace(level) ? "semantic" : level.ToLowerInvariant();
        string cacheKey = $"{scope}:{path ?? "*"}:{severity ?? "*"}:{code ?? "*"}:{normalizedLevel}";
        if (_diagnosticsCache.TryGetValue(cacheKey, out var cached) &&
            cached.Epoch == epoch &&
            !cached.Task.IsCanceled &&
            !cached.Task.IsFaulted)
        {
            return await cached.Task.ConfigureAwait(false);
        }

        Task<DiagnosticReport> task = ComputeDiagnosticsAsync(scope, path, severity, code, normalizedLevel, ct);
        var entry = (epoch, task);
        _diagnosticsCache[cacheKey] = entry;
        try
        {
            return await task.ConfigureAwait(false);
        }
        catch
        {
            _diagnosticsCache.TryRemove(new KeyValuePair<string, (long Epoch, Task<DiagnosticReport> Task)>(cacheKey, entry));
            throw;
        }
    }

    private async Task<DiagnosticReport> ComputeDiagnosticsAsync(string scope, string? path,
        string? severity, string? code, string level, CancellationToken ct)
    {
        DiagnosticSeverity? requestedSeverity = ParseSeverity(severity);
        if (severity is not null && requestedSeverity is null)
            return new DiagnosticReport([$"Invalid diagnostic severity '{severity}'."], 0);

        bool syntaxOnly = level == "syntax";
        bool runAnalyzers = level == "analyzers";
        string normalizedScope = scope.ToLowerInvariant();

        // P4 Fast Path: single-file diagnostics use SemanticModel.GetDiagnostics across all TFM documents sharing this path.
        if (normalizedScope == "file" && !string.IsNullOrWhiteSpace(path))
        {
            List<Document> targetDocs = FindDocuments(path);
            if (targetDocs.Count == 1)
            {
                return await ComputeSingleFileDiagnosticsAsync(targetDocs[0], requestedSeverity, code, syntaxOnly, runAnalyzers, ct)
                    .ConfigureAwait(false);
            }
            if (targetDocs.Count > 1)
            {
                DiagnosticReport[] perTfm = await Task.WhenAll(targetDocs.Select(doc =>
                    ComputeSingleFileDiagnosticsAsync(doc, requestedSeverity, code, syntaxOnly, runAnalyzers, ct)))
                    .ConfigureAwait(false);
                List<string> merged = perTfm
                    .SelectMany(r => r.Items)
                    .Where(item => !string.Equals(item, _noDiagnostics[0], StringComparison.Ordinal))
                    .Distinct(StringComparer.Ordinal)
                    .Order(StringComparer.Ordinal)
                    .ToList();
                int suppressedSum = perTfm.Sum(r => r.Suppressed);
                return new DiagnosticReport(merged.Count == 0 ? _noDiagnostics : merged, suppressedSum);
            }
        }

        List<Project> projects = normalizedScope switch
        {
            "solution" => CurrentSolution.Projects.ToList(),
            "project" => [ResolveProject(path)],
            _ => ResolveFallbackProjects(path),
        };
        string? targetFile = normalizedScope is not ("solution" or "project") && !string.IsNullOrWhiteSpace(path)
            ? NormalizePath(path) : null;

        var bag = new ConcurrentBag<string>();
        int suppressedTotal = 0;

        await Parallel.ForEachAsync(
            projects,
            new ParallelOptions { CancellationToken = ct, MaxDegreeOfParallelism = Environment.ProcessorCount },
            async (project, token) =>
            {
                (List<string> items, int suppressed) = await DiagnoseProjectAsync(
                    project, targetFile, requestedSeverity, code, syntaxOnly, runAnalyzers, token).ConfigureAwait(false);
                foreach (string item in items) bag.Add(item);
                if (suppressed > 0) Interlocked.Add(ref suppressedTotal, suppressed);
            }).ConfigureAwait(false);

        List<string> ordered = bag.Order(StringComparer.Ordinal).ToList();
        return new DiagnosticReport(ordered.Count == 0 ? _noDiagnostics : ordered, suppressedTotal);
    }

    private static async Task<DiagnosticReport> ComputeSingleFileDiagnosticsAsync(
        Document document, DiagnosticSeverity? requestedSeverity, string? code,
        bool syntaxOnly, bool runAnalyzers, CancellationToken ct)
    {
        var results = new List<string>();
        int suppressed = 0;

        if (syntaxOnly || !document.Project.SupportsCompilation)
        {
            SyntaxTree? syntaxTree = await document.GetSyntaxTreeAsync(ct).ConfigureAwait(false);
            if (syntaxTree is not null)
                FilterDiagnostics(syntaxTree.GetDiagnostics(ct), document.Project, null, requestedSeverity, code, results, ref suppressed);
            return new DiagnosticReport(results.Count == 0 ? _noDiagnostics : results, suppressed);
        }

        SemanticModel? model = await document.GetSemanticModelAsync(ct).ConfigureAwait(false);
        if (model is null)
            return new DiagnosticReport(_noDiagnostics, 0);

        IEnumerable<Diagnostic> diagnostics = model.GetDiagnostics(cancellationToken: ct);
        if (runAnalyzers)
        {
            ImmutableArray<DiagnosticAnalyzer> analyzers = document.Project.AnalyzerReferences
                .SelectMany(r => r.GetAnalyzers(document.Project.Language))
                .ToImmutableArray();
            if (analyzers.Length > 0)
            {
                try
                {
                    CompilationWithAnalyzers withAnalyzers = model.Compilation.WithAnalyzers(
                        analyzers, document.Project.AnalyzerOptions);
                    ImmutableArray<Diagnostic> semDiags = await withAnalyzers
                        .GetAnalyzerSemanticDiagnosticsAsync(model, filterSpan: null, ct).ConfigureAwait(false);
                    ImmutableArray<Diagnostic> synDiags = await withAnalyzers
                        .GetAnalyzerSyntaxDiagnosticsAsync(model.SyntaxTree, ct).ConfigureAwait(false);
                    diagnostics = diagnostics.Concat(semDiags).Concat(synDiags);
                }
#pragma warning disable CA1031 // Third-party analyzer failures fall back to compiler diagnostics with stderr log.
                catch (Exception ex)
                {
                    await Console.Error.WriteLineAsync($"[analyzer-warning] {document.Project.Name}: {ex.Message}")
                        .ConfigureAwait(false);
                }
#pragma warning restore CA1031
            }
        }

        FilterDiagnostics(diagnostics, document.Project, null, requestedSeverity, code, results, ref suppressed);
        return new DiagnosticReport(results.Count == 0 ? _noDiagnostics : results, suppressed);
    }

    private static async Task<(List<string> Items, int Suppressed)> DiagnoseProjectAsync(
        Project project, string? targetFile, DiagnosticSeverity? requestedSeverity, string? code,
        bool syntaxOnly, bool runAnalyzers, CancellationToken ct)
    {
        var items = new List<string>();
        int suppressed = 0;

        if (syntaxOnly || !project.SupportsCompilation)
        {
            foreach (Document doc in project.Documents)
            {
                if (targetFile is not null && !PathMatches(doc.FilePath, targetFile)) continue;
                SyntaxTree? tree = await doc.GetSyntaxTreeAsync(ct).ConfigureAwait(false);
                if (tree is not null)
                    FilterDiagnostics(tree.GetDiagnostics(ct), project, targetFile, requestedSeverity, code, items, ref suppressed);
            }
            return (items, suppressed);
        }

        Compilation? compilation = await project.GetCompilationAsync(ct).ConfigureAwait(false);
        if (compilation is null) return (items, suppressed);

        // P4: single compiler diagnostic pass — NEVER re-run compilation.WithOptions(unsuppressedOptions).GetDiagnostics!
        IEnumerable<Diagnostic> diagnostics = compilation.GetDiagnostics(ct);
        if (runAnalyzers)
        {
            ImmutableArray<DiagnosticAnalyzer> analyzers = project.AnalyzerReferences
                .SelectMany(r => r.GetAnalyzers(project.Language))
                .ToImmutableArray();
            if (analyzers.Length > 0)
            {
                try
                {
                    ImmutableArray<Diagnostic> analyzerDiags = await compilation
                        .WithAnalyzers(analyzers, project.AnalyzerOptions)
                        .GetAnalyzerDiagnosticsAsync(ct).ConfigureAwait(false);
                    diagnostics = diagnostics.Concat(analyzerDiags);
                }
#pragma warning disable CA1031 // Third-party analyzer failures fall back to compiler diagnostics with stderr log.
                catch (Exception ex)
                {
                    await Console.Error.WriteLineAsync($"[analyzer-warning] {project.Name}: {ex.Message}")
                        .ConfigureAwait(false);
                }
#pragma warning restore CA1031
            }
        }

        FilterDiagnostics(diagnostics, project, targetFile, requestedSeverity, code, items, ref suppressed);
        return (items, suppressed);
    }

    private static void FilterDiagnostics(
        IEnumerable<Diagnostic> diagnostics, Project project, string? targetFile,
        DiagnosticSeverity? requestedSeverity, string? code, List<string> output, ref int suppressed)
    {
        foreach (Diagnostic d in diagnostics)
        {
            if (d.IsSuppressed || (project.CompilationOptions?.SpecificDiagnosticOptions
                .TryGetValue(d.Id, out ReportDiagnostic suppression) == true && suppression == ReportDiagnostic.Suppress))
            {
                suppressed++;
                continue;
            }
            if (requestedSeverity is not null && d.Severity != requestedSeverity) continue;
            if (requestedSeverity is null && d.Severity is not (DiagnosticSeverity.Error or DiagnosticSeverity.Warning)) continue;
            if (code is not null && !string.Equals(d.Id, code, StringComparison.OrdinalIgnoreCase)) continue;
            if (targetFile is not null && !PathMatches(d.Location.GetLineSpan().Path, targetFile)) continue;
            output.Add(FormatDiag(d));
        }
    }

    private List<Project> ResolveFallbackProjects(string? path)
    {
        if (FindDocument(path ?? "")?.Project is { } docProject) return [docProject];
        if (CurrentSolution.Projects.FirstOrDefault(proj =>
                proj.Name.Equals(path, StringComparison.OrdinalIgnoreCase)) is { } namedProj)
            return [namedProj];
        return CurrentSolution.Projects.ToList();
    }

    private static DiagnosticSeverity? ParseSeverity(string? value) => value?.ToLowerInvariant() switch
    {
        null => null,
        "error" => DiagnosticSeverity.Error,
        "warning" => DiagnosticSeverity.Warning,
        "info" or "information" => DiagnosticSeverity.Info,
        _ => null,
    };

    /// <summary>Gets fast per-file semantic diagnostics for a bounded set of edited files.</summary>
    /// <param name="paths">File paths.</param>
    /// <param name="ct">Cancellation token.</param>
    public async Task<IReadOnlyList<string>> GetDiagnosticsForFilesAsync(IEnumerable<string> paths,
        CancellationToken ct = default)
    {
        HashSet<string> normalized = paths.Select(p => NormalizePath(Path.GetFullPath(p)))
            .ToHashSet(StringComparer.OrdinalIgnoreCase);
        List<Document> targetDocs = CurrentSolution.Projects
            .Where(p => p.SupportsCompilation)
            .SelectMany(p => p.Documents)
            .Where(d => d.FilePath is not null && normalized.Contains(NormalizePath(d.FilePath)))
            .ToList();

        var results = new ConcurrentBag<string>();
        await Parallel.ForEachAsync(
            targetDocs,
            new ParallelOptions { CancellationToken = ct, MaxDegreeOfParallelism = Environment.ProcessorCount },
            async (document, token) =>
            {
                SemanticModel? model = await document.GetSemanticModelAsync(token).ConfigureAwait(false);
                if (model is null) return;
                foreach (Diagnostic diagnostic in model.GetDiagnostics(cancellationToken: token))
                {
                    if (diagnostic.IsSuppressed || diagnostic.Severity is not (DiagnosticSeverity.Error or DiagnosticSeverity.Warning))
                        continue;
                    results.Add(FormatDiag(diagnostic));
                }
            }).ConfigureAwait(false);

        string[] ordered = results.Order(StringComparer.Ordinal).Take(100).ToArray();
        return ordered.Length == 0 ? _noDiagnostics : ordered;
    }
}
