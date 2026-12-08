namespace Semantic.Core;

public sealed partial class WorkspaceHost
{
    /// <summary>Reads a namespace handle ("N:Foo.Bar") as the list of source types it declares. Symbol search
    /// returns namespaces, and every read view on one fell through to the file reader, where "N:" parsed as a
    /// drive letter and failed with "Path escapes the solution root" (sweep1: 42 failures on 7 namespaces).</summary>
    private async Task<AgentResult> ReadNamespaceAsync(string id, string view, int offset, int limit, int? budget,
        CancellationToken ct)
    {
        SortedDictionary<string, INamedTypeSymbol> types = await NamespaceSourceTypesAsync(id, ct);
        if (types.Count == 0) return AgentResult.Error($"Namespace not found in source: {id}");
        object[] items = [.. types.Select(pair => NamespaceTypeItem(pair.Key, pair.Value))];
        string note = view is "auto" or "body" or "members" or "skeleton" ? string.Empty
            : $" View '{view}' applies to types and members; read one of these types instead.";
        return Ok($"Namespace {id[2..]}: {types.Count} source types.{note}",
            Limit(ResultPage<object>.Create(items, Math.Max(0, offset), limit), budget));
    }

    private async Task<SortedDictionary<string, INamedTypeSymbol>> NamespaceSourceTypesAsync(string id, CancellationToken ct)
    {
        var types = new SortedDictionary<string, INamedTypeSymbol>(StringComparer.Ordinal);
        foreach (Project project in CurrentSolution.Projects)
        {
            if (!project.SupportsCompilation || await project.GetCompilationAsync(ct) is not { } compilation) continue;
            if (DocumentationCommentId.GetFirstSymbolForDeclarationId(id, compilation) is not INamespaceSymbol ns) continue;
            AddSourceTypes(ns, types, nested: false);
        }
        // "MaterialHubBuild" holds only "MaterialHubBuild.Modules": list the nested namespaces' types instead.
        if (types.Count == 0)
            foreach (Project project in CurrentSolution.Projects)
                if (project.SupportsCompilation && await project.GetCompilationAsync(ct) is { } compilation &&
                    DocumentationCommentId.GetFirstSymbolForDeclarationId(id, compilation) is INamespaceSymbol ns)
                    AddSourceTypes(ns, types, nested: true);
        return types;
    }

    private static void AddSourceTypes(INamespaceSymbol ns, SortedDictionary<string, INamedTypeSymbol> types, bool nested)
    {
        foreach (INamedTypeSymbol type in ns.GetTypeMembers())
            if (type.Locations.Any(location => location.IsInSource) && type.GetDocumentationCommentId() is { } typeId)
                types.TryAdd(typeId, type);
        if (nested)
            foreach (INamespaceSymbol child in ns.GetNamespaceMembers())
                AddSourceTypes(child, types, nested: true);
    }

    private object NamespaceTypeItem(string typeId, INamedTypeSymbol type)
    {
        FileLinePositionSpan span = type.Locations.First(location => location.IsInSource).GetLineSpan();
        return new
        {
            handle = Handle(typeId),
            id = typeId,
            kind = type.TypeKind.ToString(),
            name = type.ToDisplayString(),
            file = Relative(span.Path),
            line = span.StartLinePosition.Line + 1,
        };
    }
}
