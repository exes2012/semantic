namespace Semantic.Core.Workspace;

/// <summary>
/// Translates a classic .sln solution configuration into the project configuration it selects.
/// </summary>
/// <remarks>
/// A solution may map <c>Debug.R27</c> to the project configuration <c>Debug R27</c>. <c>dotnet build</c>
/// and <c>dotnet restore</c> of the .sln apply that mapping, but MSBuildWorkspace passes the global
/// <c>Configuration</c> property to every project unchanged. With an <c>obj/$(Configuration)/</c> layout the
/// workspace then looks for restore output nobody produced, and every package type becomes an error type.
/// </remarks>
public static partial class SolutionConfigurationMap
{
    [GeneratedRegex(@"^\s*\{[^}]+\}\.(?<solution>.+?)\|[^|=]+?\.ActiveCfg\s*=\s*(?<project>[^|]+)\|",
        RegexOptions.CultureInvariant)]
    private static partial Regex ActiveConfigurationLine();

    /// <summary>The project configuration the solution selects for <paramref name="solutionConfiguration"/>.</summary>
    /// <param name="solutionText">Text of a classic .sln file.</param>
    /// <param name="solutionConfiguration">Solution configuration name, e.g. <c>Debug.R27</c>.</param>
    /// <returns>The project configuration most projects map to, or <see langword="null"/> when the solution
    /// does not map the configuration or no single configuration is the most common (one global property
    /// cannot express a per-project mapping, so the majority wins: tooling projects mapped to plain
    /// <c>Debug</c> must not pull the product projects off their restore output).</returns>
    public static string? ProjectConfiguration(string solutionText, string solutionConfiguration)
    {
        var counts = new Dictionary<string, int>(StringComparer.Ordinal);
        foreach (string line in solutionText.Split('\n'))
        {
            Match match = ActiveConfigurationLine().Match(line);
            if (!match.Success || !string.Equals(match.Groups["solution"].Value, solutionConfiguration, StringComparison.OrdinalIgnoreCase))
                continue;
            string project = match.Groups["project"].Value.Trim();
            counts[project] = counts.GetValueOrDefault(project) + 1;
        }
        KeyValuePair<string, int>[] ranked = counts.OrderByDescending(pair => pair.Value).ToArray();
        return ranked.Length > 0 && (ranked.Length == 1 || ranked[0].Value > ranked[1].Value) ? ranked[0].Key : null;
    }
}
