using System.ComponentModel;

namespace Semantic.Core.Process;

internal readonly record struct BoundedProcessResult(
    int ExitCode,
    string Output,
    bool TimedOut,
    bool PipeForceClosed);

internal static class BoundedProcessRunner
{
    internal const int DefaultTimeoutSeconds = 300;
    internal const int DefaultPipeGraceMs = 200;
    private const int MaxStreamChars = 8 * 1024 * 1024;

    public static TimeSpan ResolveTimeout(int? explicitSeconds)
    {
        int raw = explicitSeconds ?? ParseEnvInt("SEMANTIC_BUILD_TIMEOUT_SEC", DefaultTimeoutSeconds);
        return TimeSpan.FromSeconds(Math.Clamp(raw, 5, 1800));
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
        using System.Diagnostics.Process process = System.Diagnostics.Process.Start(psi)
            ?? throw new InvalidOperationException($"Could not start process '{psi.FileName}'.");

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
        catch (OperationCanceledException) when (!ct.IsCancellationRequested)
        {
            timedOut = true;
            TryKillProcessTree(process);
            await WaitBrieflyForExitAsync(process).ConfigureAwait(false);
        }

        Task allReaders = Task.WhenAll(stdoutTask, stderrTask);
        TimeSpan grace = timedOut ? TimeSpan.FromMilliseconds(150) : pipeGrace;
        Task finished = await Task.WhenAny(allReaders, Task.Delay(grace, CancellationToken.None))
            .ConfigureAwait(false);
        bool pipeForceClosed = finished != allReaders;

        if (pipeForceClosed)
        {
            TryClosePipes(process);
        }

        int exitCode = timedOut ? -1 : SafeExitCode(process);
        string combined = Snapshot(stdoutBuf, stdoutGate) + Environment.NewLine + Snapshot(stderrBuf, stderrGate);
        return new BoundedProcessResult(exitCode, combined, timedOut, pipeForceClosed);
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

    private static string Snapshot(StringBuilder buffer, object gate)
    {
        lock (gate)
        {
            return buffer.ToString();
        }
    }

    private static void TryKillProcessTree(System.Diagnostics.Process process)
    {
        try
        {
            if (!process.HasExited)
            {
                process.Kill(entireProcessTree: true);
            }
        }
        catch (Exception ex) when (ex is InvalidOperationException or Win32Exception)
        {
            Console.Error.WriteLine($"[process] tree kill skipped: {ex.Message}");
        }
    }

    private static async Task WaitBrieflyForExitAsync(System.Diagnostics.Process process)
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

    private static void TryClosePipes(System.Diagnostics.Process process)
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

    private static int SafeExitCode(System.Diagnostics.Process process)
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
