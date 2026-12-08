namespace Semantic.Core;

/// <summary>
/// Thread-safe single-shot cancellation wrapper for debounced background work.
/// Captures <see cref="Token"/> up front and synchronizes <see cref="Cancel"/> with <see cref="Dispose"/>
/// so overlapping debounce events can never raise <see cref="ObjectDisposedException"/>.
/// </summary>
internal sealed class DebounceToken : IDisposable
{
    private readonly object _gate = new();
    private readonly CancellationTokenSource _cts;
    private bool _disposed;

    public DebounceToken()
    {
        _cts = new CancellationTokenSource();
        Token = _cts.Token;
    }

    public CancellationToken Token { get; }

    public void Cancel()
    {
        lock (_gate)
        {
            if (_disposed) return;
            _cts.Cancel();
        }
    }

    public void Dispose()
    {
        lock (_gate)
        {
            if (_disposed) return;
            _disposed = true;
            _cts.Dispose();
        }
    }
}
