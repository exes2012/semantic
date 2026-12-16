namespace Semantic.Core;

/// <summary>Optional per-solution configuration loaded from adjacent <c>.semantic.json</c>.</summary>
/// <param name="DocRoots">Optional documentation roots included in task context.</param>
/// <param name="Configurations">Optional explicit configuration list.</param>
/// <param name="Configuration">Optional default MSBuild configuration.</param>
public sealed record SolutionManifest(
    IReadOnlyList<string>? DocRoots = null,
    IReadOnlyList<string>? Configurations = null,
    string? Configuration = null)
{
    private static readonly JsonSerializerOptions _jsonOptions = new() { PropertyNameCaseInsensitive = true };

    /// <summary>Gets the path of the loaded manifest.</summary>
    public string Path { get; init; } = "";

    /// <summary>Loads the optional manifest adjacent to a solution, falling back to the main repository
    /// worktree root when the solution lives inside an untracked git worktree.</summary>
    /// <param name="solutionPath">Solution path.</param>
    public static SolutionManifest Load(string solutionPath)
    {
        string solutionDir = System.IO.Path.GetDirectoryName(solutionPath)!;
        string path = ResolveOverridePath(solutionDir);
        if (!File.Exists(path)) return new SolutionManifest { Path = path };
        try
        {
            SolutionManifest? value = JsonSerializer.Deserialize<SolutionManifest>(File.ReadAllText(path), _jsonOptions);
            return (value ?? new SolutionManifest()) with { Path = path };
        }
        catch (JsonException ex)
        {
            throw new InvalidDataException($"Invalid MCP manifest '{path}': {ex.Message}");
        }
    }

    internal static string ResolveOverridePath(string solutionDirectory)
    {
        string direct = System.IO.Path.Combine(solutionDirectory, ".semantic.json");
        if (File.Exists(direct)) return direct;
        return FindWorktreeCommonOverridePath(solutionDirectory) ?? direct;
    }

    private static string? FindWorktreeCommonOverridePath(string solutionDirectory)
    {
        string? cur = System.IO.Path.GetFullPath(solutionDirectory);
        for (int depth = 0; depth < 12 && !string.IsNullOrEmpty(cur); depth++)
        {
            string gitFile = System.IO.Path.Combine(cur, ".git");
            if (File.Exists(gitFile))
            {
                if (TryResolveCommonRootFromGitFile(cur, gitFile) is { } commonRoot &&
                    !string.Equals(commonRoot, cur, StringComparison.OrdinalIgnoreCase))
                {
                    string rel = System.IO.Path.GetRelativePath(cur, solutionDirectory);
                    string mapped = rel == "."
                        ? System.IO.Path.Combine(commonRoot, ".semantic.json")
                        : System.IO.Path.Combine(commonRoot, rel, ".semantic.json");
                    if (File.Exists(mapped)) return mapped;
                    string rootManifest = System.IO.Path.Combine(commonRoot, ".semantic.json");
                    if (File.Exists(rootManifest)) return rootManifest;
                }
                return null;
            }
            if (Directory.Exists(gitFile)) return null;
            string? parent = System.IO.Path.GetDirectoryName(cur);
            if (string.Equals(parent, cur, StringComparison.OrdinalIgnoreCase)) break;
            cur = parent;
        }
        return null;
    }

    private static string? TryResolveCommonRootFromGitFile(string worktreeRoot, string gitFile)
    {
        try
        {
            foreach (string line in File.ReadLines(gitFile))
            {
                string trimmed = line.Trim();
                if (!trimmed.StartsWith("gitdir:", StringComparison.OrdinalIgnoreCase)) continue;
                string raw = trimmed["gitdir:".Length..].Trim();
                if (raw.Length == 0) return null;
                string absGitDir = System.IO.Path.IsPathRooted(raw)
                    ? System.IO.Path.GetFullPath(raw)
                    : System.IO.Path.GetFullPath(System.IO.Path.Combine(worktreeRoot, raw));
                string? worktreesDir = System.IO.Path.GetDirectoryName(System.IO.Path.TrimEndingDirectorySeparator(absGitDir));
                if (worktreesDir is null ||
                    !string.Equals(System.IO.Path.GetFileName(worktreesDir), "worktrees", StringComparison.OrdinalIgnoreCase))
                {
                    return null;
                }
                string? dotGitDir = System.IO.Path.GetDirectoryName(worktreesDir);
                if (dotGitDir is null ||
                    !string.Equals(System.IO.Path.GetFileName(dotGitDir), ".git", StringComparison.OrdinalIgnoreCase))
                {
                    return null;
                }
                return System.IO.Path.GetDirectoryName(dotGitDir);
            }
        }
        catch (Exception ex) when (ex is IOException or UnauthorizedAccessException or ArgumentException)
        {
            Console.Error.WriteLine($"[manifest] skipped unreadable git file '{gitFile}': {ex.Message}");
        }
        return null;
    }
}
