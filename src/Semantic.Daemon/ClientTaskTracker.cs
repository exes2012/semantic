using System.Collections.Concurrent;

namespace Semantic.Daemon;

/// <summary>Tracks active pipe client handler tasks for bounded graceful shutdown.</summary>
internal sealed class ClientTaskTracker
{
    private readonly ConcurrentDictionary<long, Task> _active = new();
    private long _nextId;
    private int _disposing;

    public bool TryBeginDispose() => Interlocked.Exchange(ref _disposing, 1) == 0;

    public void Run(Func<Task> work)
    {
        long id = Interlocked.Increment(ref _nextId);
        Task task = RunAndUntrackAsync(id, work);
        _active[id] = task;
        if (task.IsCompleted)
        {
            _active.TryRemove(id, out Task? _);
        }
    }

    public Task DrainAsync() => DrainAsync(TimeSpan.FromSeconds(2));

    public async Task DrainAsync(TimeSpan timeout)
    {
        Task[] snapshot = _active.Values.ToArray();
        if (snapshot.Length > 0)
        {
            await Task.WhenAny(Task.WhenAll(snapshot), Task.Delay(timeout, CancellationToken.None))
                .ConfigureAwait(false);
        }
    }

    private async Task RunAndUntrackAsync(long id, Func<Task> work)
    {
        try
        {
            await Task.Run(work, CancellationToken.None).ConfigureAwait(false);
        }
        finally
        {
            _active.TryRemove(id, out Task? _);
        }
    }
}
