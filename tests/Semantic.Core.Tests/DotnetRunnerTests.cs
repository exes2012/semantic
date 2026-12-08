#pragma warning disable CS1591 // Test fixtures are executable contracts, not public library API.
using System.Diagnostics;
using Xunit;

namespace Semantic.Core.Tests;

public sealed class DotnetRunnerTests
{
    [Fact]
    public void RestoreCarriesTheConfigurationAsAnMsBuildProperty()
    {
        IReadOnlyList<string> arguments =
            WorkspaceHost.BuildDotnetArguments("restore", "Some.sln", "Debug.R27", rebuild: false);

        Assert.Contains("-p:Configuration=Debug.R27", arguments);
        Assert.DoesNotContain("-c", arguments);
    }

    [Fact]
    public void BuildStillUsesTheConfigurationSwitch()
    {
        IReadOnlyList<string> arguments =
            WorkspaceHost.BuildDotnetArguments("build", "Some.sln", "Debug.R27", rebuild: false);

        Assert.Contains("-c", arguments);
        Assert.Contains("Debug.R27", arguments);
        Assert.Contains("-nr:false", arguments);
    }

    [Fact]
    public void RebuildAddsTheRebuildTarget()
    {
        IReadOnlyList<string> arguments =
            WorkspaceHost.BuildDotnetArguments("build", "Some.sln", "Debug", rebuild: true);

        Assert.Contains("-t:Rebuild", arguments);
    }

    [Fact]
    public async Task BoundedProcessRunnerKillsProcessTreeOnTimeout()
    {
        ProcessStartInfo psi = OperatingSystem.IsWindows()
            ? new ProcessStartInfo("cmd.exe", "/C \"echo CS_PARTIAL_TIMEOUT & ping -n 15 127.0.0.1 >nul\"")
            : new ProcessStartInfo("sh", "-c \"echo CS_PARTIAL_TIMEOUT; sleep 15\"");
        psi.RedirectStandardOutput = true;
        psi.RedirectStandardError = true;
        psi.UseShellExecute = false;

        var sw = System.Diagnostics.Stopwatch.StartNew();
        Semantic.Core.Process.BoundedProcessResult res = await Semantic.Core.Process.BoundedProcessRunner
            .RunAsync(psi, TimeSpan.FromMilliseconds(500), TimeSpan.FromMilliseconds(150), CancellationToken.None);
        sw.Stop();

        Assert.True(res.TimedOut, "Expected TimedOut=true");
        Assert.Equal(-1, res.ExitCode);
        Assert.Contains("CS_PARTIAL_TIMEOUT", res.Output, StringComparison.Ordinal);
        // DERIVATION: 500ms timeout + <=500ms kill wait + 150ms grace << 15s child sleep.
        Assert.True(sw.Elapsed < TimeSpan.FromSeconds(5), $"Process timed out too slowly: {sw.Elapsed}");
    }

    [Fact]
    public async Task BoundedProcessRunnerForceClosesHungDescendantPipe()
    {
        ProcessStartInfo psi = OperatingSystem.IsWindows()
            ? new ProcessStartInfo("cmd.exe", "/C \"echo CS_BEFORE_HUNG_PIPE & start /B ping -n 15 127.0.0.1\"")
            : new ProcessStartInfo("sh", "-c \"echo CS_BEFORE_HUNG_PIPE; (sleep 15) &\"");
        psi.RedirectStandardOutput = true;
        psi.RedirectStandardError = true;
        psi.UseShellExecute = false;

        var sw = System.Diagnostics.Stopwatch.StartNew();
        Semantic.Core.Process.BoundedProcessResult res = await Semantic.Core.Process.BoundedProcessRunner
            .RunAsync(psi, TimeSpan.FromSeconds(10), TimeSpan.FromMilliseconds(200), CancellationToken.None);
        sw.Stop();

        Assert.False(res.TimedOut, "Parent process exited quickly; should not time out");
        Assert.Equal(0, res.ExitCode);
        Assert.True(res.PipeForceClosed, "Expected hung descendant pipe to trigger PipeForceClosed=true");
        Assert.Contains("CS_BEFORE_HUNG_PIPE", res.Output, StringComparison.Ordinal);
        // DERIVATION: parent exits immediately + 200ms pipe grace << 14s descendant ping.
        Assert.True(sw.Elapsed < TimeSpan.FromSeconds(5), $"Hung pipe stalled for {sw.Elapsed}");
    }
}

#pragma warning restore CS1591
