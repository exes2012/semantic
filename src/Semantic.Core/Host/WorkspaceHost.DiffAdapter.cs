namespace Semantic.Core;

public sealed partial class WorkspaceHost
{
    private string[] BuildUnifiedDiff(IReadOnlyDictionary<string, string?> before,
        IReadOnlyDictionary<string, string> after, IReadOnlyList<string>? deletes = null, int maxLines = 240) =>
        Text.UnifiedDiff.Build(before, after, deletes, maxLines, Relative,
            (kind, content) => StoreArtifact(kind, content));

    /// <summary>Counts inserted and deleted lines between source texts.</summary>
    /// <param name="before">Original source.</param>
    /// <param name="after">Updated source.</param>
    public static int CountChangedLines(string before, string after) =>
        Text.UnifiedDiff.CountChangedLines(before, after);

    /// <summary>Builds the unified-diff body for a single before/after pair.</summary>
    /// <param name="before">Original source.</param>
    /// <param name="after">Updated source.</param>
    /// <returns>Unified diff lines, hunk headers included.</returns>
    public static string[] BuildDiffLines(string before, string after) =>
        Text.UnifiedDiff.BuildForTest(before, after);

    /// <summary>Builds a multi-file unified diff with an injected artifact store.</summary>
    /// <param name="before">Original contents by path.</param>
    /// <param name="after">Updated contents by path.</param>
    /// <param name="maxLines">Maximum diff lines before truncation.</param>
    /// <param name="store">Receives the full diff text and returns an artifact handle.</param>
    /// <returns>Unified diff lines.</returns>
    public static string[] BuildDiffForTest(IReadOnlyDictionary<string, string?> before,
        IReadOnlyDictionary<string, string> after, int maxLines, Func<string, string> store) =>
        Text.UnifiedDiff.Build(before, after, null, maxLines,
            path => Path.GetFileName(path), (_, content) => store(content));
}
