#pragma warning disable CA1506 // Graph views bridge indexed call graphs, Roslyn references, and bounded projections.
using Semantic.Core.Indexing;

namespace Semantic.Core;

public sealed partial class WorkspaceHost
{
    private async Task<ResultPage<object>> MembersAsync(string id, int offset, int limit, CancellationToken ct)
    {
        (ISymbol? symbol, _) = await ResolveAsync(id, ct).ConfigureAwait(false);
        if (symbol is not INamedTypeSymbol type)
            return ResultPage<object>.Create(new object[] { new { error = "members view requires a named type." } }, offset, limit);
        return BuildTypeMembersPage(type, offset, limit);
    }

    private async Task<AgentResult?> TryReadTypeOutlineAsync(
        string id, int offset, int limit, int? budget, CancellationToken ct)
    {
        (ISymbol? symbol, _) = await ResolveAsync(id, ct).ConfigureAwait(false);
        if (symbol is not INamedTypeSymbol type)
            return null;

        string[] parts = type.Locations
            .Where(l => l.IsInSource && l.SourceTree?.FilePath is { Length: > 0 })
            .Select(l => Relative(l.SourceTree!.FilePath).Replace('\\', '/'))
            .Distinct(StringComparer.OrdinalIgnoreCase)
            .OrderBy(p => p, StringComparer.OrdinalIgnoreCase)
            .ToArray();

        // Compact text is ~2.5x denser than raw JSON; fit JSON budget to ~2x target compact chars so multi-target batches all fit inline.
        int jsonBudget = Math.Clamp((budget ?? 6000) * 2, 1200, 14_000);
        ResultPage<object> page = BuildTypeMembersPage(type, offset, limit).FitBudget(jsonBudget);
        return Ok($"Type outline for '{type.Name}' ({page.Returned} of {page.Total} member(s){(parts.Length > 1 ? $" across {parts.Length} partial file(s)" : string.Empty)}).",
            new
            {
                type = type.ToDisplayString(_signatureFormat),
                kind = type.TypeKind.ToString(),
                file = parts.FirstOrDefault(),
                parts = parts.Length > 1 ? parts : null,
                items = page.Items,
                offset,
                limit,
                returned = page.Returned,
                total = page.Total,
                truncated = page.Truncated,
                nextOffset = page.NextOffset,
            });
    }

    private ResultPage<object> BuildTypeMembersPage(INamedTypeSymbol type, int offset, int limit)
    {
        var entries = new List<(int AccessRank, string File, int Line, string Name, object Item)>();
        foreach (ISymbol member in type.GetMembers())
        {
            if (member.IsImplicitlyDeclared) continue;
            if (member.Kind is not (SymbolKind.Method or SymbolKind.Property or
                SymbolKind.Field or SymbolKind.Event or SymbolKind.NamedType))
                continue;
            if (member is IMethodSymbol method &&
                method.MethodKind is MethodKind.PropertyGet or MethodKind.PropertySet or
                    MethodKind.EventAdd or MethodKind.EventRemove or MethodKind.EventRaise)
                continue;

            string? relFile = null;
            int startLine = 0;
            int endLine = 0;
            Location? loc = member.Locations.FirstOrDefault(l => l.IsInSource);
            if (loc is not null)
            {
                FileLinePositionSpan span = loc.GetLineSpan();
                if (!string.IsNullOrEmpty(span.Path))
                    relFile = Relative(span.Path).Replace('\\', '/');
                startLine = span.StartLinePosition.Line + 1;
                endLine = span.EndLinePosition.Line + 1;
            }

            string? memberId = member.GetDocumentationCommentId();
            object item = new
            {
                id = memberId,
                handle = memberId is not null ? Handle(memberId) : null,
                name = member.Name,
                kind = member.Kind.ToString(),
                signature = member.ToDisplayString(_signatureFormat),
                accessibility = member.DeclaredAccessibility.ToString(),
                isStatic = member.IsStatic,
                file = relFile,
                line = startLine > 0 ? startLine : (int?)null,
                endLine = endLine > startLine ? endLine : (int?)null,
            };
            int accessRank = member.DeclaredAccessibility switch
            {
                Accessibility.Public => 0,
                Accessibility.Internal or Accessibility.ProtectedOrInternal => 1,
                Accessibility.Protected or Accessibility.ProtectedAndInternal => 2,
                _ => 3,
            };
            entries.Add((accessRank, relFile ?? string.Empty, startLine, member.Name, item));
        }

        object[] ordered = entries
            .OrderBy(e => e.AccessRank)
            .ThenBy(e => e.File, StringComparer.OrdinalIgnoreCase)
            .ThenBy(e => e.Line)
            .ThenBy(e => e.Name, StringComparer.OrdinalIgnoreCase)
            .Select(e => e.Item)
            .ToArray();
        return ResultPage<object>.Create(ordered, offset, limit);
    }

    private async Task<ResultPage<object>> CallPathAsync(string fromId, string? toId, int offset, int limit,
        CancellationToken ct)
    {
        if (string.IsNullOrWhiteSpace(toId))
            return ResultPage<object>.Create(new object[] { new { found = false, error = "read(view='path') requires arguments.to." } }, offset, limit);
        fromId = ExpandHandle(fromId);
        toId = ExpandHandle(toId);
        (ISymbol? from, _) = await ResolveAsync(fromId, ct).ConfigureAwait(false);
        (ISymbol? to, _) = await ResolveAsync(toId, ct).ConfigureAwait(false);
        if (from is null || to is null)
            return ResultPage<object>.Create(new object[] { new { found = false, error = "path endpoint was not found." } }, offset, limit);
        IndexSnapshot snapshot = await GetIndexSnapshotAsync(ct).ConfigureAwait(false);
        var previous = new Dictionary<string, string?>(StringComparer.Ordinal) { [fromId] = null };
        var queue = new Queue<string>([fromId]);
        while (queue.Count > 0 && !previous.ContainsKey(toId))
        {
            string current = queue.Dequeue();
            foreach (string next in snapshot.Callees.GetValueOrDefault(current) ?? Array.Empty<string>())
            {
                if (!previous.ContainsKey(next))
                {
                    previous[next] = current;
                    queue.Enqueue(next);
                }
            }
        }
        if (!previous.ContainsKey(toId))
            return ResultPage<object>.Create(new object[] { new { found = false, error = "path not found", from = fromId, to = toId } }, offset, limit);
        var chain = new List<string>();
        for (string? current = toId; current is not null; current = previous[current]) chain.Add(current);
        chain.Reverse();
        var items = new List<object>();
        for (int index = 0; index < chain.Count; index++)
        {
            (ISymbol? symbol, SyntaxNode? node) = await ResolveAsync(chain[index], ct).ConfigureAwait(false);
            if (symbol is null || node is null) continue;
            items.Add(new
            {
                handle = Handle(chain[index]),
                id = chain[index],
                name = symbol.ToDisplayString(),
                kind = symbol.Kind.ToString(),
                file = Relative(node.SyntaxTree.FilePath),
                line = node.GetLocation().GetLineSpan().StartLinePosition.Line + 1,
                distance = index,
            });
        }
        return ResultPage<object>.Create(items, offset, limit);
    }

    private async Task<ResultPage<object>> ImpactAsync(string id, int depth, int offset, int limit,
        CancellationToken ct)
    {
        (ISymbol? symbol, _) = await ResolveAsync(id, ct).ConfigureAwait(false);
        if (symbol is null)
            return ResultPage<object>.Create(new object[] { new { error = "Symbol not found." } }, offset, limit);
        ResultPage<object> callers = await RelatedSymbolsAsync(id, "callers", 0, 200, depth, ct).ConfigureAwait(false);
        IEnumerable<ReferencedSymbol> references = await SymbolFinder.FindReferencesAsync(symbol, CurrentSolution, ct).ConfigureAwait(false);
        var signatureUsers = new HashSet<string>(StringComparer.Ordinal);
        var projects = new HashSet<string>(StringComparer.OrdinalIgnoreCase);
        foreach (ReferenceLocation location in references.SelectMany(reference => reference.Locations))
        {
            projects.Add(location.Document.Project.Name);
            SemanticModel? model = await location.Document.GetSemanticModelAsync(ct).ConfigureAwait(false);
            ISymbol? enclosing = model?.GetEnclosingSymbol(location.Location.SourceSpan.Start, ct);
            if (enclosing?.ContainingType is not null) signatureUsers.Add(enclosing.ContainingType.ToDisplayString());
        }
        string[] tests = (await FindRelatedTestsAsync(symbol, ct).ConfigureAwait(false))
            .Select(test => test.ToDisplayString()).Distinct().ToArray();
        object impact = new
        {
            symbol = id,
            callers = callers.Items,
            callersTotal = callers.Total,
            signatureUsers = signatureUsers.Order(StringComparer.Ordinal).ToArray(),
            relatedTests = tests,
            affectedProjects = projects.Order(StringComparer.OrdinalIgnoreCase).ToArray(),
            configurations = DetectConfigurations(),
        };
        return ResultPage<object>.Create([impact], offset, limit);
    }

    private async Task<ResultPage<object>> FileDependenciesAsync(string filePath, int offset, int limit,
        CancellationToken ct)
    {
        Document? document = FindDocument(filePath);
        if (document is null)
            return ResultPage<object>.Create(new object[] { new { error = $"File not found: {filePath}" } }, offset, limit);
        SemanticModel? model = await document.GetSemanticModelAsync(ct).ConfigureAwait(false);
        SyntaxNode? root = await document.GetSyntaxRootAsync(ct).ConfigureAwait(false);
        if (model is null || root is null) return ResultPage<object>.Create(Array.Empty<object>(), offset, limit);
        string[] uses = root.DescendantNodes().Select(node => model.GetSymbolInfo(node, ct).Symbol)
            .Where(symbol => symbol?.Locations.Any(location => location.IsInSource) == true)
            .Select(symbol => symbol!.GetDocumentationCommentId() ?? symbol.ToDisplayString())
            .Distinct(StringComparer.Ordinal).Order(StringComparer.Ordinal).ToArray();
        IndexSnapshot snapshot = await GetIndexSnapshotAsync(ct).ConfigureAwait(false);
        HashSet<string> declared = root.DescendantNodes().Select(node => model.GetDeclaredSymbol(node, ct))
            .OfType<IMethodSymbol>().Select(method => method.GetDocumentationCommentId())
            .Where(id => id is not null).Cast<string>().ToHashSet(StringComparer.Ordinal);
        string[] usedBy = snapshot.Callers.Where(pair => pair.Value.Any(declared.Contains)).Select(pair => pair.Key)
            .Distinct(StringComparer.Ordinal).Order(StringComparer.Ordinal).ToArray();
        object result = new { file = Relative(document.FilePath), uses, usedBy };
        return ResultPage<object>.Create([result], offset, limit);
    }
}
