using System.Collections.Concurrent;
using Semantic.Core;

namespace Semantic.Daemon;

/// <summary>
/// Watches a solution directory for source and project changes, debouncing rapid back-to-back
/// filesystem events using <see cref="DebounceToken"/> so overlapping notifications never race disposal.
/// </summary>
internal sealed class WorkspaceFileWatcher : IDisposable
{
    private readonly string _solutionDirectory;
    private readonly WorkspaceHost _host;
    private readonly Action _onSolutionReloaded;
    private readonly Action<string> _log;
    private readonly int _debounceMs;
    private readonly FileSystemWatcher _watcher;
    private readonly ConcurrentDictionary<string, DebounceToken> _pending = new(StringComparer.OrdinalIgnoreCase);
    private int _disposed;

    public WorkspaceFileWatcher(
        string solutionDirectory,
        WorkspaceHost host,
        Action onSolutionReloaded,
        Action<string>? log = null,
        int debounceMs = 200)
    {
        _solutionDirectory = Path.GetFullPath(solutionDirectory);
        _host = host;
        _onSolutionReloaded = onSolutionReloaded;
        _log = log ?? Console.Error.WriteLine;
        _debounceMs = debounceMs;
        _watcher = new FileSystemWatcher(solutionDirectory)
        {
            IncludeSubdirectories = true,
            NotifyFilter = NotifyFilters.LastWrite | NotifyFilters.FileName | NotifyFilters.Size,
        };
        _watcher.Changed += OnChanged;
        _watcher.Created += OnChanged;
        _watcher.Deleted += OnChanged;
        _watcher.Renamed += OnRenamed;
        _watcher.EnableRaisingEvents = true;
    }

    private void OnRenamed(object _, RenamedEventArgs e)
    {
        if (Volatile.Read(ref _disposed) != 0) return;
        if (WorkspaceFileFilter.ShouldObserve(e.FullPath, _solutionDirectory) && IsCSharp(e.FullPath))
        {
            _host.RenameOnDisk(e.OldFullPath, e.FullPath);
            return;
        }
        OnChanged(_watcher, e);
    }

    private void OnChanged(object _, FileSystemEventArgs e)
    {
        if (Volatile.Read(ref _disposed) != 0 || !WorkspaceFileFilter.ShouldObserve(e.FullPath, _solutionDirectory)) return;
        bool isCs = IsCSharp(e.FullPath);
        if (isCs) _host.NotifyDiskChange(e.FullPath);

        var next = new DebounceToken();
        CancellationToken token = next.Token;
        _pending.AddOrUpdate(
            e.FullPath,
            next,
            (_, old) =>
            {
                old.Cancel();
                return next;
            });
        if (Volatile.Read(ref _disposed) != 0) next.Cancel();

        _ = Task.Run(() => RunDebouncedAsync(e.FullPath, isCs, next, token), CancellationToken.None);
    }

    private async Task RunDebouncedAsync(string fullPath, bool isCs, DebounceToken slot, CancellationToken token)
    {
        try
        {
            await Task.Delay(_debounceMs, token).ConfigureAwait(false);
            if (Volatile.Read(ref _disposed) != 0) return;
            if (isCs)
            {
                _host.ReloadFromDisk(fullPath);
            }
            else
            {
                await _host.ReloadSolutionAsync(ct: token).ConfigureAwait(false);
                _onSolutionReloaded();
                _log($"[daemon] solution reloaded after project/config change: {fullPath}");
            }
        }
        catch (OperationCanceledException) { }
#pragma warning disable CA1031 // Watcher reload failures log cleanly without terminating the daemon.
        catch (Exception ex)
        {
            _log($"[daemon] watcher reload failed for '{fullPath}': {ex.Message}");
        }
#pragma warning restore CA1031
        finally
        {
            _pending.TryRemove(new KeyValuePair<string, DebounceToken>(fullPath, slot));
            slot.Dispose();
        }
    }

    private static bool IsCSharp(string path) =>
        Path.GetExtension(path).Equals(".cs", StringComparison.OrdinalIgnoreCase);

    public void Dispose()
    {
        if (Interlocked.Exchange(ref _disposed, 1) != 0) return;
        _watcher.EnableRaisingEvents = false;
        _watcher.Changed -= OnChanged;
        _watcher.Created -= OnChanged;
        _watcher.Deleted -= OnChanged;
        _watcher.Renamed -= OnRenamed;
        foreach (DebounceToken pending in _pending.Values)
            pending.Cancel();
        _watcher.Dispose();
    }
}
