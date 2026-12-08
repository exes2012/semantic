#pragma warning disable CA1506 // Semantic helpers bridge O(1) index lookups, Roslyn symbol resolution, and syntax utilities.
namespace Semantic.Core;

public sealed partial class WorkspaceHost
{
    private async Task<(ISymbol? symbol, SyntaxNode? node)> ResolveAsync(string symbolId, CancellationToken ct)
    {
        long epoch = SolutionEpoch;
        if (_resolveCache.TryGetValue(symbolId, out var cached) && cached.Epoch == epoch)
            return (cached.Symbol, cached.Node);

        // P1 O(1) Fast Path: look up DocId -> (ProjectId, DocumentId) BEFORE any project scan!
        (ISymbol? symbol, SyntaxNode? node) resolved = await ResolveViaIndexAsync(symbolId, ct).ConfigureAwait(false);
        if (resolved.symbol is null)
            resolved = await ResolveByIdAsync(symbolId, ct).ConfigureAwait(false);
        if (resolved.symbol is null)
            resolved = await ResolveByScanAsync(symbolId, ct).ConfigureAwait(false);

        _resolveCache[symbolId] = (epoch, resolved.symbol, resolved.node);
        return resolved;
    }

    private async Task<(ISymbol? symbol, SyntaxNode? node)> ResolveViaIndexAsync(string symbolId, CancellationToken ct)
    {
        if (!_indexStore.TryGetLocation(symbolId, out ProjectId projectId, out DocumentId documentId))
            return (null, null);

        Solution solution = CurrentSolution;
        Project? project = solution.GetProject(projectId);
        if (project is null || !project.SupportsCompilation) return (null, null);

        Compilation? compilation = await project.GetCompilationAsync(ct).ConfigureAwait(false);
        if (compilation is not null)
        {
            ISymbol? symbol = DocumentationCommentId.GetFirstSymbolForDeclarationId(symbolId, compilation);
            if (symbol is not null)
            {
                SyntaxReference? syntaxRef = symbol.DeclaringSyntaxReferences.FirstOrDefault();
                if (syntaxRef is not null)
                    return (symbol, await syntaxRef.GetSyntaxAsync(ct).ConfigureAwait(false));
                if (symbol.IsImplicitlyDeclared &&
                    symbol.ContainingType?.DeclaringSyntaxReferences.FirstOrDefault() is { } typeRef)
                    return (symbol, await typeRef.GetSyntaxAsync(ct).ConfigureAwait(false));
            }
        }

        Document? doc = solution.GetDocument(documentId);
        if (doc is null) return (null, null);
        return await ScanDocumentForSymbolAsync(doc, symbolId, ct).ConfigureAwait(false);
    }

    private async Task<(ISymbol? symbol, SyntaxNode? node)> ResolveByIdAsync(string symbolId, CancellationToken ct)
    {
        foreach (Project project in CurrentSolution.Projects)
        {
            if (!project.SupportsCompilation) continue;
            Compilation? compilation = await project.GetCompilationAsync(ct).ConfigureAwait(false);
            if (compilation is null) continue;
            ISymbol? symbol = DocumentationCommentId.GetFirstSymbolForDeclarationId(symbolId, compilation);
            if (symbol is null) continue;
            SyntaxReference? syntaxRef = symbol.DeclaringSyntaxReferences.FirstOrDefault();
            if (syntaxRef is not null)
                return (symbol, await syntaxRef.GetSyntaxAsync(ct).ConfigureAwait(false));
            if (symbol.IsImplicitlyDeclared &&
                symbol.ContainingType?.DeclaringSyntaxReferences.FirstOrDefault() is { } typeRef)
                return (symbol, await typeRef.GetSyntaxAsync(ct).ConfigureAwait(false));
            if (symbol.Locations.All(location => location.IsInMetadata))
                return (symbol, null);
        }
        return (null, null);
    }

    private async Task<(ISymbol? symbol, SyntaxNode? node)> ResolveByScanAsync(string symbolId, CancellationToken ct)
    {
        foreach (Document document in CurrentSolution.Projects
                     .Where(project => project.SupportsCompilation)
                     .SelectMany(project => project.Documents))
        {
            (ISymbol? symbol, SyntaxNode? node) found = await ScanDocumentForSymbolAsync(document, symbolId, ct)
                .ConfigureAwait(false);
            if (found.symbol is not null) return found;
        }
        return (null, null);
    }

    private static async Task<(ISymbol? symbol, SyntaxNode? node)> ScanDocumentForSymbolAsync(
        Document document, string symbolId, CancellationToken ct)
    {
        SyntaxNode? root = await document.GetSyntaxRootAsync(ct).ConfigureAwait(false);
        SemanticModel? model = await document.GetSemanticModelAsync(ct).ConfigureAwait(false);
        if (root is null || model is null) return (null, null);
        foreach (SyntaxNode declaration in root.DescendantNodes().Where(IsDeclaration))
        {
            ISymbol? declared = model.GetDeclaredSymbol(declaration, ct);
            if (declared?.GetDocumentationCommentId() == symbolId)
                return (declared, declaration);
        }
        return (null, null);
    }

    private async Task<IReadOnlyList<string>> CollectDiagnosticsAsync(DocumentId id, CancellationToken ct)
    {
        Document? document = CurrentSolution.GetDocument(id);
        if (document is null) return Array.Empty<string>();
        SemanticModel? model = await document.GetSemanticModelAsync(ct).ConfigureAwait(false);
        if (model is null) return Array.Empty<string>();
        return model.GetDiagnostics(cancellationToken: ct)
            .Where(d => !d.IsSuppressed && d.Severity is DiagnosticSeverity.Error or DiagnosticSeverity.Warning)
            .OrderByDescending(d => d.Severity)
            .Take(10)
            .Select(d => $"{d.Severity.ToString()[0]} {d.Id} @{d.Location.GetLineSpan().StartLinePosition.Line + 1}: {d.GetMessage(System.Globalization.CultureInfo.InvariantCulture)}")
            .ToList();
    }

    private Project ResolveProject(string? pathOrName)
    {
        if (string.IsNullOrWhiteSpace(pathOrName))
            throw new ArgumentException("project scope requires a file path or project name.");
        Project? byDoc = FindDocument(pathOrName)?.Project;
        if (byDoc is not null) return byDoc;
        Project? byName = CurrentSolution.Projects.FirstOrDefault(p =>
            string.Equals(p.Name, pathOrName, StringComparison.OrdinalIgnoreCase));
        return byName ?? throw new ArgumentException($"No project matches '{pathOrName}'.");
    }

    private static string FormatDiag(Diagnostic d)
    {
        FileLinePositionSpan span = d.Location.GetLineSpan();
        string file = Path.GetFileName(span.Path);
        return $"{d.Severity.ToString()[0]} {d.Id} {file}:{span.StartLinePosition.Line + 1}: {d.GetMessage(System.Globalization.CultureInfo.InvariantCulture)}";
    }

    private static SymbolOutlineEntry? ToOutline(ISymbol symbol, SyntaxNode node)
    {
        string? id = symbol.GetDocumentationCommentId();
        if (string.IsNullOrEmpty(id)) return null;
        FileLinePositionSpan span = node.GetLocation().GetLineSpan();
        return new SymbolOutlineEntry(
            Id: id,
            Kind: symbol.Kind.ToString(),
            Signature: symbol.ToDisplayString(_signatureFormat),
            StartLine: span.StartLinePosition.Line + 1,
            EndLine: span.EndLinePosition.Line + 1);
    }

    private Document? FindDocument(string filePath) => FindDocumentIn(CurrentSolution, filePath);

    private List<Document> FindDocuments(string filePath) => FindDocumentsIn(CurrentSolution, filePath);

    private static Document? FindDocumentIn(Solution solution, string filePath)
    {
        List<Document> matches = FindDocumentsIn(solution, filePath);
        return matches.Count > 0 ? matches[0] : null;
    }

    private static List<Document> FindDocumentsIn(Solution solution, string filePath)
    {
        string target = NormalizePath(filePath);
        var matches = new List<Document>();
        foreach (Project project in solution.Projects)
        {
            foreach (Document document in project.Documents)
            {
                if (document.FilePath is null) continue;
                if (PathMatches(NormalizePath(document.FilePath), target))
                    matches.Add(document);
            }
        }
        return matches;
    }

    private static string NormalizePath(string? p) =>
        (p ?? string.Empty).Replace('/', '\\').TrimEnd('\\').ToLowerInvariant();

    private static bool PathMatches(string? candidate, string? target)
    {
        if (string.IsNullOrEmpty(candidate) || string.IsNullOrEmpty(target))
            return false;
        string normalizedCandidate = NormalizePath(candidate);
        string normalizedTarget = NormalizePath(target);
        return normalizedCandidate == normalizedTarget ||
            normalizedCandidate.EndsWith("\\" + normalizedTarget.TrimStart('\\'), StringComparison.OrdinalIgnoreCase);
    }

    private static string MemberVersion(SyntaxNode node) => ShortHash(node.ToString());

    private static string ShortHash(string text)
    {
        byte[] bytes = SHA256.HashData(Encoding.UTF8.GetBytes(text));
        return Convert.ToHexString(bytes).ToLowerInvariant()[..12];
    }

    private static void WriteFileAtomic(string path, string text)
    {
        string tmp = $"{path}.{Environment.ProcessId}.{Guid.NewGuid():N}.mcptmp";
        File.WriteAllText(tmp, text, _utf8NoBom);
        File.Move(tmp, path, overwrite: true);
    }

    private async Task<string?> SymbolAtFileLineAsync(string target, CancellationToken ct)
    {
        Match match = Regex.Match(target.Trim(), @"^(?<file>.+\.cs):(?<line>\d+)(?::\d+)?$",
            RegexOptions.IgnoreCase);
        if (!match.Success || FindDocument(match.Groups["file"].Value) is not { } document) return null;
        int line = int.Parse(match.Groups["line"].Value, System.Globalization.CultureInfo.InvariantCulture);
        SyntaxNode? root = await document.GetSyntaxRootAsync(ct).ConfigureAwait(false);
        SemanticModel? model = await document.GetSemanticModelAsync(ct).ConfigureAwait(false);
        if (root is null || model is null) return null;
        ISymbol? best = null, enclosing = null;
        foreach (SyntaxNode node in root.DescendantNodes().Where(node =>
            node is MemberDeclarationSyntax or VariableDeclaratorSyntax or EnumMemberDeclarationSyntax))
        {
            if (DeclaredMember(model, node, ct) is not { } symbol) continue;
            if (symbol.Locations.Any(location => location.IsInSource && location.SourceTree == node.SyntaxTree &&
                    location.GetLineSpan().StartLinePosition.Line + 1 == line))
                best = symbol;
            FileLinePositionSpan span = node.GetLocation().GetLineSpan();
            if (span.StartLinePosition.Line + 1 <= line && line <= span.EndLinePosition.Line + 1) enclosing = symbol;
        }
        return (best ?? enclosing)?.GetDocumentationCommentId();
    }

    private static ISymbol? DeclaredMember(SemanticModel model, SyntaxNode node, CancellationToken ct) =>
        node is BaseFieldDeclarationSyntax || model.GetDeclaredSymbol(node, ct) is not { } symbol ||
        symbol.Kind is SymbolKind.Local or SymbolKind.RangeVariable ? null : symbol;
}
