using System.ComponentModel;

namespace Semantic.Core.Process;

internal readonly record struct BoundedProcessResult(
    int ExitCode,
    string Output,
    bool TimedOut,
    bool PipeForceClosed);

internal readonly record struct SoftBoundedProcessResult(
    bool StillRunning,
    BoundedProcessResult? Completed,
    string? PartialOutput,
    double ElapsedSeconds,
    RunningProcessHandle? Handle);

internal sealed class RunningProcessHandle : IDisposable
{
    private readonly System.Diagnostics.Process _process;
    private readonly Task _stdoutTask;
    private readonly Task _stderrTask;
    private readonly StringBuilder _stdoutBuf;
    private readonly StringBuilder _stderrBuf;
    private readonly object _stdoutGate;
    private readonly object _stderrGate;
    private readonly Stopwatch _started;
    private readonly TimeSpan _hardTimeout;
    private readonly TimeSpan _pipeGrace;
    private readonly IDisposable? _ownedLease1;
    private readonly IDisposable? _ownedLease2;
    private readonly object _disposeGate = new();
    private readonly CancellationTokenSource _cancelCts = new();
    private int _cancelled;
    private int _disposed;

    internal RunningProcessHandle(
        System.Diagnostics.Process process,
        Task stdoutTask,
        Task stderrTask,
        StringBuilder stdoutBuf,
        StringBuilder stderrBuf,
        object stdoutGate,
        object stderrGate,
        Stopwatch started,
        TimeSpan hardTimeout,
        TimeSpan pipeGrace,
        IDisposable? ownedLease1,
        IDisposable? ownedLease2)
    {
        _process = process;
        _stdoutTask = stdoutTask;
        _stderrTask = stderrTask;
        _stdoutBuf = stdoutBuf;
        _stderrBuf = stderrBuf;
        _stdoutGate = stdoutGate;
        _stderrGate = stderrGate;
        _started = started;
        _hardTimeout = hardTimeout;
        _pipeGrace = pipeGrace;
        _ownedLease1 = ownedLease1;
        _ownedLease2 = ownedLease2;
    }

    public void CancelAndKill()
    {
        Interlocked.Exchange(ref _cancelled, 1);
        lock (_disposeGate)
        {
            if (_disposed != 0)
            {
                return;
            }
            try
            {
                _cancelCts.Cancel();
            }
            catch (ObjectDisposedException ex)
            {
                Console.Error.WriteLine($"[process] background cancel skipped: {ex.Message}");
            }
            BoundedProcessRunner.TryKillProcessTree(_process);
        }
    }

    public async Task<(BoundedProcessResult Result, double DurationSeconds)> WaitToCompletionAsync()
    {
        try
        {
            TimeSpan remaining = _hardTimeout - _started.Elapsed;
            bool timedOut = Volatile.Read(ref _cancelled) != 0;
            if (timedOut || remaining <= TimeSpan.Zero)
            {
                timedOut = true;
                BoundedProcessRunner.TryKillProcessTree(_process);
                await BoundedProcessRunner.WaitBrieflyForExitAsync(_process).ConfigureAwait(false);
            }
            else
            {
                using var hardCts = new CancellationTokenSource(remaining);
                using CancellationTokenSource? linkedCts = CreateLinkedWaitCts(hardCts.Token);
                if (linkedCts is null)
                {
                    timedOut = true;
                    BoundedProcessRunner.TryKillProcessTree(_process);
                    await BoundedProcessRunner.WaitBrieflyForExitAsync(_process).ConfigureAwait(false);
                }
                else
                {
                    try
                    {
                        await _process.WaitForExitAsync(linkedCts.Token).ConfigureAwait(false);
                    }
                    catch (OperationCanceledException)
                    {
                        timedOut = true;
                        BoundedProcessRunner.TryKillProcessTree(_process);
                        await BoundedProcessRunner.WaitBrieflyForExitAsync(_process).ConfigureAwait(false);
                    }
                }
            }

            if (Volatile.Read(ref _cancelled) != 0)
            {
                timedOut = true;
            }

            TimeSpan grace = timedOut ? TimeSpan.FromMilliseconds(150) : _pipeGrace;
            bool pipeForceClosed = await BoundedProcessRunner.DrainAndClosePipesAsync(
                _process, _stdoutTask, _stderrTask, grace).ConfigureAwait(false);

            int exitCode = timedOut ? -1 : BoundedProcessRunner.SafeExitCode(_process);
            string combined = BoundedProcessRunner.Snapshot(_stdoutBuf, _stdoutGate)
                + Environment.NewLine
                + BoundedProcessRunner.Snapshot(_stderrBuf, _stderrGate);
            double dur = Math.Round(_started.Elapsed.TotalSeconds, 1);
            return (new BoundedProcessResult(exitCode, combined, timedOut, pipeForceClosed), dur);
        }
        finally
        {
            Dispose();
        }
    }

    private CancellationTokenSource? CreateLinkedWaitCts(CancellationToken hardToken)
    {
        lock (_disposeGate)
        {
            if (_disposed != 0)
            {
                return null;
            }
            return CancellationTokenSource.CreateLinkedTokenSource(hardToken, _cancelCts.Token);
        }
    }

    public void Dispose()
    {
        lock (_disposeGate)
        {
            if (_disposed != 0)
            {
                return;
            }
            _disposed = 1;
            _process.Dispose();
            _cancelCts.Dispose();
        }
        _ownedLease1?.Dispose();
        _ownedLease2?.Dispose();
    }
}

internal static class BoundedProcessRunner
{
    internal const int DefaultTimeoutSeconds = 300;
    internal const int DefaultSoftTimeoutSeconds = 165;
    internal const int DefaultPipeGraceMs = 200;
    private const int MaxStreamChars = 8 * 1024 * 1024;

    public static TimeSpan ResolveTimeout(int? explicitSeconds)
    {
        int raw = explicitSeconds ?? ParseEnvInt("SEMANTIC_BUILD_TIMEOUT_SEC", DefaultTimeoutSeconds);
        return TimeSpan.FromSeconds(Math.Clamp(raw, 5, 1800));
    }

    public static TimeSpan ResolveSoftTimeout()
    {
        int raw = ParseEnvInt("SEMANTIC_MCP_SOFT_TIMEOUT_SEC", DefaultSoftTimeoutSeconds);
        return TimeSpan.FromSeconds(Math.Clamp(raw, 1, 600));
    }

    public static TimeSpan ResolvePipeGrace()
    {
        int ms = ParseEnvInt("SEMANTIC_PIPE_GRACE_MS", DefaultPipeGraceMs);
        return TimeSpan.FromMilliseconds(Math.Clamp(ms, 25, 5000));
    }

    public static async Task<BoundedProcessResult> RunAsync(
        ProcessStartInfo psi,
        TimeSpan timeout,
        TimeSpan pipeGrace,
        CancellationToken ct)
    {
        ct.ThrowIfCancellationRequested();
        using System.Diagnostics.Process process = System.Diagnostics.Process.Start(psi)
            ?? throw new InvalidOperationException($"Could not start process '{psi.FileName}'.");
        TryCloseStandardInput(process, psi);

        var stdoutBuf = new StringBuilder();
        var stderrBuf = new StringBuilder();
        object stdoutGate = new();
        object stderrGate = new();

        Task stdoutTask = DrainReaderAsync(process.StandardOutput, stdoutBuf, stdoutGate);
        Task stderrTask = DrainReaderAsync(process.StandardError, stderrBuf, stderrGate);

        bool timedOut = false;
        using var timeoutCts = CancellationTokenSource.CreateLinkedTokenSource(ct);
        timeoutCts.CancelAfter(timeout);

        try
        {
            await process.WaitForExitAsync(timeoutCts.Token).ConfigureAwait(false);
        }
        catch (OperationCanceledException) when (ct.IsCancellationRequested)
        {
            await KillOnExternalCancelAsync(process, psi.FileName, stdoutTask, stderrTask).ConfigureAwait(false);
            throw;
        }
        catch (OperationCanceledException)
        {
            timedOut = true;
            TryKillProcessTree(process);
            await WaitBrieflyForExitAsync(process).ConfigureAwait(false);
        }

        TimeSpan grace = timedOut ? TimeSpan.FromMilliseconds(150) : pipeGrace;
        bool pipeForceClosed = await DrainAndClosePipesAsync(process, stdoutTask, stderrTask, grace)
            .ConfigureAwait(false);

        int exitCode = timedOut ? -1 : SafeExitCode(process);
        string combined = Snapshot(stdoutBuf, stdoutGate) + Environment.NewLine + Snapshot(stderrBuf, stderrGate);
        return new BoundedProcessResult(exitCode, combined, timedOut, pipeForceClosed);
    }

    /// <summary>
    /// Runs <paramref name="psi"/> with a non-killing soft handoff limit and a hard kill timeout.
    /// Ownership of <paramref name="ownedLease1"/> and <paramref name="ownedLease2"/> transfers to
    /// the returned <see cref="RunningProcessHandle"/> when the command continues in the background.
    /// </summary>
    public static async Task<SoftBoundedProcessResult> RunSoftBoundedAsync(
        ProcessStartInfo psi,
        TimeSpan softTimeout,
        TimeSpan hardTimeout,
        TimeSpan pipeGrace,
        IDisposable? ownedLease1,
        IDisposable? ownedLease2,
        CancellationToken ct)
    {
        System.Diagnostics.Process? process = null;
        Task? stdoutTask = null;
        Task? stderrTask = null;
        bool transferredOwnership = false;
        try
        {
            ct.ThrowIfCancellationRequested();
            var started = Stopwatch.StartNew();
            process = System.Diagnostics.Process.Start(psi)
                ?? throw new InvalidOperationException($"Could not start process '{psi.FileName}'.");
            TryCloseStandardInput(process, psi);

            var stdoutBuf = new StringBuilder();
            var stderrBuf = new StringBuilder();
            object stdoutGate = new();
            object stderrGate = new();

            stdoutTask = DrainReaderAsync(process.StandardOutput, stdoutBuf, stdoutGate);
            stderrTask = DrainReaderAsync(process.StandardError, stderrBuf, stderrGate);

            bool canHandoff = softTimeout < hardTimeout;
            TimeSpan waitLimit = canHandoff ? softTimeout : hardTimeout;
            bool exceededWait = await WaitForExitBoundedAsync(process, waitLimit, ct).ConfigureAwait(false);

            if (exceededWait && canHandoff)
            {
                string partial = Snapshot(stdoutBuf, stdoutGate) + Environment.NewLine + Snapshot(stderrBuf, stderrGate);
                double elapsed = Math.Round(started.Elapsed.TotalSeconds, 1);
                var handle = new RunningProcessHandle(
                    process, stdoutTask, stderrTask,
                    stdoutBuf, stderrBuf, stdoutGate, stderrGate,
                    started, hardTimeout, pipeGrace,
                    ownedLease1, ownedLease2);
                transferredOwnership = true;
                return new SoftBoundedProcessResult(true, null, partial, elapsed, handle);
            }

            bool timedOut = exceededWait;
            BoundedProcessResult completed = await FinalizeProcessOutputAsync(
                process, stdoutTask, stderrTask, stdoutBuf, stderrBuf, stdoutGate, stderrGate,
                timedOut, pipeGrace).ConfigureAwait(false);
            double dur = Math.Round(started.Elapsed.TotalSeconds, 1);
            return new SoftBoundedProcessResult(false, completed, null, dur, null);
        }
        catch (OperationCanceledException) when (ct.IsCancellationRequested)
        {
            await KillOnExternalCancelAsync(process, psi.FileName, stdoutTask, stderrTask).ConfigureAwait(false);
            throw;
        }
        finally
        {
            if (!transferredOwnership)
            {
                if (process is not null)
                {
                    TryKillProcessTree(process);
                }
                process?.Dispose();
                ownedLease1?.Dispose();
                ownedLease2?.Dispose();
            }
        }
    }

    private static async Task<bool> WaitForExitBoundedAsync(
        System.Diagnostics.Process process,
        TimeSpan waitLimit,
        CancellationToken ct)
    {
        using var waitCts = CancellationTokenSource.CreateLinkedTokenSource(ct);
        waitCts.CancelAfter(waitLimit);
        try
        {
            await process.WaitForExitAsync(waitCts.Token).ConfigureAwait(false);
            return false;
        }
        catch (OperationCanceledException) when (!ct.IsCancellationRequested)
        {
            return true;
        }
    }

    private static async Task<BoundedProcessResult> FinalizeProcessOutputAsync(
        System.Diagnostics.Process process,
        Task stdoutTask,
        Task stderrTask,
        StringBuilder stdoutBuf,
        StringBuilder stderrBuf,
        object stdoutGate,
        object stderrGate,
        bool timedOut,
        TimeSpan pipeGrace)
    {
        if (timedOut)
        {
            TryKillProcessTree(process);
            await WaitBrieflyForExitAsync(process).ConfigureAwait(false);
        }

        TimeSpan grace = timedOut ? TimeSpan.FromMilliseconds(150) : pipeGrace;
        bool pipeForceClosed = await DrainAndClosePipesAsync(process, stdoutTask, stderrTask, grace)
            .ConfigureAwait(false);

        int exitCode = timedOut ? -1 : SafeExitCode(process);
        string combined = Snapshot(stdoutBuf, stdoutGate) + Environment.NewLine + Snapshot(stderrBuf, stderrGate);
        return new BoundedProcessResult(exitCode, combined, timedOut, pipeForceClosed);
    }

    private static void TryCloseStandardInput(System.Diagnostics.Process process, ProcessStartInfo psi)
    {
        if (!psi.RedirectStandardInput)
        {
            return;
        }
        try
        {
            process.StandardInput.Close();
        }
        catch (Exception ex) when (ex is InvalidOperationException or ObjectDisposedException or IOException)
        {
            Console.Error.WriteLine($"[process] stdin close skipped: {ex.Message}");
        }
    }

    private static async Task DrainReaderAsync(StreamReader reader, StringBuilder buffer, object gate)
    {
        char[] chunk = new char[4096];
        try
        {
            while (true)
            {
                int read = await reader.ReadAsync(chunk, 0, chunk.Length).ConfigureAwait(false);
                if (read <= 0)
                {
                    break;
                }

                lock (gate)
                {
                    if (buffer.Length < MaxStreamChars)
                    {
                        int take = Math.Min(read, MaxStreamChars - buffer.Length);
                        buffer.Append(chunk, 0, take);
                    }
                }
            }
        }
        catch (ObjectDisposedException)
        {
            // Expected when a hung descendant pipe is force-closed after the main process exits.
        }
        catch (IOException ex)
        {
            await Console.Error.WriteLineAsync($"[process] pipe drain stopped: {ex.Message}").ConfigureAwait(false);
        }
    }

    internal static string Snapshot(StringBuilder buffer, object gate)
    {
        lock (gate)
        {
            return buffer.ToString();
        }
    }

    private static async Task KillOnExternalCancelAsync(
        System.Diagnostics.Process? process,
        string fileName,
        Task? stdoutTask,
        Task? stderrTask)
    {
        if (process is null) return;
        await Console.Error.WriteLineAsync(
            $"[process] cancelling '{fileName}' (pid {SafePid(process)}): external cancellation requested; killing process tree.")
            .ConfigureAwait(false);
        TryKillProcessTree(process);
        await WaitBrieflyForExitAsync(process).ConfigureAwait(false);
        if (stdoutTask is not null && stderrTask is not null)
        {
            await DrainAndClosePipesAsync(process, stdoutTask, stderrTask, TimeSpan.FromMilliseconds(150))
                .ConfigureAwait(false);
        }
        else
        {
            TryClosePipes(process);
        }
    }

    internal static async Task<bool> DrainAndClosePipesAsync(
        System.Diagnostics.Process process,
        Task stdoutTask,
        Task stderrTask,
        TimeSpan grace)
    {
        Task allReaders = Task.WhenAll(stdoutTask, stderrTask);
        Task finished = await Task.WhenAny(allReaders, Task.Delay(grace, CancellationToken.None))
            .ConfigureAwait(false);
        bool pipeForceClosed = finished != allReaders;
        if (pipeForceClosed)
        {
            TryClosePipes(process);
        }
        return pipeForceClosed;
    }

    internal static void TryKillProcessTree(System.Diagnostics.Process process)
    {
        try
        {
            if (!process.HasExited)
            {
                process.Kill(entireProcessTree: true);
            }
        }
        catch (Exception ex) when (ex is InvalidOperationException or Win32Exception or AggregateException or ObjectDisposedException)
        {
            Console.Error.WriteLine($"[process] tree kill skipped: {ex.Message}");
        }
    }

    private static int SafePid(System.Diagnostics.Process process)
    {
        try
        {
            return process.Id;
        }
        catch (Exception ex) when (ex is InvalidOperationException or ObjectDisposedException)
        {
            Console.Error.WriteLine($"[process] pid lookup skipped: {ex.Message}");
            return -1;
        }
    }

    internal static async Task WaitBrieflyForExitAsync(System.Diagnostics.Process process)
    {
        using var killWait = new CancellationTokenSource(TimeSpan.FromMilliseconds(500));
        try
        {
            await process.WaitForExitAsync(killWait.Token).ConfigureAwait(false);
        }
        catch (OperationCanceledException)
        {
            await Console.Error.WriteLineAsync("[process] timed-out process did not finish exiting within 500ms after kill.")
                .ConfigureAwait(false);
        }
    }

    internal static void TryClosePipes(System.Diagnostics.Process process)
    {
        try
        {
            process.StandardOutput.Close();
        }
        catch (Exception ex) when (ex is InvalidOperationException or ObjectDisposedException or IOException)
        {
            Console.Error.WriteLine($"[process] stdout force-close skipped: {ex.Message}");
        }

        try
        {
            process.StandardError.Close();
        }
        catch (Exception ex) when (ex is InvalidOperationException or ObjectDisposedException or IOException)
        {
            Console.Error.WriteLine($"[process] stderr force-close skipped: {ex.Message}");
        }
    }

    internal static int SafeExitCode(System.Diagnostics.Process process)
    {
        try
        {
            return process.HasExited ? process.ExitCode : -1;
        }
        catch (InvalidOperationException ex)
        {
            Console.Error.WriteLine($"[process] exit code unavailable: {ex.Message}");
            return -1;
        }
    }

    private static int ParseEnvInt(string name, int fallback)
    {
        string? raw = Environment.GetEnvironmentVariable(name);
        return int.TryParse(raw, out int value) ? value : fallback;
    }
}
