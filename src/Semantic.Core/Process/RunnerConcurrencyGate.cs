namespace Semantic.Core.Process;

/// <summary>
/// Cross-process throttle for heavyweight external runners (spec §7.4): at most
/// <see cref="MaxConcurrent"/> <c>dotnet restore/build/test</c> processes run at the same time,
/// no matter how many parallel subagents ask for one. The semaphore is named, so sibling daemons
/// and candidate builds share the same budget.
/// </summary>
public static class RunnerConcurrencyGate
{
    /// <summary>Maximum simultaneously running external runner processes.</summary>
    public const int MaxConcurrent = 2;

    private const string SemaphoreName = "semantic-runner-gate-v1";

    private static readonly Semaphore _gate = new(MaxConcurrent, MaxConcurrent, SemaphoreName);

    /// <summary>Waits for a runner slot. Dispose the returned lease to release it.</summary>
    /// <param name="ct">Cancellation token observed while waiting.</param>
    public static async Task<IDisposable> AcquireAsync(CancellationToken ct = default)
    {
        await Task.Run(() => _gate.WaitOne(), ct).ConfigureAwait(false);
        return new Lease();
    }

    private sealed class Lease : IDisposable
    {
        private int _released;

        public void Dispose()
        {
            if (Interlocked.Exchange(ref _released, 1) == 0) _gate.Release();
        }
    }
}
