namespace Semantic.Core;

public sealed partial class WorkspaceHost
{
    /// <summary>Creates a result page over an in-memory list.</summary>
    /// <typeparam name="T">Item type.</typeparam>
    /// <param name="all">All matching items.</param>
    /// <param name="offset">Zero-based start index.</param>
    /// <param name="limit">Maximum items in the page.</param>
    /// <returns>A page that reports its total and truncation state.</returns>
    public static ResultPage<T> CreatePageForTest<T>(IReadOnlyList<T> all, int offset, int limit) =>
        ResultPage<T>.Create(all, offset, limit);
}
