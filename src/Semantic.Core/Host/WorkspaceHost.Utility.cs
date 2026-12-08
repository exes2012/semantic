#pragma warning disable CA1502, CA1506 // Utility methods coordinate handles, call-graph traversals, and bounded serialization.
using Semantic.Core.Indexing;

namespace Semantic.Core;

public sealed partial class WorkspaceHost
{
    private readonly ConcurrentDictionary<string, string> _handles = new();
    private readonly ConcurrentQueue<string> _handleOrder = new();

    private AgentResult Ok(string summary, object? data = null) => new("ok", summary, data,
        new VersionStamp(SolutionEpoch), Degraded: Degraded);

    private AgentResult Wrap(EditResult edit) => new(edit.Status.ToLowerInvariant(), edit.Message ?? edit.Status,
        new { edit.NewVersion, edit.Diagnostics }, new VersionStamp(SolutionEpoch, Symbol: edit.NewVersion),
        Degraded: Degraded);

    private string Handle(string id)
    {
        string handle = "sym:" + ShortHash(id);
        if (_handles.TryAdd(handle, id)) _handleOrder.Enqueue(handle);
        while (_handles.Count > 10_000 && _handleOrder.TryDequeue(out string? stale))
            _handles.TryRemove(stale, out _);
        return handle;
    }

    private string ExpandHandle(string value)
    {
        if (_handles.TryGetValue(value, out string? id)) return id;
        if (value.StartsWith("sym:", StringComparison.Ordinal) &&
            _indexStore.TryExpandHandle(value, out string? indexedDocId))
        {
            Handle(indexedDocId);
            return indexedDocId;
        }
        return value;
    }

    private static bool IsDeclaration(SyntaxNode node) => node is BaseTypeDeclarationSyntax or DelegateDeclarationSyntax
        or BaseMethodDeclarationSyntax or PropertyDeclarationSyntax or EventDeclarationSyntax or IndexerDeclarationSyntax
        or VariableDeclaratorSyntax;

    private string Relative(string? path) => path is null ? "" : Path.GetRelativePath(Path.GetDirectoryName(SolutionPath)!, path).Replace('\\', '/');

    private IReadOnlyList<string> DetectConfigurations() => SolutionConfigurationDiscovery.Read(SolutionPath);

    private object BuildTree(string? relative, int depth)
    {
        string solutionRoot = Path.TrimEndingDirectorySeparator(Path.GetFullPath(Path.GetDirectoryName(SolutionPath)!));
        string root = Path.TrimEndingDirectorySeparator(Path.GetFullPath(Path.Combine(solutionRoot, relative ?? ".")));
        if (!string.Equals(root, solutionRoot, StringComparison.OrdinalIgnoreCase) &&
            !root.StartsWith(solutionRoot + Path.DirectorySeparatorChar, StringComparison.OrdinalIgnoreCase))
        {
            throw new InvalidOperationException("Tree path is outside solution root.");
        }
        object Walk(DirectoryInfo dir, int level) => new
        {
            name = dir.Name,
            files = dir.EnumerateFiles().Where(f => f.Name is not ".DS_Store").Select(f => f.Name).Order().Take(100).ToList(),
            directories = level >= depth ? Array.Empty<object>() : dir.EnumerateDirectories()
                .Where(d => !Workspace.WorkspacePathPolicy.IsIgnoredSegment(d.Name)).OrderBy(d => d.Name)
                .Select(d => Walk(d, level + 1)).ToArray(),
        };
        return Walk(new DirectoryInfo(root), 0);
    }

    private static object Limit(object value, int? budget)
    {
        if (budget is null) return value;
        string json = JsonSerializer.Serialize(value);
        int maxChars = Math.Clamp(budget.Value * 4, 400, 12_000);
        if (json.Length <= maxChars) return value;
        if (value is System.Collections.IEnumerable sequence && value is not string)
        {
            JsonElement[] items = sequence.Cast<object?>().Select(item => JsonSerializer.SerializeToElement(item)).ToArray();
            return ResultPage<JsonElement>.Create(items, 0, items.Length).FitBudget(maxChars);
        }
        return new ResultPage<object>([value], 1, 1, true, TruncationReason: "single item exceeds budget");
    }

    private static ResultPage<T> Limit<T>(ResultPage<T> value, int? budget)
    {
        if (budget is null) return value;
        int maxChars = Math.Clamp(budget.Value * 4, 400, 12_000);
        return JsonSerializer.Serialize(value).Length <= maxChars ? value : value.FitBudget(maxChars);
    }

    private static string Clip(string text, int max) => text.Length <= max ? text : text[..max] + "…";

    private static string[] CleanupTasks(string profile) => profile switch
    {
        "format" => ["format"],
        "imports" => ["remove-unused-imports", "format"],
        "full" or "analyzer-fix" => ["remove-unused-imports", "simplify-names", "organize-imports",
            "editorconfig-format", "analyzer-code-fixes", "diagnostics"],
        _ => ["remove-unused-imports", "simplify-names", "organize-imports", "editorconfig-format", "diagnostics"],
    };

    private static string StoreArtifact(string kind, string content)
    {
        string id = Guid.NewGuid().ToString("N");
        string dir = Path.Combine(Environment.GetFolderPath(Environment.SpecialFolder.LocalApplicationData), "semantic", "artifacts");
        Directory.CreateDirectory(dir);
        PruneArtifacts(dir, 200, TimeSpan.FromDays(14));
        File.WriteAllText(Path.Combine(dir, id + ".log"), content, _utf8NoBom);
        return $"artifact://{kind}/{id}";
    }

    private static void PruneArtifacts(string directory, int keepNewest, TimeSpan maxAge)
    {
        try
        {
            FileInfo[] files = new DirectoryInfo(directory).EnumerateFiles("*.log")
                .OrderByDescending(file => file.LastWriteTimeUtc).ToArray();
            DateTime cutoff = DateTime.UtcNow - maxAge;
            foreach (FileInfo file in files.Skip(keepNewest)
                .Concat(files.Take(keepNewest).Where(f => f.LastWriteTimeUtc < cutoff))
                .DistinctBy(f => f.FullName))
            {
                try { file.Delete(); }
                catch (Exception ex) when (ex is IOException or UnauthorizedAccessException)
                {
                    Console.Error.WriteLine($"[artifacts] prune skipped '{file.Name}': {ex.Message}");
                }
            }
        }
        catch (Exception ex) when (ex is DirectoryNotFoundException or IOException or UnauthorizedAccessException)
        {
            Console.Error.WriteLine($"[artifacts] directory prune skipped: {ex.Message}");
        }
    }

    private static string[] TypeMethodIds(INamedTypeSymbol type) =>
        [.. type.GetMembers().OfType<IMethodSymbol>()
            .Select(method => method.GetDocumentationCommentId())
            .Where(methodId => methodId is not null).Cast<string>()];

    private Task<ResultPage<object>> RelatedSymbolsAsync(string id, string view, int offset, int limit,
        CancellationToken ct)
        => RelatedSymbolsAsync(id, view, offset, limit, 1, ct);

    private async Task<ResultPage<object>> RelatedSymbolsAsync(string id, string view, int offset, int limit,
        int depth, CancellationToken ct)
    {
        (ISymbol? symbol, SyntaxNode? node) = await ResolveAsync(id, ct).ConfigureAwait(false);
        if (symbol is null)
            return ResultPage<object>.Create(new object[] { new { error = $"Symbol not found: {id}" } }, offset, limit);

        if (view is "callers" or "callees")
        {
            IndexSnapshot snapshot = await GetIndexSnapshotAsync(ct).ConfigureAwait(false);
            depth = Math.Clamp(depth, 1, 6);
            string[] seeds = symbol is INamedTypeSymbol type ? TypeMethodIds(type) : [id];
            var distances = seeds.ToDictionary(seed => seed, _ => 0, StringComparer.Ordinal);
            distances.TryAdd(id, 0);
            var queue = new Queue<string>(seeds);
            while (queue.Count > 0)
            {
                string current = queue.Dequeue();
                int currentDistance = distances[current];
                if (currentDistance >= depth) continue;
                string[] next = view == "callers"
                    ? snapshot.Callers.GetValueOrDefault(current) ?? Array.Empty<string>()
                    : snapshot.Callees.GetValueOrDefault(current) ?? Array.Empty<string>();
                foreach (string relatedId in next)
                {
                    if (!distances.ContainsKey(relatedId))
                    {
                        distances[relatedId] = currentDistance + 1;
                        queue.Enqueue(relatedId);
                    }
                }
            }

            var mapped = new List<object>();
            var seedSet = new HashSet<string>(seeds.Append(id), StringComparer.Ordinal);
            foreach (KeyValuePair<string, int> relatedPair in distances
                         .Where(pair => pair.Value > 0)
                         .OrderBy(pair => pair.Value)
                         .ThenBy(pair => pair.Key))
            {
                string relatedId = relatedPair.Key;
                (ISymbol? relatedSymbol, SyntaxNode? relatedNode) = await ResolveAsync(relatedId, ct).ConfigureAwait(false);
                if (view == "callees" && relatedSymbol is not null && relatedNode is null)
                {
                    mapped.Add(new
                    {
                        id = relatedId,
                        kind = relatedSymbol.Kind.ToString(),
                        name = relatedSymbol.ToDisplayString(),
                        distance = relatedPair.Value,
                        external = true,
                    });
                }
                if (relatedSymbol is null || relatedNode is null) continue;
                FileLinePositionSpan span = relatedNode.GetLocation().GetLineSpan();
                string[]? calls = view == "callers" && relatedPair.Value == 1
                    ? await CallSitesAsync(relatedNode, seedSet, ct).ConfigureAwait(false) : null;
                mapped.Add(new
                {
                    handle = Handle(relatedId),
                    id = relatedId,
                    kind = relatedSymbol.Kind.ToString(),
                    name = relatedSymbol.ToDisplayString(),
                    file = Relative(span.Path),
                    line = span.StartLinePosition.Line + 1,
                    distance = relatedPair.Value,
                    calls,
                    endpoint = view == "callers" ? HttpEndpoint(relatedSymbol) : null,
                });
            }

            if (view == "callers" && HttpEndpoint(symbol) is { } ownEndpoint && node is not null)
            {
                mapped.Insert(0, new
                {
                    handle = Handle(id),
                    id,
                    kind = "Endpoint",
                    name = ownEndpoint,
                    file = Relative(node.GetLocation().GetLineSpan().Path),
                    line = node.GetLocation().GetLineSpan().StartLinePosition.Line + 1,
                    distance = 0,
                    calls = (string[]?)null,
                    endpoint = (string?)ownEndpoint,
                });
            }
            return ResultPage<object>.Create(mapped, offset, limit);
        }

        IEnumerable<ISymbol> related = view switch
        {
            "implementations" => await SymbolFinder.FindImplementationsAsync(symbol, CurrentSolution,
                cancellationToken: ct).ConfigureAwait(false),
            "hierarchy" when symbol is INamedTypeSymbol type =>
                (await SymbolFinder.FindDerivedClassesAsync(type, CurrentSolution, cancellationToken: ct).ConfigureAwait(false))
                .Cast<ISymbol>()
                .Concat(type.BaseType is null ? Array.Empty<ISymbol>() : new ISymbol[] { type.BaseType }),
            "related_tests" => await FindRelatedTestsAsync(symbol, ct).ConfigureAwait(false),
            _ => Array.Empty<ISymbol>(),
        };
        List<object> mappedRelated = related.Distinct(SymbolEqualityComparer.Default).Select(s =>
        {
            FileLinePositionSpan? location = s.Locations.FirstOrDefault(l => l.IsInSource)?.GetLineSpan();
            string? sid = s.GetDocumentationCommentId();
            return (object)new
            {
                handle = sid is null ? null : Handle(sid),
                id = sid,
                kind = s.Kind.ToString(),
                name = s.ToDisplayString(),
                file = location is null ? null : Relative(location.Value.Path),
                line = location is null ? (int?)null : location.Value.StartLinePosition.Line + 1,
            };
        }).ToList();
        return ResultPage<object>.Create(mappedRelated, offset, limit);
    }

    private async Task<IEnumerable<ISymbol>> FindRelatedTestsAsync(ISymbol symbol, CancellationToken ct)
    {
        IEnumerable<ReferencedSymbol> references = await SymbolFinder.FindReferencesAsync(symbol, CurrentSolution, ct)
            .ConfigureAwait(false);
        var result = new List<ISymbol>();
        foreach (ReferenceLocation location in references.SelectMany(r => r.Locations))
        {
            SyntaxNode? root = await location.Document.GetSyntaxRootAsync(ct).ConfigureAwait(false);
            SemanticModel? model = await location.Document.GetSemanticModelAsync(ct).ConfigureAwait(false);
            SyntaxNode? node = root?.FindNode(location.Location.SourceSpan);
            BaseMethodDeclarationSyntax? method = node?.AncestorsAndSelf().OfType<BaseMethodDeclarationSyntax>().FirstOrDefault();
            ISymbol? declared = method is null ? null : model?.GetDeclaredSymbol(method, ct);
            if (declared is IMethodSymbol candidate && IsTestSymbol(candidate)) result.Add(candidate);
        }
        return result.Distinct(SymbolEqualityComparer.Default);
    }

    private static bool IsTestSymbol(IMethodSymbol symbol) =>
        symbol.GetAttributes().Any(a => a.AttributeClass?.Name is "FactAttribute" or "TheoryAttribute" or
            "TestAttribute" or "TestCaseAttribute" or "TestMethodAttribute") ||
        symbol.ContainingType.Name.EndsWith("Tests", StringComparison.OrdinalIgnoreCase);

    internal static JsonElement? ArgumentObject(JsonElement? arguments) =>
        arguments is JsonElement value && value.ValueKind == JsonValueKind.Object ? value : null;
}
