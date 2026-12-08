namespace Semantic.Core;

/// <summary>Discovers and selects solution configuration names.</summary>
public static class SolutionConfigurationDiscovery
{
    /// <summary>Parses configuration names from classic <c>.sln</c> or XML <c>.slnx</c> solution text.</summary>
    /// <param name="solutionText">Solution text.</param>
    public static IReadOnlyList<string> Parse(string solutionText)
    {
        if (string.IsNullOrWhiteSpace(solutionText))
            return Array.Empty<string>();

        if (solutionText.TrimStart().StartsWith('<'))
            return ParseSlnx(solutionText);

        return Regex.Matches(solutionText,
                @"(?m)^\s*([^=\r\n|]+)\|(?:Any CPU|x64|x86)\s*=")
            .Select(match => match.Groups[1].Value.Trim())
            .Where(value => value.Length > 0)
            .Distinct(StringComparer.OrdinalIgnoreCase)
            .Order(StringComparer.OrdinalIgnoreCase)
            .ToArray();
    }

    private static string[] ParseSlnx(string xmlText)
    {
        try
        {
            XDocument doc = XDocument.Parse(xmlText);
            return doc.Descendants()
                .Where(e => string.Equals(e.Name.LocalName, "BuildType", StringComparison.OrdinalIgnoreCase))
                .Select(e => e.Attribute("Name")?.Value?.Trim())
                .Where(name => !string.IsNullOrWhiteSpace(name))
                .Cast<string>()
                .Distinct(StringComparer.OrdinalIgnoreCase)
                .Order(StringComparer.OrdinalIgnoreCase)
                .ToArray();
        }
        catch (System.Xml.XmlException)
        {
            return Array.Empty<string>();
        }
    }

    /// <summary>Reads and parses configurations from a solution file.</summary>
    /// <param name="solutionPath">Solution path.</param>
    public static IReadOnlyList<string> Read(string solutionPath) => Parse(File.ReadAllText(solutionPath));

    /// <summary>Selects the newest Debug configuration, or the first available configuration.</summary>
    /// <param name="configurations">Available configurations.</param>
    public static string SelectDefault(IReadOnlyList<string> configurations)
    {
        string? debug = configurations.Where(value => value.StartsWith("Debug", StringComparison.OrdinalIgnoreCase))
            .OrderByDescending(ConfigurationVersion)
            .ThenByDescending(value => value, StringComparer.OrdinalIgnoreCase)
            .FirstOrDefault();
        return debug ?? (configurations.Count > 0 ? configurations[0] : "Debug");
    }

    /// <summary>Selects the newest Debug configuration using last-used timestamps as a tie-breaker.</summary>
    /// <param name="configurations">Available configurations.</param>
    /// <param name="lastUsed">Timestamp provider.</param>
    public static string SelectDefault(IReadOnlyList<string> configurations, Func<string, DateTime> lastUsed)
    {
        string[] debug = configurations.Where(value => value.StartsWith("Debug", StringComparison.OrdinalIgnoreCase)).ToArray();
        if (debug.Length == 0) return configurations.Count > 0 ? configurations[0] : "Debug";
        int highestVersion = debug.Max(ConfigurationVersion);
        IEnumerable<string> candidates = highestVersion > 0
            ? debug.Where(value => ConfigurationVersion(value) == highestVersion)
            : debug;
        return candidates.OrderByDescending(lastUsed)
            .ThenByDescending(value => value, StringComparer.OrdinalIgnoreCase)
            .First();
    }

    private static int ConfigurationVersion(string configuration)
    {
        Match match = Regex.Match(configuration, @"(?:20)?(\d{2})\s*$");
        return match.Success && int.TryParse(match.Groups[1].Value, out int value) ? value : 0;
    }
}
