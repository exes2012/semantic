namespace Semantic.Core.Indexing;

/// <summary>
/// Atomic disk persistence for per-document semantic index entries under
/// <c>%LOCALAPPDATA%\semantic\v2\cache\&lt;sln-hash16&gt;.idx.json</c>.
/// </summary>
internal static class DocumentIndexCache
{
    private const int CurrentSchemaVersion = 2;

    private static readonly JsonSerializerOptions _jsonOptions = new()
    {
        PropertyNamingPolicy = JsonNamingPolicy.CamelCase,
        PropertyNameCaseInsensitive = true,
    };

    private sealed record CachePayload(
        int SchemaVersion,
        string SolutionPath,
        string Configuration,
        DateTimeOffset SavedUtc,
        DocumentIndexEntry[] Documents);

    public readonly record struct CacheKey(string ProjectName, string RelativePath);

    private sealed class CacheKeyComparer : IEqualityComparer<CacheKey>
    {
        public static CacheKeyComparer Instance { get; } = new();

        public bool Equals(CacheKey x, CacheKey y) =>
            string.Equals(x.ProjectName, y.ProjectName, StringComparison.OrdinalIgnoreCase) &&
            string.Equals(x.RelativePath, y.RelativePath, StringComparison.OrdinalIgnoreCase);

        public int GetHashCode(CacheKey obj) =>
            HashCode.Combine(
                StringComparer.OrdinalIgnoreCase.GetHashCode(obj.ProjectName),
                StringComparer.OrdinalIgnoreCase.GetHashCode(obj.RelativePath));
    }

    public static string CacheDirectory
    {
        get
        {
            string? overrideDir = Environment.GetEnvironmentVariable("SEMANTIC_CACHE_DIR");
            if (!string.IsNullOrWhiteSpace(overrideDir)) return Path.GetFullPath(overrideDir);
            return Path.Combine(DaemonRegistry.V2RootDirectory, "cache");
        }
    }

    public static string CachePath(string solutionPath) =>
        Path.Combine(CacheDirectory, DaemonRegistry.HashSolution(solutionPath) + ".idx.json");

    public static Dictionary<CacheKey, DocumentIndexEntry>? TryLoad(string solutionPath, string configuration)
    {
        string path = CachePath(solutionPath);
        if (!File.Exists(path)) return null;

        try
        {
            using FileStream stream = new(path, FileMode.Open, FileAccess.Read, FileShare.ReadWrite);
            CachePayload? payload = JsonSerializer.Deserialize<CachePayload>(stream, _jsonOptions);
            if (payload is null || payload.SchemaVersion != CurrentSchemaVersion) return null;
            if (!string.Equals(payload.Configuration, configuration, StringComparison.OrdinalIgnoreCase)) return null;

            var map = new Dictionary<CacheKey, DocumentIndexEntry>(payload.Documents.Length, CacheKeyComparer.Instance);
            foreach (DocumentIndexEntry entry in payload.Documents)
            {
                if (string.IsNullOrWhiteSpace(entry.RelativePath) || string.IsNullOrWhiteSpace(entry.ContentHash))
                    continue;
                map[new CacheKey(entry.ProjectName, entry.RelativePath)] = entry;
            }
            return map;
        }
        catch (Exception ex) when (ex is IOException or UnauthorizedAccessException or JsonException)
        {
            Console.Error.WriteLine($"[index-cache] ignoring unreadable cache '{path}': {ex.Message}");
            return null;
        }
    }

    public static void SaveAtomic(string solutionPath, string configuration, IEnumerable<DocumentIndexEntry> entries)
    {
        string path = CachePath(solutionPath);
        string temp = $"{path}.{Environment.ProcessId}.{Guid.NewGuid():N}.tmp";
        try
        {
            Directory.CreateDirectory(Path.GetDirectoryName(path)!);
            CachePayload payload = BuildPayload(solutionPath, configuration, entries);
            WritePayloadFile(temp, payload);
            File.Move(temp, path, overwrite: true);
        }
        catch (Exception ex) when (ex is IOException or UnauthorizedAccessException)
        {
            Console.Error.WriteLine($"[index-cache] failed to save cache '{path}': {ex.Message}");
            TryDeleteTemp(temp);
        }
    }

    private static CachePayload BuildPayload(string solutionPath, string configuration, IEnumerable<DocumentIndexEntry> entries)
    {
        DocumentIndexEntry[] sorted = entries
            .OrderBy(e => e.ProjectName, StringComparer.OrdinalIgnoreCase)
            .ThenBy(e => e.RelativePath, StringComparer.OrdinalIgnoreCase)
            .ToArray();
        return new CachePayload(CurrentSchemaVersion, Path.GetFullPath(solutionPath), configuration, DateTimeOffset.UtcNow, sorted);
    }

    private static void WritePayloadFile(string filePath, CachePayload payload)
    {
        using FileStream stream = new(filePath, FileMode.Create, FileAccess.Write, FileShare.None);
        JsonSerializer.Serialize(stream, payload, _jsonOptions);
    }

    private static void TryDeleteTemp(string temp)
    {
        try
        {
            if (File.Exists(temp)) File.Delete(temp);
        }
        catch (Exception ex) when (ex is IOException or UnauthorizedAccessException)
        {
            Console.Error.WriteLine($"[index-cache] temp cleanup skipped for '{temp}': {ex.Message}");
        }
    }
}
