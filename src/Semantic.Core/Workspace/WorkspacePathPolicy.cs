namespace Semantic.Core.Workspace;

/// <summary>Origin of a source file for read/search/context projections (spec §3).</summary>
public enum CodeOrigin
{
    /// <summary>Hand-written source whose body may be returned to an agent.</summary>
    Source = 0,

    /// <summary>Tool-generated source that resolves in the compilation but is never returned
    /// as a body; projections collapse it to compact metadata.</summary>
    Generated = 1,
}

/// <summary>Single authority for canonical-path noise and generated-code classification (spec §3).
/// Discovery, the reload watcher, <c>api_map</c>, search and frontend indexing all consult it so
/// shadow worktrees and tool caches are invisible everywhere at once.</summary>
public static class WorkspacePathPolicy
{
    /// <summary>Header scan window for generated-code markers; headers are always at the top.</summary>
    private const int GeneratedHeaderScanLength = 4096;

    private const string MigrationsSegment = "Migrations";

    /// <summary>Hard-ignored path segments, matched case-insensitively at any depth (spec §3).
    /// Covers VCS directories, build outputs, caches, and agent/tool folders so discovery and the
    /// reload watcher share one authority.
    /// <para>Deliberate deviation from spec §3: a bare <c>build</c> segment is intentionally NOT
    /// listed. The calibration container keeps real MSBuild projects under <c>build/</c>
    /// (for example <c>build/Build.csproj</c> referenced by the root solution), so hiding that
    /// segment would drop legitimate C# units. Frontend output (<c>dist/build</c>) is filtered by
    /// <c>HubContext</c>'s TypeScript branch instead.</para></summary>
    private static readonly HashSet<string> _ignoredSegments = new(StringComparer.OrdinalIgnoreCase)
    {
        ".worktrees", ".semantic",
        "bin", "obj", "packages", "node_modules", "dist",
        ".angular", ".next", "coverage", "TestResults", "artifacts", ".artifacts",
        ".git", ".vs", ".idea", ".vscode", ".claude", ".gemini", ".superpowers",
        ".agents", ".serena",
        ".codex", ".qwen", ".augment", ".zencoder", ".zenflow",
        ".nuke", ".dev", ".qa", ".cache", ".state", ".tasks", ".wiki", ".ruff_cache",
    };

    /// <summary>Suffixes of generated file names, matched case-insensitively (spec §3).</summary>
    private static readonly string[] _generatedNameSuffixes =
        [".g.cs", ".g.i.cs", ".designer.cs", "modelsnapshot.cs"];

    /// <summary>True when a single path segment names a noise directory (case-insensitive,
    /// independently of <c>\</c> vs <c>/</c>).</summary>
    /// <param name="name">One path segment, for example a directory name.</param>
    public static bool IsIgnoredSegment(string name)
    {
        if (string.IsNullOrWhiteSpace(name)) return false;
        var trimmed = name.Trim().Trim(Path.DirectorySeparatorChar, Path.AltDirectorySeparatorChar);
        return trimmed.Length > 0 && _ignoredSegments.Contains(trimmed);
    }

    /// <summary>True when any segment of <paramref name="path"/> is hard-ignored, so the path
    /// lives inside a worktree tree, a tool cache, or a build-output folder.</summary>
    /// <param name="path">Absolute or relative path using either directory separator.</param>
    public static bool IsUnderIgnoredSegment(string path) => IsUnderIgnoredSegment(path, root: null);

    /// <summary>True when any segment of <paramref name="path"/> below <paramref name="root"/> (when supplied
    /// and an ancestor of <paramref name="path"/>) is hard-ignored. Evaluating relative to the solution or
    /// enclosing worktree root prevents a nested solution hosted inside <c>.worktrees/&lt;name&gt;/</c>
    /// from hiding its own source files or sibling projects.</summary>
    /// <param name="path">Absolute or relative path using either directory separator.</param>
    /// <param name="root">Optional workspace/solution root directory.</param>
    public static bool IsUnderIgnoredSegment(string path, string? root)
    {
        if (string.IsNullOrWhiteSpace(path)) return false;
        string toInspect = path;
        if (!string.IsNullOrWhiteSpace(root))
        {
            string anchorRoot = ResolveInspectionRoot(root);
            string anchorPrefix = anchorRoot + Path.DirectorySeparatorChar;
            string fullPath = Path.IsPathRooted(path)
                ? Path.GetFullPath(path)
                : Path.GetFullPath(Path.Combine(Path.GetFullPath(root), path));
            if (string.Equals(Path.TrimEndingDirectorySeparator(fullPath), anchorRoot, StringComparison.OrdinalIgnoreCase))
                return false;
            toInspect = fullPath.StartsWith(anchorPrefix, StringComparison.OrdinalIgnoreCase)
                ? fullPath[anchorPrefix.Length..]
                : fullPath;
        }

        foreach (var segment in SplitSegments(toInspect))
        {
            if (_ignoredSegments.Contains(segment)) return true;
        }

        return false;
    }

    private static string ResolveInspectionRoot(string root)
    {
        string fullRoot = Path.TrimEndingDirectorySeparator(Path.GetFullPath(root));
        string? cur = fullRoot;
        while (!string.IsNullOrEmpty(cur))
        {
            string? parent = Path.GetDirectoryName(cur);
            if (!string.IsNullOrEmpty(parent) &&
                string.Equals(Path.GetFileName(parent), ".worktrees", StringComparison.OrdinalIgnoreCase))
            {
                return Path.TrimEndingDirectorySeparator(cur);
            }
            if (string.Equals(parent, cur, StringComparison.OrdinalIgnoreCase)) break;
            cur = parent;
        }

        return fullRoot;
    }

    /// <summary>True when <paramref name="path"/> belongs to the canonical source tree, i.e. no
    /// hard-ignored segment appears anywhere in it. Callers keep their own file-kind filters.</summary>
    /// <param name="path">Absolute or relative path using either directory separator.</param>
    public static bool IsCanonicalSourcePath(string path) => IsCanonicalSourcePath(path, root: null);

    /// <summary>True when <paramref name="path"/> has no hard-ignored segment below <paramref name="root"/>.</summary>
    /// <param name="path">Absolute or relative path using either directory separator.</param>
    /// <param name="root">Optional workspace/solution root directory.</param>
    public static bool IsCanonicalSourcePath(string path, string? root) =>
        !string.IsNullOrWhiteSpace(path) && !IsUnderIgnoredSegment(path, root);

    /// <summary>Enumerates files with the requested extensions below <paramref name="root"/> while
    /// pruning hard-ignored directories BEFORE entering them. Filtering results alone still walks
    /// <c>.worktrees/**</c> (dozens of mirror checkouts) and <c>bin/obj/node_modules</c>, which is
    /// where multi-second scan latency comes from; pruning keeps the walk canonical and cheap.
    /// Unreadable folders are skipped and reported through <paramref name="warnings"/>.</summary>
    /// <param name="root">Directory to walk recursively.</param>
    /// <param name="extensions">File extensions such as <c>.cs</c> or <c>cs</c> (duplicates ignored).</param>
    /// <param name="warnings">Optional sink for unreadable-directory diagnostics.</param>
    public static IReadOnlyList<string> EnumerateSourceFiles(string root, IEnumerable<string> extensions,
        ICollection<string>? warnings = null)
    {
        var result = new List<string>();
        if (string.IsNullOrWhiteSpace(root) || !Directory.Exists(root)) return result;
        var normalizedExtensions = extensions
            .Where(extension => !string.IsNullOrWhiteSpace(extension))
            .Select(extension => extension.StartsWith('.') ? extension : "." + extension)
            .Distinct(StringComparer.OrdinalIgnoreCase)
            .ToArray();
        string fullRoot = Path.GetFullPath(root);
        var pending = new Stack<string>();
        pending.Push(fullRoot);
        while (pending.Count > 0)
        {
            var directory = pending.Pop();
            try
            {
                foreach (var file in Directory.EnumerateFiles(directory))
                {
                    if (!normalizedExtensions.Contains(Path.GetExtension(file))) continue;
                    if (IsUnderIgnoredSegment(file, fullRoot)) continue;
                    result.Add(file);
                }

                foreach (var child in Directory.EnumerateDirectories(directory))
                {
                    if (IsIgnoredSegment(Path.GetFileName(child))) continue;
                    if (new DirectoryInfo(child).Attributes.HasFlag(FileAttributes.ReparsePoint)) continue;
                    pending.Push(child);
                }
            }
            catch (Exception ex) when (ex is IOException or UnauthorizedAccessException)
            {
                warnings?.Add($"{directory}: {ex.GetType().Name}: {ex.Message}");
            }
        }

        return result;
    }

    /// <summary>Classifies a source file as hand-written or generated. Filename rules always apply;
    /// when <paramref name="content"/> is supplied its leading header is checked too, so
    /// <c>&lt;auto-generated&gt;</c> and <c>[GeneratedCode]</c> files owned by any tool are caught.</summary>
    /// <param name="path">File path (either directory separator).</param>
    /// <param name="content">Optional file text; null classifies by file name and folder only.</param>
    public static CodeOrigin ClassifyOrigin(string path, string? content = null)
    {
        if (string.IsNullOrWhiteSpace(path)) return CodeOrigin.Source;
        return HasGeneratedName(path) || IsUnderMigrationsFolder(path) || HasGeneratedHeader(content)
            ? CodeOrigin.Generated
            : CodeOrigin.Source;
    }

    private static bool HasGeneratedName(string path)
    {
        var fileName = Path.GetFileName(path);
        foreach (var suffix in _generatedNameSuffixes)
        {
            if (fileName.EndsWith(suffix, StringComparison.OrdinalIgnoreCase)) return true;
        }

        return false;
    }

    private static bool IsUnderMigrationsFolder(string path)
    {
        var directory = Path.GetDirectoryName(path);
        if (string.IsNullOrWhiteSpace(directory)) return false;
        foreach (var segment in SplitSegments(directory))
        {
            if (string.Equals(segment, MigrationsSegment, StringComparison.OrdinalIgnoreCase)) return true;
        }

        return false;
    }

    private static bool HasGeneratedHeader(string? content)
    {
        if (string.IsNullOrWhiteSpace(content)) return false;
        var header = content.Length > GeneratedHeaderScanLength
            ? content[..GeneratedHeaderScanLength]
            : content;
        return header.Contains("<auto-generated", StringComparison.OrdinalIgnoreCase)
            || header.Contains("[GeneratedCode", StringComparison.OrdinalIgnoreCase);
    }

    private static string[] SplitSegments(string path) =>
        path.Split([Path.DirectorySeparatorChar, Path.AltDirectorySeparatorChar],
            StringSplitOptions.RemoveEmptyEntries | StringSplitOptions.TrimEntries);
}
