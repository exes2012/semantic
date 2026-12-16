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
internal sealed class BackgroundBuildTracker : IDisposable
{
    private static readonly UTF8Encoding _utf8NoBom = new(encoderShouldEmitUTF8Identifier: false);
    private readonly ConcurrentQueue<BackgroundBuildReport> _completed = new();
    private readonly ConcurrentDictionary<long, ActiveHandleSlot> _active = new();
    private long _nextId;
    private int _inFlight;
    private int _disposed;

    public int InFlightCount => Volatile.Read(ref _inFlight);
    public bool IsDisposed => Volatile.Read(ref _disposed) != 0;

    public IDisposable BeginInFlight()
    {
        Interlocked.Increment(ref _inFlight);
        return new InFlightLease(this);
    }

    public ActiveBuildRegistration RegisterActive(RunningProcessHandle handle)
    {
        long id = Interlocked.Increment(ref _nextId);
        var slot = new ActiveHandleSlot(handle);
        _active[id] = slot;
        Interlocked.Increment(ref _inFlight);
        if (Volatile.Read(ref _disposed) != 0)
        {
            handle.CancelAndKill();
        }
        return new ActiveBuildRegistration(this, id, slot);
    }

    public void Dispose()
    {
        if (Interlocked.Exchange(ref _disposed, 1) != 0)
        {
            return;
        }
        var tasks = new List<Task>();
        var handles = new List<RunningProcessHandle>();
        foreach (ActiveHandleSlot slot in _active.Values)
        {
            slot.Handle.CancelAndKill();
            handles.Add(slot.Handle);
            if (slot.CompletionTask is { } task)
            {
                tasks.Add(task);
            }
        }
        if (tasks.Count > 0)
        {
            try
            {
                Task.WaitAll(tasks.ToArray(), TimeSpan.FromSeconds(1));
            }
            catch (AggregateException ex)
            {
                Console.Error.WriteLine($"[bg-build] background build wait on dispose completed with error: {ex.GetBaseException().Message}");
            }
        }
        foreach (RunningProcessHandle handle in handles)
        {
            handle.Dispose();
        }
        _active.Clear();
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

    internal sealed class ActiveHandleSlot(RunningProcessHandle handle)
    {
        public RunningProcessHandle Handle { get; } = handle;
        public Task? CompletionTask { get; set; }
    }

    internal sealed class ActiveBuildRegistration(
        BackgroundBuildTracker owner,
        long id,
        ActiveHandleSlot slot) : IDisposable
    {
        private int _disposed;

        public void AttachTask(Task task)
        {
            if (Volatile.Read(ref _disposed) == 0)
            {
                slot.CompletionTask = task;
            }
        }

        public void Dispose()
        {
            if (Interlocked.Exchange(ref _disposed, 1) == 0)
            {
                owner._active.TryRemove(id, out _);
                Interlocked.Decrement(ref owner._inFlight);
            }
        }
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
