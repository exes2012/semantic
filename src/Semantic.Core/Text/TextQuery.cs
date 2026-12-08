#pragma warning disable CA1502 // Argument parsing validates a compact filter object field by field.
namespace Semantic.Core.Text;

/// <summary>One line that matched a text or regex search.</summary>
/// <param name="File">Path of the file, relative to the searched root.</param>
/// <param name="Line">One-based line number.</param>
/// <param name="Text">Trimmed text of the line.</param>
/// <param name="Score">Ranking score: whole-word, non-test and hand-written hits come first.</param>
/// <param name="Before">Context lines before the hit.</param>
/// <param name="After">Context lines after the hit.</param>
public sealed record TextHit(string File, int Line, string Text, int Score, IReadOnlyList<string> Before, IReadOnlyList<string> After);

/// <summary>
/// A parsed text or regex search: filters, line matching, file enumeration and paging, shared by a single
/// workspace and the hub, which scans the whole container so TypeScript and HTML are searched too.
/// </summary>
public sealed class TextQuery
{
    private static readonly string[] _allowed = ["path", "project", "extensions", "wholeWord", "ignoreCase", "maxPerFile", "contextLines"];

    // Directory names never worth searching: build output, VCS data, overlays and installed packages.
    private static readonly HashSet<string> _excludedDirectories = new(StringComparer.OrdinalIgnoreCase)
    {
        "bin", "obj", ".git", ".worktrees", "node_modules", "dist", ".angular", ".vs", "coverage", ".nx",
    };

    private readonly string _query;
    private readonly Regex? _regex;
    private readonly Regex? _path;
    private readonly RegexOptions _regexOptions;

    /// <summary>File extensions a text search reads.</summary>
    public static IReadOnlySet<string> SearchableExtensions { get; } = new HashSet<string>(StringComparer.OrdinalIgnoreCase)
    {
        ".cs", ".csproj", ".props", ".targets", ".sln", ".xaml", ".axaml", ".json", ".xml",
        ".config", ".resx", ".md", ".yaml", ".yml", ".editorconfig", ".ps1", ".cmd", ".bat",
        ".ts", ".tsx", ".js", ".jsx", ".html", ".css", ".scss", ".sql", ".sh",
    };

    /// <summary>Largest file a text search reads.</summary>
    public const int MaxFileBytes = 2 * 1024 * 1024;

    private TextQuery(string query, Regex? regex, Regex? path, string? pathFilter, string? project, IReadOnlySet<string> extensions,
        bool grouped, bool wholeWord, bool ignoreCase, int maxPerFile, int contextLines)
    {
        _query = query;
        _regex = regex;
        _path = path;
        PathFilter = pathFilter;
        Project = project;
        Extensions = extensions;
        Grouped = grouped;
        WholeWord = wholeWord;
        IgnoreCase = ignoreCase;
        MaxPerFile = maxPerFile;
        ContextLines = contextLines;
        _regexOptions = ignoreCase ? RegexOptions.IgnoreCase | RegexOptions.CultureInvariant : RegexOptions.CultureInvariant;
    }

    /// <summary>The raw path filter, or <see langword="null"/>.</summary>
    public string? PathFilter { get; }

    /// <summary>Project name filter; only a compiler workspace can apply it.</summary>
    public string? Project { get; }

    /// <summary>Extensions to search (with a leading dot); empty means every searchable extension.</summary>
    public IReadOnlySet<string> Extensions { get; }

    /// <summary>Whether results are grouped by file (any explicit filter turns grouping on).</summary>
    public bool Grouped { get; }

    /// <summary>Whether a plain query must match a whole word.</summary>
    public bool WholeWord { get; }

    /// <summary>Whether matching ignores case (the default).</summary>
    public bool IgnoreCase { get; }

    /// <summary>Most hits kept per file.</summary>
    public int MaxPerFile { get; }

    /// <summary>C# files on disk that no project compiles (Compile Remove, outside every project). Haiku bench h6
    /// q1: a regex hit in an excluded fixture turned a correct semantic count of 78 into 79.</summary>
    public ISet<string> NotCompiled { get; } = new HashSet<string>(StringComparer.OrdinalIgnoreCase);

    /// <summary>Context lines around each hit.</summary>
    public int ContextLines { get; }

    /// <summary>Parses a search request.</summary>
    /// <param name="query">Literal text or a regular expression.</param>
    /// <param name="isRegex">Whether <paramref name="query"/> is a regular expression.</param>
    /// <param name="arguments">Optional filter object.</param>
    /// <param name="error">Why the request is invalid, or <see langword="null"/>.</param>
    /// <returns>The parsed query, or <see langword="null"/> when <paramref name="error"/> is set.</returns>
    public static TextQuery? Parse(string query, bool isRegex, JsonElement? arguments, out string? error)
    {
        error = null;
        JsonElement value = arguments ?? default;
        bool hasObject = value.ValueKind == JsonValueKind.Object;
        if (!hasObject && value.ValueKind is not (JsonValueKind.Undefined or JsonValueKind.Null))
        {
            error = "text search arguments must be an object.";
            return null;
        }
        if (hasObject && value.EnumerateObject().Select(item => item.Name)
                .FirstOrDefault(name => !_allowed.Contains(name, StringComparer.OrdinalIgnoreCase)) is string unknown)
        {
            error = $"Unknown text search filter '{unknown}'. Allowed: {string.Join(", ", _allowed)}.";
            return null;
        }
        bool ignoreCase = !hasObject || !value.TryGetProperty("ignoreCase", out JsonElement ignore) || ignore.ValueKind != JsonValueKind.False;
        int maxPerFile = hasObject && value.TryGetProperty("maxPerFile", out JsonElement max) && max.TryGetInt32(out int maxValue)
            ? Math.Clamp(maxValue, 1, 1000) : hasObject ? 5 : 1000;
        int context = hasObject && value.TryGetProperty("contextLines", out JsonElement contextValue) && contextValue.TryGetInt32(out int lines)
            ? Math.Clamp(lines, 0, 5) : 0;
        var extensions = hasObject && value.TryGetProperty("extensions", out JsonElement extensionValues) && extensionValues.ValueKind == JsonValueKind.Array
            ? extensionValues.EnumerateArray().Where(item => item.ValueKind == JsonValueKind.String)
                .Select(item => item.GetString()!.StartsWith('.') ? item.GetString()! : "." + item.GetString()!)
                .ToHashSet(StringComparer.OrdinalIgnoreCase)
            : new HashSet<string>(StringComparer.OrdinalIgnoreCase);
        string? path = StringValue(value, hasObject, "path");
        var options = ignoreCase ? RegexOptions.IgnoreCase | RegexOptions.CultureInvariant : RegexOptions.CultureInvariant;
        Regex? regex = null;
        if (isRegex)
        {
            try { regex = new Regex(query, options); }
            catch (ArgumentException ex)
            {
                error = $"Invalid search regex: {ex.Message}";
                return null;
            }
        }
        return new TextQuery(query, regex, path is null ? null : PathGlob(path), path, StringValue(value, hasObject, "project"),
            extensions, hasObject && value.EnumerateObject().Any(), hasObject && value.TryGetProperty("wholeWord", out JsonElement whole) && whole.ValueKind == JsonValueKind.True,
            ignoreCase, maxPerFile, context);
    }

    /// <summary>
    /// A path filter: a pattern without wildcards names a file or a directory (everything below it matches);
    /// <c>*</c> stays inside one segment, <c>**</c> spans segments, <c>?</c> is one character.
    /// </summary>
    /// <param name="pattern">Relative path or glob; either slash works.</param>
    /// <returns>An anchored, case-insensitive expression over forward-slash paths.</returns>
    public static Regex PathGlob(string pattern)
    {
        string normalized = pattern.Replace('\\', '/').Trim();
        while (normalized.StartsWith("./", StringComparison.Ordinal)) normalized = normalized[2..];
        normalized = normalized.TrimEnd('/');
        if (normalized.IndexOfAny(['*', '?']) < 0)
            return new Regex("^" + Regex.Escape(normalized) + "(?:/.*)?$", RegexOptions.IgnoreCase | RegexOptions.CultureInvariant);
        var builder = new System.Text.StringBuilder("^");
        for (int index = 0; index < normalized.Length; index++)
        {
            char character = normalized[index];
            if (character == '*' && index + 1 < normalized.Length && normalized[index + 1] == '*')
            {
                bool slash = index + 2 < normalized.Length && normalized[index + 2] == '/';
                builder.Append(slash ? "(?:.*/)?" : ".*");
                index += slash ? 2 : 1;
            }
            else if (character == '*') builder.Append("[^/]*");
            else if (character == '?') builder.Append("[^/]");
            else builder.Append(Regex.Escape(character.ToString()));
        }
        return new Regex(builder.Append('$').ToString(), RegexOptions.IgnoreCase | RegexOptions.CultureInvariant);
    }

    /// <summary>Whether a directory name is never searched (build output, packages, VCS data).</summary>
    /// <param name="name">Directory name, not a path.</param>
    /// <returns><see langword="true"/> for an excluded directory.</returns>
    public static bool IsExcludedDirectory(string name) => _excludedDirectories.Contains(name);

    /// <summary>Whether a relative or absolute path runs through an excluded directory.</summary>
    /// <param name="path">File path with either slash.</param>
    /// <returns><see langword="true"/> when one of its directories is excluded.</returns>
    public static bool IsExcludedPath(string path)
    {
        string[] segments = path.Replace('\\', '/').Split('/');
        return segments.Take(segments.Length - 1).Any(IsExcludedDirectory);
    }

    /// <summary>Whether the file's extension is searched by this query.</summary>
    /// <param name="path">File path.</param>
    /// <returns><see langword="true"/> when the file is read.</returns>
    public bool AcceptsExtension(string path)
    {
        string extension = Path.GetExtension(path);
        return Extensions.Count > 0 ? Extensions.Contains(extension) : SearchableExtensions.Contains(extension);
    }

    /// <summary>Whether any spelling of the file's path passes the path filter.</summary>
    /// <param name="paths">The same file relative to different roots (container, unit).</param>
    /// <returns><see langword="true"/> without a path filter or when one spelling matches.</returns>
    public bool AcceptsPath(params string?[] paths) =>
        _path is null || paths.Any(path => path is not null && _path.IsMatch(path.Replace('\\', '/')));

    /// <summary>Every searchable file under <paramref name="root"/>, pruning excluded directories without entering them.</summary>
    /// <param name="root">Directory to walk.</param>
    /// <returns>Absolute file paths.</returns>
    public IEnumerable<string> EnumerateFiles(string root)
    {
        var pending = new Stack<string>();
        pending.Push(root);
        while (pending.Count > 0)
        {
            string directory = pending.Pop();
            string[] files, children;
            try
            {
                files = Directory.GetFiles(directory);
                children = Directory.GetDirectories(directory);
            }
            catch (Exception ex) when (ex is IOException or UnauthorizedAccessException)
            {
                System.Diagnostics.Trace.TraceWarning($"Text search skipped '{directory}': {ex.Message}");
                continue;
            }
            foreach (string file in files.Where(AcceptsExtension)) yield return file;
            foreach (string child in children.Where(child => !IsExcludedDirectory(Path.GetFileName(child))).Reverse())
                pending.Push(child);
        }
    }

    /// <summary>Reads a file for searching; a file too large or unreadable is skipped with a trace warning.</summary>
    /// <param name="filePath">Absolute path.</param>
    /// <param name="ct">Cancellation token.</param>
    /// <returns>The text, or <see langword="null"/> when the file is skipped.</returns>
    public static async Task<string?> ReadAsync(string filePath, CancellationToken ct)
    {
        try
        {
            return new FileInfo(filePath).Length > MaxFileBytes ? null : await File.ReadAllTextAsync(filePath, ct);
        }
        catch (Exception ex) when (ex is IOException or UnauthorizedAccessException)
        {
            System.Diagnostics.Trace.TraceWarning($"Text search skipped '{filePath}': {ex.Message}");
            return null;
        }
    }

    /// <summary>Every hit of one file, best first; <see cref="Page"/> applies <see cref="MaxPerFile"/>.</summary>
    /// <param name="file">Path reported for the hits.</param>
    /// <param name="text">File contents.</param>
    /// <returns>Scored hits in descending score order.</returns>
    public IReadOnlyList<TextHit> Scan(string file, string text)
    {
        string[] lines = text.Replace("\r\n", "\n", StringComparison.Ordinal).Replace('\r', '\n').Split('\n');
        string normalized = file.Replace('\\', '/');
        bool test = normalized.Contains("/test", StringComparison.OrdinalIgnoreCase) || normalized.StartsWith("test", StringComparison.OrdinalIgnoreCase);
        bool generated = normalized.Contains("/obj/", StringComparison.OrdinalIgnoreCase) ||
            normalized.EndsWith(".g.cs", StringComparison.OrdinalIgnoreCase) || normalized.EndsWith(".designer.cs", StringComparison.OrdinalIgnoreCase);
        var hits = new List<TextHit>();
        for (int index = 0; index < lines.Length; index++)
        {
            if (!Matches(lines[index])) continue;
            int score = Score(lines[index]) + (test ? 0 : 20) - (generated ? 10 : 0);
            hits.Add(new TextHit(normalized, index + 1, lines[index].Trim(), score,
                ContextLines == 0 ? [] : lines[Math.Max(0, index - ContextLines)..index],
                ContextLines == 0 ? [] : lines[(index + 1)..Math.Min(lines.Length, index + ContextLines + 1)]));
        }
        return [.. hits.OrderByDescending(hit => hit.Score)];
    }

    /// <summary>Ranks hits and cuts one page, flat or grouped by file.</summary>
    /// <param name="hits">All collected hits.</param>
    /// <param name="offset">Items to skip.</param>
    /// <param name="limit">Page size.</param>
    /// <returns>The page.</returns>
    public ResultPage<object> Page(IEnumerable<TextHit> hits, int offset, int limit)
    {
        // The per-file cap trims what is shown, never what is counted: totalInFile is every hit.
        IGrouping<string, TextHit>[] files = [.. hits.GroupBy(hit => hit.File, StringComparer.OrdinalIgnoreCase)];
        TextHit[] ranked = files.SelectMany(file => file.OrderByDescending(hit => hit.Score).Take(MaxPerFile))
            .OrderByDescending(hit => hit.Score)
            .ThenBy(hit => hit.File, StringComparer.OrdinalIgnoreCase).ThenBy(hit => hit.Line).ToArray();
        var totals = files.ToDictionary(file => file.Key, file => file.Count(), StringComparer.OrdinalIgnoreCase);
        if (!Grouped)
            return ResultPage<object>.Create(ranked.Select(hit => NotCompiled.Contains(hit.File)
                ? (object)new
                {
                    file = hit.File,
                    notCompiled = true,
                    line = hit.Line,
                    text = Clip(hit.Text),
                    contextBefore = hit.Before,
                    contextAfter = hit.After,
                }
                : new
                {
                    file = hit.File,
                    line = hit.Line,
                    text = Clip(hit.Text),
                    contextBefore = hit.Before,
                    contextAfter = hit.After,
                }).ToArray(), offset, limit);
        return ResultPage<object>.Create(ranked.GroupBy(hit => hit.File, StringComparer.OrdinalIgnoreCase)
            .Select(group => FileGroup(group, totals[group.Key])).ToArray(), offset, limit);
    }

    private object FileGroup(IGrouping<string, TextHit> group, int total)
    {
        var hits = group.OrderBy(hit => hit.Line).Select(hit => new
        {
            line = hit.Line,
            text = Clip(hit.Text),
            contextBefore = hit.Before,
            contextAfter = hit.After,
        }).ToArray();
        return NotCompiled.Contains(group.Key)
            ? new { file = group.Key, notCompiled = true, totalInFile = total, hiddenInFile = total - hits.Length, hits }
            : new { file = group.Key, totalInFile = total, hiddenInFile = total - hits.Length, hits };
    }

    private bool Matches(string line)
    {
        if (_regex is not null) return _regex.IsMatch(line);
        if (!line.Contains(_query, IgnoreCase ? StringComparison.OrdinalIgnoreCase : StringComparison.Ordinal)) return false;
        return !WholeWord || Regex.IsMatch(line, $"(?<![\\p{{L}}\\p{{N}}_]){Regex.Escape(_query)}(?![\\p{{L}}\\p{{N}}_])", _regexOptions);
    }

    private int Score(string line)
    {
        int index = line.IndexOf(_query, IgnoreCase ? StringComparison.OrdinalIgnoreCase : StringComparison.Ordinal);
        if (index < 0) return 0;
        int end = index + _query.Length;
        bool wholeWord = (index == 0 || !char.IsLetterOrDigit(line[index - 1]) && line[index - 1] != '_') &&
            (end == line.Length || !char.IsLetterOrDigit(line[end]) && line[end] != '_');
        return wholeWord ? 30 : 10;
    }

    private static string? StringValue(JsonElement value, bool hasObject, string name) =>
        hasObject && value.TryGetProperty(name, out JsonElement item) && item.ValueKind == JsonValueKind.String ? item.GetString() : null;

    private static string Clip(string text) => text.Length <= 240 ? text : text[..240] + "…";
}
