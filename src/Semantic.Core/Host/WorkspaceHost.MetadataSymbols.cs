#pragma warning disable CA1506 // Metadata lookup bridges projects, symbol finder, and hit projection.
namespace Semantic.Core;

public sealed partial class WorkspaceHost
{
    private const int MaxMetadataHits = 5;

    private async Task<IReadOnlyList<SymbolHit>> FindMetadataDeclarationsAsync(string name, CancellationToken ct)
    {
        if (string.IsNullOrWhiteSpace(name) || !SyntaxFacts.IsValidIdentifier(name)) return [];
        var hits = new Dictionary<string, SymbolHit>(StringComparer.Ordinal);
        foreach (Project project in CurrentSolution.Projects)
        {
            if (!project.SupportsCompilation) continue;
            IEnumerable<ISymbol> found = await SymbolFinder.FindDeclarationsAsync(project, name, ignoreCase: false,
                SymbolFilter.TypeAndMember, ct).ConfigureAwait(false);
            foreach (ISymbol symbol in found.Where(symbol => symbol.Locations.All(location => location.IsInMetadata)))
            {
                string? id = symbol.GetDocumentationCommentId();
                if (id is null || hits.ContainsKey(id)) continue;
                hits[id] = new SymbolHit(Handle(id), id, symbol.Kind.ToString(), symbol.ToDisplayString(),
                    $"[{symbol.ContainingAssembly?.Name ?? "metadata"}]", 0);
                if (hits.Count >= MaxMetadataHits) return [.. hits.Values];
            }
            if (hits.Count > 0) break;
        }
        return [.. hits.Values];
    }
}
