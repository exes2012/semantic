#pragma warning disable CS1591 // Test fixtures are executable contracts, not public library API.
using Xunit;

namespace Semantic.Core.Tests;

public sealed class DaemonStartupTests
{
    private static string UniqueSolution() =>
        Path.Combine(Path.GetTempPath(), "semantic-startup-test", Guid.NewGuid().ToString("N") + ".sln");

    [Fact]
    public void ALiveLoadingProcessIsReportedSoNoSecondDaemonIsSpawned()
    {
        var sln = UniqueSolution();
        DaemonStartup.MarkLoading(sln, Environment.ProcessId);
        try
        {
            Assert.Equal(Environment.ProcessId, DaemonStartup.TryGetLoadingPid(sln));
        }
        finally
        {
            DaemonStartup.ClearLoading(sln, Environment.ProcessId);
        }

        Assert.Null(DaemonStartup.TryGetLoadingPid(sln));
    }

    [Fact]
    public void AMarkerOfAnExitedProcessIsDiscarded()
    {
        var sln = UniqueSolution();
        DaemonStartup.MarkLoading(sln, int.MaxValue);

        Assert.Null(DaemonStartup.TryGetLoadingPid(sln));
        Assert.Null(DaemonStartup.TryGetLoadingPid(sln));
    }

    [Fact]
    public void ClearingWithAnotherPidKeepsTheOwnersMarker()
    {
        var sln = UniqueSolution();
        DaemonStartup.MarkLoading(sln, Environment.ProcessId);
        try
        {
            DaemonStartup.ClearLoading(sln, Environment.ProcessId + 1);
            Assert.Equal(Environment.ProcessId, DaemonStartup.TryGetLoadingPid(sln));
        }
        finally
        {
            DaemonStartup.ClearLoading(sln, Environment.ProcessId);
        }
    }
}
