namespace Semantic.Core.Process;

/// <summary>
/// Final completion report of a .NET build/test command that surpassed the MCP soft-timeout
/// ceiling (default 165 s) and finished in the background.
/// </summary>
/// <param name="Label">Human-readable command label.</param>
/// <param name="Artifact">Artifact handle (<c>artifact://build/&lt;id&gt;</c>).</param>
/// <param name="ExitCode">Process exit code (<c>-1</c> if hard-timed-out).</param>
/// <param name="TimedOut">True when the hard timeout terminated the process.</param>
/// <param name="DurationSeconds">Total elapsed duration in seconds.</param>
/// <param name="Summary">Concise completion summary line.</param>
public sealed record BackgroundBuildReport(
    string Label,
    string Artifact,
    int ExitCode,
    bool TimedOut,
    double DurationSeconds,
    string Summary);

/// <summary>
/// Tracks in-flight and completed soft-timeout background builds per <see cref="WorkspaceHost"/>,
/// updates their durable artifact log atomically, and delivers completion reports once on the next RPC call.
/// </summary>
internal sealed class BackgroundBuildTracker
{
    private static readonly UTF8Encoding _utf8NoBom = new(encoderShouldEmitUTF8Identifier: false);
    private readonly ConcurrentQueue<BackgroundBuildReport> _completed = new();
    private int _inFlight;

    public int InFlightCount => Volatile.Read(ref _inFlight);

    public IDisposable BeginInFlight()
    {
        Interlocked.Increment(ref _inFlight);
        return new InFlightLease(this);
    }

    public void RecordCompleted(BackgroundBuildReport report)
    {
        _completed.Enqueue(report);
        while (_completed.Count > 8)
        {
            _completed.TryDequeue(out _);
        }
    }

    public IReadOnlyList<BackgroundBuildReport> DrainCompleted()
    {
        var items = new List<BackgroundBuildReport>();
        while (_completed.TryDequeue(out BackgroundBuildReport? item))
        {
            items.Add(item);
        }
        return items;
    }

    public async Task<bool> WaitAllAsync(TimeSpan timeout, CancellationToken ct = default)
    {
        var sw = Stopwatch.StartNew();
        while (Volatile.Read(ref _inFlight) > 0)
        {
            if (sw.Elapsed >= timeout)
            {
                return false;
            }
            await Task.Delay(TimeSpan.FromMilliseconds(25), ct).ConfigureAwait(false);
        }
        return true;
    }

    public static string ArtifactDirectory()
    {
        string dir = Path.Combine(
            Environment.GetFolderPath(Environment.SpecialFolder.LocalApplicationData),
            "semantic", "artifacts");
        Directory.CreateDirectory(dir);
        return dir;
    }

    public static (string Id, string Handle) CreateBuildArtifact(string content)
    {
        string id = Guid.NewGuid().ToString("N");
        string path = Path.Combine(ArtifactDirectory(), id + ".log");
        File.WriteAllText(path, content, _utf8NoBom);
        return (id, $"artifact://build/{id}");
    }

    public static void UpdateBuildArtifactAtomic(string artifactId, string content)
    {
        string dir = ArtifactDirectory();
        string targetPath = Path.Combine(dir, artifactId + ".log");
        string tempPath = Path.Combine(dir, $".{artifactId}.{Guid.NewGuid():N}.tmp");
        try
        {
            File.WriteAllText(tempPath, content, _utf8NoBom);
            File.Move(tempPath, targetPath, overwrite: true);
        }
        catch (Exception ex) when (ex is IOException or UnauthorizedAccessException)
        {
            Console.Error.WriteLine($"[bg-build] atomic artifact move failed for '{artifactId}': {ex.Message}; retrying direct write.");
            try
            {
                if (File.Exists(tempPath)) File.Delete(tempPath);
                File.WriteAllText(targetPath, content, _utf8NoBom);
            }
            catch (Exception fallbackEx) when (fallbackEx is IOException or UnauthorizedAccessException)
            {
                Console.Error.WriteLine($"[bg-build] artifact write failed for '{artifactId}': {fallbackEx.Message}");
            }
        }
    }

    public static string FormatPartialLog(string body, string label, double elapsedSeconds, double hardSeconds)
    {
        var sb = new StringBuilder(body);
        if (sb.Length > 0 && sb[^1] != '\n')
        {
            sb.AppendLine();
        }
        sb.Append(FormattableString.Invariant(
            $"--- STILL RUNNING IN BACKGROUND: {label} (elapsed {elapsedSeconds:F1}s, hard timeout {hardSeconds:F0}s) ---"));
        sb.AppendLine();
        return sb.ToString();
    }

    public static string FormatCompletedLog(string body, string summary)
    {
        var sb = new StringBuilder(body);
        if (sb.Length > 0 && sb[^1] != '\n')
        {
            sb.AppendLine();
        }
        sb.Append("=== FINAL RESULT: ").Append(summary).Append(" ===");
        sb.AppendLine();
        return sb.ToString();
    }

    private sealed class InFlightLease(BackgroundBuildTracker owner) : IDisposable
    {
        private int _disposed;
        public void Dispose()
        {
            if (Interlocked.Exchange(ref _disposed, 1) == 0)
            {
                Interlocked.Decrement(ref owner._inFlight);
            }
        }
    }
}
