namespace Semantic.Core.Process;

/// <summary>
/// Cross-process, async-safe exclusive lock scoped to a solution/project directory via
/// an OS file handle (<see cref="FileShare.None"/>). Unlike <see cref="Mutex"/>, a file handle
/// has no thread affinity and is safe to hold across <see langword="await"/> boundaries, while
/// the OS automatically releases it if a daemon crashes.
/// </summary>
internal static class SolutionBuildLock
{
    private static string LockFilePathFor(string pathOrSolution)
    {
        string dir = Directory.Exists(pathOrSolution)
            ? Path.GetFullPath(pathOrSolution)
            : Path.GetDirectoryName(Path.GetFullPath(pathOrSolution)) ?? Path.GetFullPath(pathOrSolution);
        string hash = DaemonRegistry.HashSolution(dir);
        string lockDir = Path.Combine(
            Environment.GetFolderPath(Environment.SpecialFolder.LocalApplicationData),
            "semantic", "v2", "locks");
        Directory.CreateDirectory(lockDir);
        return Path.Combine(lockDir, $"build-{hash}.lock");
    }

    /// <summary>
    /// Attempts to acquire the per-solution build/restore lock within <paramref name="waitBudget"/>.
    /// Returns <see langword="null"/> if another process/build currently holds the lock.
    /// </summary>
    public static async Task<IDisposable?> TryAcquireAsync(
        string pathOrSolution,
        TimeSpan waitBudget,
        CancellationToken ct = default)
    {
        string lockPath = LockFilePathFor(pathOrSolution);
        var sw = Stopwatch.StartNew();
        while (true)
        {
            ct.ThrowIfCancellationRequested();
            try
            {
                var stream = new FileStream(
                    lockPath,
                    FileMode.OpenOrCreate,
                    FileAccess.ReadWrite,
                    FileShare.None,
                    bufferSize: 1,
                    FileOptions.None);
                return new FileLockLease(stream);
            }
            catch (IOException)
            {
                // Expected when another restore/build holds the exclusive lock.
                if (sw.Elapsed >= waitBudget)
                {
                    return null;
                }
            }
            catch (UnauthorizedAccessException ex)
            {
                await Console.Error.WriteLineAsync($"[build-lock] access denied on '{lockPath}': {ex.Message}")
                    .ConfigureAwait(false);
                return null;
            }

            TimeSpan remaining = waitBudget - sw.Elapsed;
            if (remaining <= TimeSpan.Zero)
            {
                return null;
            }

            TimeSpan step = remaining < TimeSpan.FromMilliseconds(50)
                ? remaining
                : TimeSpan.FromMilliseconds(50);
            await Task.Delay(step, ct).ConfigureAwait(false);
        }
    }

    /// <summary>
    /// Acquires the per-solution build lock, waiting until it becomes free or <paramref name="ct"/> cancels.
    /// </summary>
    public static async Task<IDisposable?> AcquireAsync(string pathOrSolution, CancellationToken ct = default)
    {
        string lockPath = LockFilePathFor(pathOrSolution);
        while (true)
        {
            ct.ThrowIfCancellationRequested();
            try
            {
                var stream = new FileStream(
                    lockPath,
                    FileMode.OpenOrCreate,
                    FileAccess.ReadWrite,
                    FileShare.None,
                    bufferSize: 1,
                    FileOptions.None);
                return new FileLockLease(stream);
            }
            catch (IOException)
            {
                // Another build or auto-restore is active on this solution; wait briefly.
            }
            catch (UnauthorizedAccessException ex)
            {
                await Console.Error.WriteLineAsync($"[build-lock] access denied on '{lockPath}': {ex.Message}")
                    .ConfigureAwait(false);
                return null;
            }

            await Task.Delay(TimeSpan.FromMilliseconds(50), ct).ConfigureAwait(false);
        }
    }

    private sealed class FileLockLease(FileStream stream) : IDisposable
    {
        private int _disposed;

        public void Dispose()
        {
            if (Interlocked.Exchange(ref _disposed, 1) != 0)
            {
                return;
            }

            try
            {
                stream.Dispose();
            }
            catch (IOException ex)
            {
                Console.Error.WriteLine($"[build-lock] dispose skipped: {ex.Message}");
            }
        }
    }
}
