namespace Semantic.Core;

/// <summary>
/// Cold-start coordination marker under <c>%LOCALAPPDATA%\semantic\v2\loading\&lt;hash16&gt;.json</c>.
/// Written while MSBuild is opening a solution and cleared once the Named Pipe server is listening.
/// </summary>
public static class DaemonStartup
{
    private static readonly JsonSerializerOptions _jsonOptions = new()
    {
        PropertyNamingPolicy = JsonNamingPolicy.CamelCase,
        PropertyNameCaseInsensitive = true,
        WriteIndented = true,
    };

    private sealed record LoadingMarker(int Pid, string SolutionPath, string StartedUtc);

    /// <summary>Gets the directory storing v2 daemon loading lock markers.</summary>
    public static string LoadingDir =>
        Path.Combine(DaemonRegistry.V2RootDirectory, "loading");

    /// <summary>How long a caller waits for a daemon to become warm; env
    /// <c>SEMANTIC_READY_TIMEOUT_SECONDS</c>, default 300 s.</summary>
    public static TimeSpan ReadyTimeout =>
        TimeSpan.FromSeconds(double.TryParse(Environment.GetEnvironmentVariable("SEMANTIC_READY_TIMEOUT_SECONDS"),
            out double seconds) && seconds > 0 ? seconds : 300);

    /// <summary>Gets the loading marker path for a solution.</summary>
    /// <param name="slnPath">Solution path.</param>
    public static string MarkerPath(string slnPath) =>
        Path.Combine(LoadingDir, DaemonRegistry.HashSolution(slnPath) + ".json");

    /// <summary>Records that <paramref name="pid"/> is loading the solution.</summary>
    /// <param name="slnPath">Solution path.</param>
    /// <param name="pid">Loading daemon process id.</param>
    public static void MarkLoading(string slnPath, int pid)
    {
        Directory.CreateDirectory(LoadingDir);
        string path = MarkerPath(slnPath);
        string temp = $"{path}.{pid}.{Guid.NewGuid():N}.tmp";
        var marker = new LoadingMarker(pid, Path.GetFullPath(slnPath), DateTimeOffset.UtcNow.ToString("O"));
        File.WriteAllText(temp, JsonSerializer.Serialize(marker, _jsonOptions));
        File.Move(temp, path, overwrite: true);
    }

    /// <summary>Removes the loading marker if it still names <paramref name="pid"/>.</summary>
    /// <param name="slnPath">Solution path.</param>
    /// <param name="pid">Process id that owns the marker.</param>
    public static void ClearLoading(string slnPath, int pid)
    {
        string path = MarkerPath(slnPath);
        if (ReadPid(path) != pid) return;
        try
        {
            File.Delete(path);
        }
        catch (Exception ex) when (ex is IOException or UnauthorizedAccessException)
        {
            Console.Error.WriteLine($"[startup] failed to clear loading marker '{path}': {ex.Message}");
        }
    }

    /// <summary>Returns the pid of a live process still loading the solution, else null.
    /// A marker whose process has exited is removed.</summary>
    /// <param name="slnPath">Solution path.</param>
    public static int? TryGetLoadingPid(string slnPath)
    {
        string path = MarkerPath(slnPath);
        int? pid = ReadPid(path);
        if (pid is null) return null;
        if (IsAlive(pid.Value)) return pid;
        try { File.Delete(path); }
        catch (Exception ex) when (ex is IOException or UnauthorizedAccessException)
        {
            Console.Error.WriteLine($"[startup] failed to remove stale marker '{path}': {ex.Message}");
        }
        return null;
    }

    /// <summary>True when a process with this id is running.</summary>
    /// <param name="pid">Process id.</param>
    public static bool IsAlive(int pid)
    {
        try
        {
            using System.Diagnostics.Process process = System.Diagnostics.Process.GetProcessById(pid);
            return !process.HasExited;
        }
        catch (ArgumentException)
        {
            return false;
        }
        catch (InvalidOperationException)
        {
            return false;
        }
    }

    private static int? ReadPid(string path)
    {
        try
        {
            string raw = File.ReadAllText(path).Trim();
            if (int.TryParse(raw, out int plainPid)) return plainPid;
            LoadingMarker? marker = JsonSerializer.Deserialize<LoadingMarker>(raw, _jsonOptions);
            return marker?.Pid;
        }
        catch (Exception ex) when (ex is FileNotFoundException or DirectoryNotFoundException or IOException or JsonException)
        {
            return null;
        }
    }
}
