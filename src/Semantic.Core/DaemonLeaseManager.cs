using System.ComponentModel;
using System.Globalization;

namespace Semantic.Core;

/// <summary>Tracks daemon client leases, hub PID liveness, and idle/orphan shutdown state.</summary>
public sealed class DaemonLeaseManager
{
    internal const int DefaultOrphanGraceSeconds = 120;
    internal static readonly TimeSpan HubSweepInterval = TimeSpan.FromSeconds(10);

    private readonly ConcurrentDictionary<string, long> _leases = new();
    private readonly object _hubGate = new();
    private readonly HashSet<int> _hubPids = [];
    private readonly TimeProvider _time;
    private readonly TimeSpan _orphanGrace;
    private readonly Func<int, bool> _isPidAlive;
    private readonly Action<string> _debugLog;
    private long _lastActivityTicks;
    private bool _everLeasedHub;
    private long? _hubEmptySinceTicks;

    /// <summary>Initializes a lease manager.</summary>
    /// <param name="leaseTtl">Duration of an acquired lease.</param>
    /// <param name="idleTimeout">Duration before an unused daemon may stop.</param>
    /// <param name="time">Optional clock used for deterministic tests.</param>
    public DaemonLeaseManager(TimeSpan leaseTtl, TimeSpan idleTimeout, TimeProvider? time = null)
        : this(leaseTtl, idleTimeout, ResolveOrphanGrace(), time)
    {
    }

    internal DaemonLeaseManager(
        TimeSpan leaseTtl,
        TimeSpan idleTimeout,
        TimeSpan orphanGrace,
        TimeProvider? time = null,
        Func<int, bool>? isPidAlive = null,
        Action<string>? debugLog = null)
    {
        ArgumentOutOfRangeException.ThrowIfLessThanOrEqual(leaseTtl, TimeSpan.Zero);
        ArgumentOutOfRangeException.ThrowIfLessThanOrEqual(idleTimeout, TimeSpan.Zero);
        ArgumentOutOfRangeException.ThrowIfLessThan(orphanGrace, TimeSpan.Zero);
        LeaseTtl = leaseTtl;
        IdleTimeout = idleTimeout;
        _orphanGrace = orphanGrace;
        _time = time ?? TimeProvider.System;
        _debugLog = debugLog ?? Console.Error.WriteLine;
        _isPidAlive = isPidAlive ?? (pid => IsProcessAlive(pid, _debugLog));
        _lastActivityTicks = UtcNow.UtcTicks;
    }

    /// <summary>Gets the lease duration.</summary>
    public TimeSpan LeaseTtl { get; }
    /// <summary>Gets the idle shutdown duration.</summary>
    public TimeSpan IdleTimeout { get; }
    /// <summary>Gets the number of active leases.</summary>
    public int ActiveCount => _leases.Count;

    internal TimeSpan OrphanGrace => _orphanGrace;

    internal int ActiveHubCount
    {
        get
        {
            lock (_hubGate) return _hubPids.Count;
        }
    }

    internal bool EverLeasedHub
    {
        get
        {
            lock (_hubGate) return _everLeasedHub;
        }
    }

    internal static TimeSpan ResolveOrphanGrace()
    {
        string? raw = Environment.GetEnvironmentVariable("SEMANTIC_DAEMON_ORPHAN_GRACE_SECS");
        if (int.TryParse(raw?.Trim(), NumberStyles.Integer, CultureInfo.InvariantCulture, out int secs) && secs >= 0)
            return TimeSpan.FromSeconds(secs);
        return TimeSpan.FromSeconds(DefaultOrphanGraceSeconds);
    }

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

    internal int AcquireHub(int hubPid)
    {
        ArgumentOutOfRangeException.ThrowIfLessThanOrEqual(hubPid, 0);
        lock (_hubGate)
        {
            _hubPids.Add(hubPid);
            _everLeasedHub = true;
            _hubEmptySinceTicks = null;
            Touch();
            return _hubPids.Count;
        }
    }

    internal int ReleaseHub(int hubPid)
    {
        ArgumentOutOfRangeException.ThrowIfLessThanOrEqual(hubPid, 0);
        lock (_hubGate)
        {
            _hubPids.Remove(hubPid);
            if (_everLeasedHub && _hubPids.Count == 0 && _hubEmptySinceTicks is null)
                _hubEmptySinceTicks = UtcNow.UtcTicks;
            Touch();
            return _hubPids.Count;
        }
    }

    /// <summary>Removes expired leases and reports whether idle shutdown is due.</summary>
    public bool SweepAndShouldStop() => SweepAndShouldStop(hasActiveBuilds: false);

    internal bool SweepAndShouldStop(bool hasActiveBuilds)
    {
        long now = UtcNow.UtcTicks;
        foreach (var lease in _leases.Where(x => x.Value <= now).ToArray())
            ((ICollection<KeyValuePair<string, long>>)_leases).Remove(lease);

        int[] snapshot;
        lock (_hubGate)
        {
            if (!_everLeasedHub)
            {
                if (hasActiveBuilds)
                {
                    Touch();
                    return false;
                }
                return _leases.IsEmpty && now - Interlocked.Read(ref _lastActivityTicks) >= IdleTimeout.Ticks;
            }
            snapshot = [.. _hubPids];
        }

        List<int>? deadPids = FindDeadPids(snapshot);

        lock (_hubGate)
        {
            long currentNow = UtcNow.UtcTicks;
            if (deadPids is not null)
            {
                foreach (int dead in deadPids)
                {
                    if (_hubPids.Remove(dead))
                        _debugLog($"[daemon] [debug] dropped dead hub lease PID {dead} (remaining={_hubPids.Count}).");
                }
            }

            if (_hubPids.Count == 0 && _hubEmptySinceTicks is null)
                _hubEmptySinceTicks = currentNow;

            if (hasActiveBuilds || !_leases.IsEmpty || _hubPids.Count > 0)
                return false;

            return _hubEmptySinceTicks is long emptySince &&
                currentNow - emptySince >= _orphanGrace.Ticks;
        }
    }

    /// <summary>Records activity so the idle shutdown timer resets.</summary>
    public void RecordActivity() => Touch();

    internal static bool IsProcessAlive(int pid, Action<string>? debugLog = null)
    {
        if (pid <= 0) return false;
        try
        {
            using System.Diagnostics.Process process = System.Diagnostics.Process.GetProcessById(pid);
            bool exited = process.HasExited;
            if (exited)
                debugLog?.Invoke($"[daemon] [debug] hub PID {pid} has exited.");
            return !exited;
        }
        catch (ArgumentException ex)
        {
            debugLog?.Invoke($"[daemon] [debug] hub PID {pid} is not running ({ex.Message}).");
            return false;
        }
        catch (InvalidOperationException ex)
        {
            debugLog?.Invoke($"[daemon] [debug] hub PID {pid} exited during liveness check ({ex.Message}).");
            return false;
        }
        catch (Win32Exception ex)
        {
            // ERROR_ACCESS_DENIED (5) indicates an existing elevated/protected process.
            debugLog?.Invoke($"[daemon] [debug] hub PID {pid} liveness check hit Win32 error {ex.NativeErrorCode}: {ex.Message}");
            return ex.NativeErrorCode == 5;
        }
    }

    private List<int>? FindDeadPids(int[] snapshot)
    {
        List<int>? dead = null;
        foreach (int pid in snapshot)
        {
            if (!_isPidAlive(pid))
            {
                dead ??= [];
                dead.Add(pid);
            }
        }
        return dead;
    }

    private DateTimeOffset UtcNow => _time.GetUtcNow();
    private void Touch() => Interlocked.Exchange(ref _lastActivityTicks, UtcNow.UtcTicks);
}
