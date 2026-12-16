namespace Semantic.Core.Process;

internal static class DotnetTestSummary
{
    private const int MaxSummaryErrors = 3;
    private const int MaxErrorChars = 160;

    private static readonly Regex _msbuildCodeRegex = new(
        @"^(?<loc>.+?)\s*:\s*error\s+(?<code>[A-Za-z]+\d+)\s*:\s*(?<msg>.+?)(?:\s+\[[^\]]+\])?$",
        RegexOptions.Compiled | RegexOptions.CultureInvariant);

    private static readonly Regex _msbuildPlainRegex = new(
        @"^(?:(?<loc>.+?)\s*:\s*)?error\s*:\s*(?<msg>.+?)(?:\s+\[[^\]]+\])?$",
        RegexOptions.Compiled | RegexOptions.CultureInvariant);

    private static readonly Regex _lineSuffixRegex = new(
        @"^(?<path>.+?)\((?<line>\d+)(?:,\d+(?:,\d+,\d+)?)?\)$",
        RegexOptions.Compiled | RegexOptions.CultureInvariant);

    public static bool HasTestResults(string output)
    {
        if (string.IsNullOrWhiteSpace(output))
        {
            return false;
        }

        foreach (string raw in output.Split('\n'))
        {
            string line = raw.Trim();
            if (line.StartsWith("Passed!", StringComparison.OrdinalIgnoreCase) ||
                line.StartsWith("Failed!", StringComparison.OrdinalIgnoreCase) ||
                line.StartsWith("Skipped!", StringComparison.OrdinalIgnoreCase) ||
                line.StartsWith("Total tests:", StringComparison.OrdinalIgnoreCase) ||
                line.StartsWith("Test Run Successful.", StringComparison.OrdinalIgnoreCase) ||
                line.StartsWith("Test Run Failed.", StringComparison.OrdinalIgnoreCase) ||
                line.StartsWith("Test summary:", StringComparison.OrdinalIgnoreCase))
            {
                return true;
            }
        }

        return false;
    }

    public static IReadOnlyList<string> ExtractCompileErrors(string output, string? baseDirectory = null)
    {
        List<string> important = DotnetRunner.ExtractImportantLines(output);
        var errors = new List<string>();
        var seen = new HashSet<string>(StringComparer.Ordinal);

        foreach (string line in important)
        {
            if (!line.Contains(": error ", StringComparison.OrdinalIgnoreCase) &&
                !line.StartsWith("error ", StringComparison.OrdinalIgnoreCase))
            {
                continue;
            }

            string formatted = FormatErrorLine(line, baseDirectory);
            if (!string.IsNullOrWhiteSpace(formatted) && seen.Add(formatted))
            {
                errors.Add(formatted);
            }
        }

        return errors;
    }

    public static string FormatVerbSummary(string verb, string label, DotnetRunOutcome run, string? baseDirectory = null)
    {
        if (run.TimedOut)
        {
            return $"{label} TIMED OUT.";
        }

        if (string.Equals(verb, "test", StringComparison.OrdinalIgnoreCase) &&
            run.ExitCode != 0 &&
            !HasTestResults(run.Output))
        {
            IReadOnlyList<string> errors = ExtractCompileErrors(run.Output, baseDirectory);
            if (errors.Count > 0)
            {
                string preview = string.Join(" | ", errors.Take(MaxSummaryErrors));
                return $"COMPILE FAILED — 0 tests ran: {errors.Count} error(s); first: {preview}";
            }
        }

        return $"{label} exited with code {run.ExitCode}.";
    }

    private static string FormatErrorLine(string line, string? baseDirectory)
    {
        Match codeMatch = _msbuildCodeRegex.Match(line);
        if (codeMatch.Success)
        {
            string code = codeMatch.Groups["code"].Value.Trim();
            string loc = codeMatch.Groups["loc"].Value.Trim();
            string msg = codeMatch.Groups["msg"].Value.Trim();

            Match lineMatch = _lineSuffixRegex.Match(loc);
            if (lineMatch.Success)
            {
                string file = ShortenPath(lineMatch.Groups["path"].Value.Trim(), baseDirectory);
                string lineNum = lineMatch.Groups["line"].Value;
                return Clip($"{code} {file}({lineNum}): {msg}", MaxErrorChars);
            }

            string shortLoc = ShortenLocation(loc, baseDirectory);
            string combined = string.IsNullOrEmpty(shortLoc)
                ? $"{code}: {msg}"
                : $"{code} {shortLoc}: {msg}";
            return Clip(combined, MaxErrorChars);
        }

        Match plainMatch = _msbuildPlainRegex.Match(line);
        if (plainMatch.Success)
        {
            string loc = plainMatch.Groups["loc"].Value.Trim();
            string msg = plainMatch.Groups["msg"].Value.Trim();
            string combined = string.IsNullOrEmpty(loc)
                ? msg
                : $"{ShortenLocation(loc, baseDirectory)}: {msg}";
            return Clip(combined, MaxErrorChars);
        }

        return Clip(line, MaxErrorChars);
    }

    private static string ShortenLocation(string loc, string? baseDirectory)
    {
        if (loc.Equals("CSC", StringComparison.OrdinalIgnoreCase) ||
            loc.Equals("MSBUILD", StringComparison.OrdinalIgnoreCase))
        {
            return string.Empty;
        }

        return ShortenPath(loc, baseDirectory);
    }

    private static string ShortenPath(string rawPath, string? baseDirectory)
    {
        if (string.IsNullOrWhiteSpace(rawPath))
        {
            return rawPath;
        }

        if (!string.IsNullOrWhiteSpace(baseDirectory))
        {
            try
            {
                string fullBase = Path.GetFullPath(baseDirectory)
                    .TrimEnd(Path.DirectorySeparatorChar, Path.AltDirectorySeparatorChar);
                string fullPath = Path.GetFullPath(
                    Path.IsPathRooted(rawPath) ? rawPath : Path.Combine(fullBase, rawPath));
                if (fullPath.StartsWith(fullBase + Path.DirectorySeparatorChar, StringComparison.OrdinalIgnoreCase) ||
                    fullPath.StartsWith(fullBase + Path.AltDirectorySeparatorChar, StringComparison.OrdinalIgnoreCase))
                {
                    return fullPath[(fullBase.Length + 1)..].Replace('\\', '/');
                }
            }
            catch (Exception ex) when (ex is ArgumentException or NotSupportedException or PathTooLongException)
            {
                Console.Error.WriteLine($"[dotnet-summary] path normalization skipped for '{rawPath}': {ex.Message}");
            }
        }

        if (Path.IsPathRooted(rawPath))
        {
            string fileName = Path.GetFileName(rawPath);
            if (!string.IsNullOrEmpty(fileName))
            {
                return fileName;
            }
        }

        return rawPath.Replace('\\', '/');
    }

    private static string Clip(string text, int max) =>
        text.Length <= max ? text : text[..Math.Max(0, max - 3)] + "...";
}
