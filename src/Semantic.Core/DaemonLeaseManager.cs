namespace Semantic.Core;

/// <summary>Tracks daemon client leases and idle-shutdown state.</summary>
public sealed class DaemonLeaseManager
{
    private readonly ConcurrentDictionary<string, long> _leases = new();
    private readonly TimeProvider _time;
    private long _lastActivityTicks;

    /// <summary>Initializes a lease manager.</summary>
    /// <param name="leaseTtl">Duration of an acquired lease.</param>
    /// <param name="idleTimeout">Duration before an unused daemon may stop.</param>
    /// <param name="time">Optional clock used for deterministic tests.</param>
    public DaemonLeaseManager(TimeSpan leaseTtl, TimeSpan idleTimeout, TimeProvider? time = null)
    {
        ArgumentOutOfRangeException.ThrowIfLessThanOrEqual(leaseTtl, TimeSpan.Zero);
        ArgumentOutOfRangeException.ThrowIfLessThanOrEqual(idleTimeout, TimeSpan.Zero);
        LeaseTtl = leaseTtl;
        IdleTimeout = idleTimeout;
        _time = time ?? TimeProvider.System;
        _lastActivityTicks = UtcNow.UtcTicks;
    }

    /// <summary>Gets the lease duration.</summary>
    public TimeSpan LeaseTtl { get; }
    /// <summary>Gets the idle shutdown duration.</summary>
    public TimeSpan IdleTimeout { get; }
    /// <summary>Gets the number of active leases.</summary>
    public int ActiveCount => _leases.Count;

    /// <summary>Acquires a new lease and returns its identifier.</summary>
    public string Acquire()
    {
        var id = Guid.NewGuid().ToString("N");
        _leases[id] = (UtcNow + LeaseTtl).UtcTicks;
        Touch();
        return id;
    }

    /// <summary>Renews an active lease.</summary>
    /// <param name="id">Lease identifier.</param>
    public bool Renew(string id)
    {
        if (!_leases.TryGetValue(id, out var expiry) || expiry <= UtcNow.UtcTicks)
        {
            _leases.TryRemove(id, out _);
            return false;
        }
        _leases[id] = (UtcNow + LeaseTtl).UtcTicks;
        Touch();
        return true;
    }

    /// <summary>Releases a lease if it exists.</summary>
    /// <param name="id">Lease identifier.</param>
    public void Release(string id)
    {
        _leases.TryRemove(id, out _);
        Touch();
    }

    /// <summary>Removes expired leases and reports whether idle shutdown is due.</summary>
    public bool SweepAndShouldStop()
    {
        var now = UtcNow.UtcTicks;
        foreach (var lease in _leases.Where(x => x.Value <= now).ToArray())
            ((ICollection<KeyValuePair<string, long>>)_leases).Remove(lease);
        return _leases.IsEmpty && now - Interlocked.Read(ref _lastActivityTicks) >= IdleTimeout.Ticks;
    }

    /// <summary>Records activity so the idle shutdown timer resets.</summary>
    public void RecordActivity() => Touch();

    private DateTimeOffset UtcNow => _time.GetUtcNow();
    private void Touch() => Interlocked.Exchange(ref _lastActivityTicks, UtcNow.UtcTicks);
}
