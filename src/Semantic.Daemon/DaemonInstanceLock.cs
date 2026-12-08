namespace Semantic.Daemon;

/// <summary>
/// OS-level named single-instance lock (<c>Local\semantic-v2-&lt;hash16&gt;</c>) preventing
/// concurrent cold-start requests from spawning competing daemons on the same Named Pipe.
/// </summary>
internal sealed class DaemonInstanceLock : IDisposable
{
    private readonly Mutex _mutex;
    private bool _disposed;

    private DaemonInstanceLock(Mutex mutex, string name)
    {
        _mutex = mutex;
        Name = name;
    }

    public string Name { get; }

    public static DaemonInstanceLock? TryAcquire(string slnHash16)
    {
        string name = $"Local\\semantic-v2-{slnHash16}";
        var mutex = new Mutex(initiallyOwned: true, name, out bool createdNew);
        if (createdNew)
            return new DaemonInstanceLock(mutex, name);

        bool acquired;
        try
        {
            acquired = mutex.WaitOne(0);
        }
        catch (AbandonedMutexException)
        {
            // Previous daemon exited abruptly; the OS transferred ownership of the abandoned mutex to us.
            acquired = true;
        }

        if (acquired)
            return new DaemonInstanceLock(mutex, name);

        mutex.Dispose();
        return null;
    }

    public void Dispose()
    {
        if (_disposed) return;
        _disposed = true;
        try
        {
            _mutex.ReleaseMutex();
        }
        catch (ApplicationException)
        {
            // Dispose may run on a different async continuation thread; closing the handle still releases ownership.
        }
        _mutex.Dispose();
    }
}
