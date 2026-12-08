#pragma warning disable CA1506 // Feature closure walks the indexed call graph and Roslyn dispatch targets.
using Semantic.Core.Indexing;

namespace Semantic.Core;

public sealed partial class WorkspaceHost
{
    private const int MaxClosureMethods = 5000;
    private const int HubCallers = 20;
    private const int HubDispatchTargets = 8;

    private sealed record ClosureFile(string File, string Via, int Methods, int Depth);

    private async Task<(ResultPage<object> Page, int Methods)> FeatureClosureAsync(string id, int offset, int limit,
        CancellationToken ct)
    {
        IndexSnapshot snapshot = await GetIndexSnapshotAsync(ct).ConfigureAwait(false);
        (ISymbol? entry, _) = await ResolveAsync(id, ct).ConfigureAwait(false);
        if (entry is null || !snapshot.PrimaryByDocId.ContainsKey(id))
        {
            return (ResultPage<object>.Create(new object[] { new { error = "closure requires a source type or method." } },
                offset, limit), 0);
        }

        var hubs = new HashSet<string>(StringComparer.Ordinal);
        Dictionary<string, int> reached = await WalkClosureAsync(entry, snapshot, hubs, ct).ConfigureAwait(false);
        object[] files = await ClosureFilesAsync(reached, hubs, snapshot, ct).ConfigureAwait(false);
        return (ResultPage<object>.Create(files, offset, limit), reached.Count);
    }

    private async Task<Dictionary<string, int>> WalkClosureAsync(ISymbol entry, IndexSnapshot snapshot,
        HashSet<string> hubs, CancellationToken ct)
    {
        var reached = new Dictionary<string, int>(StringComparer.Ordinal);
        var queue = new Queue<string>();
        void Visit(string? methodId, int depth)
        {
            if (methodId is not null && snapshot.PrimaryByDocId.ContainsKey(methodId)
                && reached.Count < MaxClosureMethods && reached.TryAdd(methodId, depth))
            {
                queue.Enqueue(methodId);
            }
        }

        if (entry is INamedTypeSymbol type)
        {
            foreach (IMethodSymbol seed in type.GetMembers().OfType<IMethodSymbol>().Where(m => !m.IsImplicitlyDeclared))
                Visit(seed.GetDocumentationCommentId(), 0);
        }
        else
        {
            Visit(entry.GetDocumentationCommentId(), 0);
        }

        while (queue.Count > 0)
        {
            string current = queue.Dequeue();
            int next = reached[current] + 1;
            string[]? successors = await SuccessorIdsAsync(current, next > 1, snapshot, ct).ConfigureAwait(false);
            if (successors is null) hubs.Add(current);
            else foreach (string successor in successors) Visit(successor, next);
        }
        return reached;
    }

    private async Task<string[]?> SuccessorIdsAsync(string methodId, bool canBeHub, IndexSnapshot snapshot,
        CancellationToken ct)
    {
        if (canBeHub && (snapshot.Callers.GetValueOrDefault(methodId)?.Length ?? 0) > HubCallers) return null;
        (ISymbol? symbol, _) = await ResolveAsync(methodId, ct).ConfigureAwait(false);
        string[] dispatchTargets = symbol is null
            ? Array.Empty<string>()
            : (await DispatchTargetsAsync(symbol, ct).ConfigureAwait(false))
                .Select(s => s.GetDocumentationCommentId())
                .Where(id => id is not null).Cast<string>().ToArray();
        if (dispatchTargets.Length > HubDispatchTargets) return null;
        string[] callees = (snapshot.Callees.GetValueOrDefault(methodId) ?? Array.Empty<string>())
            .Where(snapshot.PrimaryByDocId.ContainsKey).ToArray();
        return [.. callees, .. dispatchTargets];
    }

    private async Task<object[]> ClosureFilesAsync(Dictionary<string, int> reached, HashSet<string> hubs,
        IndexSnapshot snapshot, CancellationToken ct)
    {
        var methodsPerFile = new Dictionary<string, int>(StringComparer.OrdinalIgnoreCase);
        var depthPerFile = new Dictionary<string, int>(StringComparer.OrdinalIgnoreCase);
        var expandedFiles = new HashSet<string>(StringComparer.OrdinalIgnoreCase);
        var typeFiles = new Dictionary<string, int>(StringComparer.OrdinalIgnoreCase);

        foreach ((string methodId, int depth) in reached)
        {
            bool hub = hubs.Contains(methodId);
            if (snapshot.PrimaryByDocId.TryGetValue(methodId, out SymbolRecord? record))
            {
                string file = record.File;
                methodsPerFile[file] = methodsPerFile.GetValueOrDefault(file) + 1;
                depthPerFile[file] = Math.Min(depthPerFile.GetValueOrDefault(file, int.MaxValue), depth);
                if (!hub) expandedFiles.Add(file);
            }
            if (hub) continue;

            (ISymbol? method, _) = await ResolveAsync(methodId, ct).ConfigureAwait(false);
            if (method is null) continue;
            foreach (INamedTypeSymbol named in SignatureTypes(method))
                foreach (string file in SourceFiles(named))
                    typeFiles[file] = Math.Min(typeFiles.GetValueOrDefault(file, int.MaxValue), depth);
        }

        return methodsPerFile
            .Select(pair => new ClosureFile(pair.Key, expandedFiles.Contains(pair.Key) ? "call" : "hub", pair.Value,
                depthPerFile[pair.Key]))
            .Concat(typeFiles.Where(pair => !methodsPerFile.ContainsKey(pair.Key))
                .Select(pair => new ClosureFile(pair.Key, "type", 0, pair.Value)))
            .OrderBy(file => file.Depth).ThenByDescending(file => file.Methods)
            .ThenBy(file => file.File, StringComparer.Ordinal)
            .Cast<object>().ToArray();
    }

    private async Task<IEnumerable<ISymbol>> DispatchTargetsAsync(ISymbol method, CancellationToken ct)
    {
        if (method.ContainingType?.TypeKind == TypeKind.Interface)
            return await SymbolFinder.FindImplementationsAsync(method, CurrentSolution, cancellationToken: ct).ConfigureAwait(false);
        if (method.IsAbstract || method.IsVirtual || method.IsOverride)
            return await SymbolFinder.FindOverridesAsync(method, CurrentSolution, cancellationToken: ct).ConfigureAwait(false);
        return Array.Empty<ISymbol>();
    }

    private IEnumerable<string> SourceFiles(ISymbol symbol) =>
        symbol.Locations.Where(location => location.IsInSource && location.SourceTree?.FilePath is not null)
            .Select(location => Relative(location.SourceTree!.FilePath))
            .Where(file => !file.Contains("/obj/", StringComparison.OrdinalIgnoreCase));

    private static IEnumerable<INamedTypeSymbol> SignatureTypes(ISymbol symbol)
    {
        if (symbol is not IMethodSymbol method) yield break;
        var pending = new Stack<ITypeSymbol>(method.Parameters.Select(parameter => parameter.Type).Append(method.ReturnType));
        if (method.ContainingType is not null) pending.Push(method.ContainingType);
        var seen = new HashSet<ITypeSymbol>(SymbolEqualityComparer.Default);
        while (pending.Count > 0)
        {
            ITypeSymbol type = pending.Pop();
            if (!seen.Add(type)) continue;
            if (type is IArrayTypeSymbol array) { pending.Push(array.ElementType); continue; }
            if (type is not INamedTypeSymbol named) continue;
            foreach (ITypeSymbol argument in named.TypeArguments) pending.Push(argument);
            if (named.Locations.Any(location => location.IsInSource)) yield return named.OriginalDefinition;
        }
    }
}
