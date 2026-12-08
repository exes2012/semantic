namespace Semantic.Core;

/// <summary>
/// Per-solution v2 daemon registry under <c>%LOCALAPPDATA%\semantic\v2\daemons\&lt;hash16&gt;.json</c>.
/// Coordinates Named Pipe discovery between the Rust Hub and running C# Roslyn daemons without HTTP.
/// </summary>
public static class DaemonRegistry
{
    private static readonly JsonSerializerOptions _jsonOptions = new()
    {
        PropertyNamingPolicy = JsonNamingPolicy.CamelCase,
        PropertyNameCaseInsensitive = true,
        WriteIndented = true,
    };

    /// <summary>Gets the directory where per-solution daemon registration files are stored.</summary>
    public static string RegistryDirectory =>
        Path.Combine(V2RootDirectory, "daemons");

    internal static string V2RootDirectory
    {
        get
        {
            string? overrideDir = Environment.GetEnvironmentVariable("SEMANTIC_V2_HOME");
            if (!string.IsNullOrWhiteSpace(overrideDir)) return Path.GetFullPath(overrideDir);
            return Path.Combine(
                Environment.GetFolderPath(Environment.SpecialFolder.LocalApplicationData),
                "semantic", "v2");
        }
    }

    /// <summary>Computes the canonical 16-hex-char SHA-256 solution key.</summary>
    /// <param name="slnPath">Solution path.</param>
    public static string HashSolution(string slnPath)
    {
        string norm = Path.GetFullPath(slnPath).Replace('/', '\\').ToLowerInvariant();
        byte[] bytes = SHA256.HashData(Encoding.UTF8.GetBytes(norm));
        return Convert.ToHexString(bytes).ToLowerInvariant()[..16];
    }

    /// <summary>Computes the Windows Named Pipe name for a solution.</summary>
    /// <param name="slnPath">Solution path.</param>
    public static string PipeName(string slnPath) => $"semantic-v2-{HashSolution(slnPath)}";

    /// <summary>Computes the per-solution registry JSON file path.</summary>
    /// <param name="slnPath">Solution path.</param>
    public static string EntryPath(string slnPath) =>
        Path.Combine(RegistryDirectory, HashSolution(slnPath) + ".json");

    /// <summary>Registered v2 daemon metadata.</summary>
    /// <param name="Pid">Daemon process identifier.</param>
    /// <param name="PipeName">Windows Named Pipe name.</param>
    /// <param name="SolutionPath">Canonical solution path.</param>
    /// <param name="Configuration">Active MSBuild configuration.</param>
    /// <param name="BuildId">Daemon assembly content fingerprint.</param>
    /// <param name="StartedUtc">ISO-8601 UTC start timestamp.</param>
    public sealed record Entry(
        int Pid,
        string PipeName,
        string SolutionPath,
        string Configuration,
        string BuildId,
        string StartedUtc);

    /// <summary>Computes the build fingerprint for an assembly.</summary>
    /// <param name="assemblyPath">Assembly path.</param>
    public static string ComputeBuildId(string assemblyPath)
    {
        using FileStream stream = File.OpenRead(assemblyPath);
        return Convert.ToHexString(SHA256.HashData(stream)).ToLowerInvariant()[..16];
    }

    /// <summary>Atomically registers a live daemon endpoint for a solution.</summary>
    /// <param name="slnPath">Solution path.</param>
    /// <param name="configuration">Active configuration.</param>
    /// <param name="pipeName">Named pipe name.</param>
    /// <param name="buildId">Daemon build identifier.</param>
    public static void Register(string slnPath, string configuration, string pipeName, string buildId)
    {
        Directory.CreateDirectory(RegistryDirectory);
        var entry = new Entry(
            Environment.ProcessId,
            pipeName,
            Path.GetFullPath(slnPath),
            configuration,
            buildId,
            DateTimeOffset.UtcNow.ToString("O"));

        string target = EntryPath(slnPath);
        string temp = $"{target}.{Environment.ProcessId}.{Guid.NewGuid():N}.tmp";
        File.WriteAllText(temp, JsonSerializer.Serialize(entry, _jsonOptions));
        File.Move(temp, target, overwrite: true);
    }

    /// <summary>Removes the daemon registration file for a solution (if owned by this process or forced).</summary>
    /// <param name="slnPath">Solution path.</param>
    /// <param name="onlyIfCurrentProcess">When true, deletes only if the entry PID matches the current process.</param>
    public static void Unregister(string slnPath, bool onlyIfCurrentProcess = true)
    {
        string target = EntryPath(slnPath);
        if (!File.Exists(target)) return;
        try
        {
            if (onlyIfCurrentProcess)
            {
                Entry? existing = Lookup(slnPath);
                if (existing is not null && existing.Pid != Environment.ProcessId) return;
            }
            File.Delete(target);
        }
        catch (Exception ex) when (ex is IOException or UnauthorizedAccessException)
        {
            Console.Error.WriteLine($"[registry] unregister failed for '{target}': {ex.Message}");
        }
    }

    /// <summary>Looks up the registered daemon entry for a solution.</summary>
    /// <param name="slnPath">Solution path.</param>
    public static Entry? Lookup(string slnPath)
    {
        string path = EntryPath(slnPath);
        if (!File.Exists(path)) return null;
        try
        {
            return JsonSerializer.Deserialize<Entry>(File.ReadAllText(path), _jsonOptions);
        }
        catch (Exception ex) when (ex is JsonException or IOException or UnauthorizedAccessException)
        {
            Console.Error.WriteLine($"[registry] unreadable entry '{path}': {ex.Message}");
            return null;
        }
    }
}
