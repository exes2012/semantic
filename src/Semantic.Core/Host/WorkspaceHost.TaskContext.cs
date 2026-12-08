using Semantic.Core.Indexing;
using Semantic.Core.Operations;

namespace Semantic.Core;

public sealed partial class WorkspaceHost
{
    private const int ExactIdentifierScore = 100;
    private const int MemberOfIdentifierScore = 50;
    private const int PartialIdentifierScore = 30;
    private const int WordScore = 10;
    private const int SkeletonMaxChars = 4000;

    private static readonly HashSet<string> _taskStopWords = new(StringComparer.OrdinalIgnoreCase)
    {
        "about", "add", "adds", "after", "all", "also", "and", "any", "are", "before", "bug", "but", "can",
        "change", "changes", "check", "class", "code", "does", "doesn", "done", "each", "file", "files",
        "find", "fix", "fixes", "for", "from", "get", "has", "have", "how", "implement", "into", "its",
        "make", "method", "need", "needs", "new", "not", "now", "only", "refactor", "remove", "rename",
        "set", "should", "show", "some", "support", "than", "that", "the", "them", "then", "there", "this",
        "update", "use", "used", "uses", "using", "via", "want", "what", "when", "where", "which", "why",
        "will", "with", "work", "works", "would",
    };

    /// <summary>Terms of a task: code identifiers and the remaining content words (stemmed).</summary>
    /// <param name="Identifiers">Last segments of identifier-looking tokens.</param>
    /// <param name="Words">Lower-case content words without stop words.</param>
    public sealed record TaskTerms(IReadOnlyList<string> Identifiers, IReadOnlyList<string> Words);

    /// <summary>Splits a task into identifiers (inner upper-case letter, underscore or dot) and words.</summary>
    /// <param name="task">Free-text task.</param>
    public static TaskTerms ExtractTaskTerms(string task)
    {
        var identifiers = new List<string>();
        var words = new List<string>();
        foreach (string token in Regex.Matches(task, @"[\p{L}_][\p{L}\p{N}_.]*").Select(match => match.Value.Trim('.')))
        {
            if (token.Length < 3) continue;
            if (token.Skip(1).Any(char.IsUpper) || token.Contains('_') || token.Contains('.'))
            {
                identifiers.AddRange(token.Split('.', StringSplitOptions.RemoveEmptyEntries).Where(part => part.Length >= 3));
                continue;
            }
            if (token.Length >= 4 && !_taskStopWords.Contains(token)) words.Add(Stem(token.ToLowerInvariant()));
        }
        return new TaskTerms([.. identifiers.Distinct(StringComparer.OrdinalIgnoreCase)],
            [.. words.Distinct(StringComparer.Ordinal)]);
    }

    /// <summary>Scores one declared symbol against the task terms; 0 means unrelated.</summary>
    /// <param name="name">Symbol name.</param>
    /// <param name="containingTypeName">Name of the containing type, if any.</param>
    /// <param name="terms">Task terms.</param>
    public static int ScoreTaskSymbol(string name, string? containingTypeName, TaskTerms terms)
    {
        int score = 0;
        foreach (string identifier in terms.Identifiers)
        {
            if (string.Equals(name, identifier, StringComparison.OrdinalIgnoreCase)) score += ExactIdentifierScore;
            else if (string.Equals(containingTypeName, identifier, StringComparison.OrdinalIgnoreCase))
                score += MemberOfIdentifierScore;
            else if (name.Contains(identifier, StringComparison.OrdinalIgnoreCase)) score += PartialIdentifierScore;
        }
        foreach (string word in terms.Words)
            if (name.Contains(word, StringComparison.OrdinalIgnoreCase)) score += WordScore;
        return score;
    }

    private async Task<(List<(SymbolRecord Record, int Score)> Ranked, IndexSnapshot Snapshot)> RankTaskSymbolsAsync(
        TaskTerms terms, int take, CancellationToken ct)
    {
        IndexSnapshot snapshot = await GetIndexSnapshotAsync(ct).ConfigureAwait(false);
        List<(SymbolRecord Record, int Score)> ranked = snapshot.PrimaryByDocId.Values
            .Select(record => (Record: record, Score: ScoreTaskSymbol(record.Name,
                string.IsNullOrEmpty(record.ContainingTypeName) ? null : record.ContainingTypeName, terms)))
            .Where(item => item.Score > 0)
            .OrderByDescending(item => item.Score)
            .ThenBy(item => item.Record.Kind == nameof(SymbolKind.NamedType) ? 0 : 1)
            .ThenBy(item => item.Record.Name, StringComparer.Ordinal)
            .Take(take)
            .ToList();
        return (ranked, snapshot);
    }

    private async Task<object?> TaskSkeletonAsync(IEnumerable<(SymbolRecord Record, int Score)> ranked,
        CancellationToken ct)
    {
        SymbolRecord? topType = ranked
            .Where(candidate => candidate.Score >= ExactIdentifierScore && candidate.Record.Kind == nameof(SymbolKind.NamedType))
            .Select(candidate => candidate.Record)
            .FirstOrDefault();
        if (topType is null) return null;
        (ISymbol? symbol, _) = await ResolveAsync(topType.DocId, ct).ConfigureAwait(false);
        if (symbol is not INamedTypeSymbol type) return null;
        string skeleton = await SkeletonGenerator.GenerateTypeSkeletonAsync(type, SkeletonMaxChars, ct).ConfigureAwait(false);
        return string.IsNullOrEmpty(skeleton) ? null : new { type = type.ToDisplayString(), skeleton };
    }

    private static readonly string[] _stemSuffixes = ["ing", "es", "ed", "s"];

    private static string Stem(string word)
    {
        foreach (string suffix in _stemSuffixes)
        {
            if (word.Length - suffix.Length >= 3 && word.EndsWith(suffix, StringComparison.Ordinal))
                return word[..^suffix.Length];
        }
        return word;
    }
}
