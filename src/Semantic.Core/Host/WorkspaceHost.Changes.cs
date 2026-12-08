namespace Semantic.Core;

public sealed partial class WorkspaceHost
{
    private const int _epochHistoryCapacity = 10;
    private readonly object _epochHistoryGate = new();
    private readonly Queue<EpochChange> _epochHistory = new();

    private sealed record ChangedSymbol(string Handle, string File, string Kind, string Change);
    private sealed record EpochChange(long Epoch, IReadOnlyList<string> AddedFiles,
        IReadOnlyList<string> RemovedFiles, IReadOnlyList<string> ChangedFiles,
        IReadOnlyList<ChangedSymbol> Symbols);

    private void SeedEpochHistory()
    {
        string[] files = CurrentSolution.Projects.SelectMany(project => project.Documents)
            .Select(document => document.FilePath)
            .Where(path => path is not null)
            .Select(path => Relative(path!))
            .Distinct(StringComparer.OrdinalIgnoreCase)
            .Order(StringComparer.OrdinalIgnoreCase)
            .ToArray();
        lock (_epochHistoryGate)
            _epochHistory.Enqueue(new EpochChange(SolutionEpoch, Array.Empty<string>(), Array.Empty<string>(),
                files, Array.Empty<ChangedSymbol>()));
    }

    /// <summary>
    /// Drops per-epoch resolve/diagnostics entries stamped with a superseded epoch so old Compilations are
    /// never rooted. Crucially, this NEVER wipes <see cref="_indexStore"/> — single-file edits update only
    /// their own per-document flat index entry.
    /// </summary>
    private void PruneEpochCaches(long epoch)
    {
        PruneStale(_resolveCache, entry => entry.Epoch, epoch);
        PruneStale(_diagnosticsCache, entry => entry.Epoch, epoch);
    }

    private static void PruneStale<TValue>(ConcurrentDictionary<string, TValue> cache,
        Func<TValue, long> epochOf, long epoch)
    {
        foreach (KeyValuePair<string, TValue> entry in cache)
        {
            if (epochOf(entry.Value) != epoch) cache.TryRemove(entry);
        }
    }

    /// <summary>Records one solution mutation outside <c>_solutionGate</c>.</summary>
    private void RecordEpochChange(long epoch, IEnumerable<string> files, IEnumerable<ChangedSymbol>? symbols = null,
        IEnumerable<string>? addedFiles = null, IEnumerable<string>? removedFiles = null)
    {
        string[] changedFiles = files.Where(path => !string.IsNullOrWhiteSpace(path))
            .Select(Relative)
            .Distinct(StringComparer.OrdinalIgnoreCase)
            .Order(StringComparer.OrdinalIgnoreCase)
            .ToArray();
        string[] added = NormalizePaths(addedFiles ?? Array.Empty<string>());
        string[] removed = NormalizePaths(removedFiles ?? Array.Empty<string>());
        ChangedSymbol[] changedSymbols = (symbols ?? Array.Empty<ChangedSymbol>())
            .DistinctBy(symbol => (symbol.Handle, symbol.File, symbol.Change))
            .OrderBy(symbol => symbol.File, StringComparer.OrdinalIgnoreCase)
            .ThenBy(symbol => symbol.Handle, StringComparer.Ordinal)
            .ToArray();
        lock (_epochHistoryGate)
        {
            _epochHistory.Enqueue(new EpochChange(epoch, added, removed, changedFiles, changedSymbols));
            while (_epochHistory.Count > _epochHistoryCapacity)
                _epochHistory.Dequeue();
        }
    }

    private object ChangesSince(long? since)
    {
        long current = SolutionEpoch;
        EpochChange[] history;
        lock (_epochHistoryGate) history = _epochHistory.ToArray();
        long oldest = history.Length == 0 ? current : history[0].Epoch;
        if (since is null)
            return new { status = "ok", epoch = current, oldestEpoch = oldest };
        if (since < 0 || since > current)
            return new { status = "error", epoch = current, since, reason = "since must be within the known epoch range." };
        if (since < oldest - 1)
            return new
            {
                status = "too-old",
                epoch = current,
                since,
                oldestEpoch = oldest,
                reason = $"Epoch history retains only the last {_epochHistoryCapacity} changes.",
            };

        EpochChange[] changes = history.Where(change => change.Epoch > since).ToArray();
        string[] addedFiles = changes.SelectMany(change => change.AddedFiles)
            .Distinct(StringComparer.OrdinalIgnoreCase).Order(StringComparer.OrdinalIgnoreCase).ToArray();
        string[] removedFiles = changes.SelectMany(change => change.RemovedFiles)
            .Distinct(StringComparer.OrdinalIgnoreCase).Order(StringComparer.OrdinalIgnoreCase).ToArray();
        string[] files = changes.SelectMany(change => change.ChangedFiles)
            .Distinct(StringComparer.OrdinalIgnoreCase).Order(StringComparer.OrdinalIgnoreCase).ToArray();
        ChangedSymbol[] symbols = changes.SelectMany(change => change.Symbols)
            .DistinctBy(symbol => (symbol.Handle, symbol.File, symbol.Change))
            .OrderBy(symbol => symbol.File, StringComparer.OrdinalIgnoreCase)
            .ThenBy(symbol => symbol.Handle, StringComparer.Ordinal)
            .ToArray();
        return new
        {
            status = "ok",
            epoch = current,
            since,
            oldestEpoch = oldest,
            changes = changes.Select(change => new
            {
                epoch = change.Epoch,
                addedFiles = change.AddedFiles,
                removedFiles = change.RemovedFiles,
                changedFiles = change.ChangedFiles,
                changedSymbols = change.Symbols.Select(symbol => new
                {
                    handle = symbol.Handle,
                    file = symbol.File,
                    kind = symbol.Kind,
                    change = symbol.Change,
                }),
            }),
            addedFiles,
            removedFiles,
            files,
            symbols = symbols.Select(symbol => new
            {
                handle = symbol.Handle,
                file = symbol.File,
                kind = symbol.Kind,
                change = symbol.Change,
            }),
            changedFiles = files,
            changedSymbols = symbols.Select(symbol => new
            {
                handle = symbol.Handle,
                file = symbol.File,
                kind = symbol.Kind,
                change = symbol.Change,
            }),
        };
    }

    private string[] NormalizePaths(IEnumerable<string> paths) => paths
        .Where(path => !string.IsNullOrWhiteSpace(path))
        .Select(Relative)
        .Distinct(StringComparer.OrdinalIgnoreCase)
        .Order(StringComparer.OrdinalIgnoreCase)
        .ToArray();

    private sealed record SyntaxDeclSnapshot(string Kind, string Version);

    /// <summary>
    /// Syntax-only declaration diff executed outside <c>_solutionGate</c> (P3).
    /// Zero semantic model or compilation is touched.
    /// </summary>
    private List<ChangedSymbol> ChangedSymbolsSyntaxOnly(string? beforeText, string? afterText, string filePath)
    {
        Dictionary<string, SyntaxDeclSnapshot> oldDecls = ParseSyntaxDeclarations(beforeText);
        Dictionary<string, SyntaxDeclSnapshot> newDecls = ParseSyntaxDeclarations(afterText);
        string rel = Relative(filePath);
        var result = new List<ChangedSymbol>();

        foreach (string key in oldDecls.Keys.Union(newDecls.Keys, StringComparer.Ordinal))
        {
            bool hadOld = oldDecls.TryGetValue(key, out SyntaxDeclSnapshot? oldValue);
            bool hasNew = newDecls.TryGetValue(key, out SyntaxDeclSnapshot? newValue);
            string change;
            SyntaxDeclSnapshot value;
            if (!hadOld) { change = "added"; value = newValue!; }
            else if (!hasNew) { change = "removed"; value = oldValue!; }
            else if (oldValue!.Version != newValue!.Version) { change = "modified"; value = newValue; }
            else continue;
            result.Add(new ChangedSymbol("sym:" + ShortHash(key), rel, value.Kind, change));
        }

        if (result.Any(symbol => symbol.Change == "modified" && symbol.Kind != "NamedType"))
            result.RemoveAll(symbol => symbol.Change == "modified" && symbol.Kind == "NamedType");
        return result;
    }

    private static Dictionary<string, SyntaxDeclSnapshot> ParseSyntaxDeclarations(string? source)
    {
        var map = new Dictionary<string, SyntaxDeclSnapshot>(StringComparer.Ordinal);
        if (string.IsNullOrEmpty(source)) return map;

        SyntaxNode root = CSharpSyntaxTree.ParseText(source).GetRoot();
        foreach (SyntaxNode node in root.DescendantNodes())
        {
            if (!IsDeclaration(node)) continue;
            (string? key, string kind) = DescribeSyntaxDeclaration(node);
            if (key is not null)
                map[key] = new SyntaxDeclSnapshot(kind, MemberVersion(node));
        }
        return map;
    }

    private static (string? Key, string Kind) DescribeSyntaxDeclaration(SyntaxNode node)
    {
        string prefix = SyntaxContainerPrefix(node);
        return node switch
        {
            BaseTypeDeclarationSyntax type => ($"T:{prefix}{type.Identifier.ValueText}", "NamedType"),
            DelegateDeclarationSyntax del => ($"T:{prefix}{del.Identifier.ValueText}", "NamedType"),
            MethodDeclarationSyntax method => ($"M:{prefix}{method.Identifier.ValueText}({method.ParameterList.Parameters.Count})", "Method"),
            ConstructorDeclarationSyntax ctor => ($"M:{prefix}.ctor({ctor.ParameterList.Parameters.Count})", "Method"),
            PropertyDeclarationSyntax prop => ($"P:{prefix}{prop.Identifier.ValueText}", "Property"),
            EventDeclarationSyntax evt => ($"E:{prefix}{evt.Identifier.ValueText}", "Event"),
            IndexerDeclarationSyntax idx => ($"P:{prefix}Item({idx.ParameterList.Parameters.Count})", "Property"),
            VariableDeclaratorSyntax field when field.Parent?.Parent is BaseFieldDeclarationSyntax
                => ($"F:{prefix}{field.Identifier.ValueText}", "Field"),
            _ => (null, ""),
        };
    }

    private static string SyntaxContainerPrefix(SyntaxNode node)
    {
        var parts = new Stack<string>();
        for (SyntaxNode? parent = node.Parent; parent is not null; parent = parent.Parent)
        {
            if (parent is BaseTypeDeclarationSyntax type) parts.Push(type.Identifier.ValueText);
            else if (parent is BaseNamespaceDeclarationSyntax ns) parts.Push(ns.Name.ToString());
        }
        return parts.Count == 0 ? "" : string.Join('.', parts) + ".";
    }
}
