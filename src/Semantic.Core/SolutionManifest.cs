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

    /// <summary>Loads the optional manifest adjacent to a solution.</summary>
    /// <param name="solutionPath">Solution path.</param>
    public static SolutionManifest Load(string solutionPath)
    {
        string path = System.IO.Path.Combine(System.IO.Path.GetDirectoryName(solutionPath)!, ".semantic.json");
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
}
