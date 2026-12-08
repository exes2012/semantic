using Semantic.Core.Workspace;

namespace Semantic.Core;

/// <summary>Policy for files observed by the workspace reload hook.</summary>
public static class WorkspaceFileFilter
{
    private static readonly HashSet<string> _reloadableExtensions = new(StringComparer.OrdinalIgnoreCase)
        { ".cs", ".csproj", ".props", ".targets", ".sln", ".slnx", ".editorconfig" };

    /// <summary>Returns whether a path is a supported, canonical workspace input. Shadow worktree
    /// trees (<c>.worktrees/**</c>), tool caches (<c>.semantic/**</c>), and transient loader solutions
    /// never trigger reloads.</summary>
    /// <param name="path">Candidate path.</param>
    public static bool ShouldObserve(string path) => ShouldObserve(path, solutionRoot: null);

    /// <summary>Returns whether <paramref name="path"/> is a supported, canonical workspace input
    /// evaluated relative to <paramref name="solutionRoot"/> so solutions hosted inside
    /// <c>.worktrees/&lt;name&gt;/</c> still observe their own source files.</summary>
    /// <param name="path">Candidate path.</param>
    /// <param name="solutionRoot">Optional solution root directory.</param>
    public static bool ShouldObserve(string path, string? solutionRoot) =>
        !string.IsNullOrWhiteSpace(path)
        && _reloadableExtensions.Contains(Path.GetExtension(path))
        && !SlnxSolutionLoader.IsTransientSolution(Path.GetFileName(path))
        && WorkspacePathPolicy.IsCanonicalSourcePath(path, solutionRoot);
}
