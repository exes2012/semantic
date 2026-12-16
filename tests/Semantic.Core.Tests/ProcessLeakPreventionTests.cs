#pragma warning disable CS1591 // Test fixtures are executable contracts, not public library API.
using System.Diagnostics;
using System.Globalization;
using Semantic.Core.Process;
using Xunit;

namespace Semantic.Core.Tests;

internal static class ProcessLeakTestHarness
{
    internal static ProcessStartInfo CreateTrackedSleepTreeStartInfo(string pidFilePath)
    {
        if (OperatingSystem.IsWindows())
        {
            var psi = new ProcessStartInfo("powershell.exe")
            {
                RedirectStandardOutput = true,
                RedirectStandardError = true,
                RedirectStandardInput = true,
                UseShellExecute = false,
                CreateNoWindow = true,
            };
            psi.ArgumentList.Add("-NoProfile");
            psi.ArgumentList.Add("-NonInteractive");
            psi.ArgumentList.Add("-Command");
            // Spawn a descendant ping process and publish both PIDs so tests assert tree-kill directly.
            psi.ArgumentList.Add(
                $"$c = Start-Process -FilePath ping -ArgumentList '-n','30','127.0.0.1' -PassThru -WindowStyle Hidden; " +
                $"Set-Content -Path '{pidFilePath.Replace("'", "''", StringComparison.Ordinal)}' -Value ($PID.ToString() + ',' + $c.Id); " +
                "Write-Output 'CHILD_TREE_READY'; " +
                "Start-Sleep -Seconds 30");
            return psi;
        }

        var unixPsi = new ProcessStartInfo("sh")
        {
            RedirectStandardOutput = true,
            RedirectStandardError = true,
            RedirectStandardInput = true,
            UseShellExecute = false,
        };
        unixPsi.ArgumentList.Add("-c");
        unixPsi.ArgumentList.Add(
            $"sleep 30 & child=$!; printf '%s,%s\\n' \"$$\" \"$child\" > '{pidFilePath}'; echo CHILD_TREE_READY; wait");
        return unixPsi;
    }

    internal static async Task<int[]> WaitForPublishedPidsAsync(string pidFilePath, int timeoutSeconds = 12)
    {
        var deadline = Stopwatch.StartNew();
        while (deadline.Elapsed < TimeSpan.FromSeconds(timeoutSeconds))
        {
            if (File.Exists(pidFilePath))
            {
                try
                {
                    string raw = (await File.ReadAllTextAsync(pidFilePath)).Trim();
                    if (!string.IsNullOrEmpty(raw))
                    {
                        int[] pids = raw.Split(',', StringSplitOptions.RemoveEmptyEntries | StringSplitOptions.TrimEntries)
                            .Select(s => int.Parse(s, CultureInfo.InvariantCulture))
                            .ToArray();
                        if (pids.Length == 2 && pids.All(DaemonStartup.IsAlive))
                            return pids;
                    }
                }
                catch (IOException)
                {
                    // File may still be flushing on creation.
                }
            }
            await Task.Delay(25);
        }
        throw new TimeoutException($"Child process did not publish PIDs to '{pidFilePath}' within {timeoutSeconds}s.");
    }

    internal static async Task WaitUntilAllDeadAsync(int[] pids, string context)
    {
        var deadline = Stopwatch.StartNew();
        while (deadline.Elapsed < TimeSpan.FromSeconds(5))
        {
            if (pids.All(pid => !DaemonStartup.IsAlive(pid)))
                return;
            await Task.Delay(25);
        }
        int[] survivors = pids.Where(DaemonStartup.IsAlive).ToArray();
        Assert.Fail($"{context}: expected process tree to be killed, surviving PIDs: {string.Join(", ", survivors)}");
    }

    internal static void CleanupTestArtifacts(int[]? pids, string pidFilePath)
    {
        if (pids is not null)
        {
            foreach (int pid in pids)
            {
                try
                {
                    using System.Diagnostics.Process proc = System.Diagnostics.Process.GetProcessById(pid);
                    if (!proc.HasExited)
                        proc.Kill(entireProcessTree: true);
                }
                catch (Exception ex) when (ex is ArgumentException or InvalidOperationException)
                {
                    Trace.TraceWarning($"Ignoring already-exited PID {pid}: {ex.Message}");
                }
            }
        }
        TestSolutionHelpers.TryDeleteFile(pidFilePath);
    }
}

public sealed class ProcessLeakPreventionTests
{
    [Fact]
    public async Task BoundedProcessRunnerRunAsyncExternalCancelKillsChildProcessTree()
    {
        string pidFile = Path.Combine(Path.GetTempPath(), $"semantic-cancel-run-{Guid.NewGuid():N}.pids");
        int[]? pids = null;
        try
        {
            using var cts = new CancellationTokenSource();
            ProcessStartInfo psi = ProcessLeakTestHarness.CreateTrackedSleepTreeStartInfo(pidFile);
            Task<BoundedProcessResult> runTask = BoundedProcessRunner.RunAsync(
                psi, TimeSpan.FromSeconds(30), TimeSpan.FromMilliseconds(150), cts.Token);

            pids = await ProcessLeakTestHarness.WaitForPublishedPidsAsync(pidFile);
            await cts.CancelAsync();

            await Assert.ThrowsAnyAsync<OperationCanceledException>(() => runTask);
            await ProcessLeakTestHarness.WaitUntilAllDeadAsync(pids, "RunAsync external cancel");
        }
        finally
        {
            ProcessLeakTestHarness.CleanupTestArtifacts(pids, pidFile);
        }
    }
}

public sealed class ProcessLeakSoftBoundedCancelTests
{
    [Fact]
    public async Task BoundedProcessRunnerRunSoftBoundedAsyncExternalCancelKillsChildProcessTree()
    {
        string pidFile = Path.Combine(Path.GetTempPath(), $"semantic-cancel-soft-{Guid.NewGuid():N}.pids");
        int[]? pids = null;
        try
        {
            using var cts = new CancellationTokenSource();
            ProcessStartInfo psi = ProcessLeakTestHarness.CreateTrackedSleepTreeStartInfo(pidFile);
            Task<SoftBoundedProcessResult> runTask = BoundedProcessRunner.RunSoftBoundedAsync(
                psi,
                softTimeout: TimeSpan.FromSeconds(15),
                hardTimeout: TimeSpan.FromSeconds(30),
                pipeGrace: TimeSpan.FromMilliseconds(150),
                ownedLease1: null,
                ownedLease2: null,
                ct: cts.Token);

            pids = await ProcessLeakTestHarness.WaitForPublishedPidsAsync(pidFile);
            await cts.CancelAsync();

            await Assert.ThrowsAnyAsync<OperationCanceledException>(() => runTask);
            await ProcessLeakTestHarness.WaitUntilAllDeadAsync(pids, "RunSoftBoundedAsync external cancel");
        }
        finally
        {
            ProcessLeakTestHarness.CleanupTestArtifacts(pids, pidFile);
        }
    }
}

public sealed class ProcessLeakBackgroundTrackerDisposeTests
{
    [Fact]
    public async Task BackgroundBuildTrackerDisposeKillsActiveBackgroundProcessTree()
    {
        string pidFile = Path.Combine(Path.GetTempPath(), $"semantic-dispose-bg-{Guid.NewGuid():N}.pids");
        int[]? pids = null;
        try
        {
            ProcessStartInfo psi = ProcessLeakTestHarness.CreateTrackedSleepTreeStartInfo(pidFile);
            Task<SoftBoundedProcessResult> softTask = BoundedProcessRunner.RunSoftBoundedAsync(
                psi,
                softTimeout: TimeSpan.FromMilliseconds(600),
                hardTimeout: TimeSpan.FromSeconds(30),
                pipeGrace: TimeSpan.FromMilliseconds(150),
                ownedLease1: null,
                ownedLease2: null,
                ct: CancellationToken.None);

            pids = await ProcessLeakTestHarness.WaitForPublishedPidsAsync(pidFile);
            SoftBoundedProcessResult soft = await softTask;
            Assert.True(soft.StillRunning, "Child should hand off to background handle after soft timeout.");
            Assert.NotNull(soft.Handle);

            using var tracker = new BackgroundBuildTracker();
            BackgroundBuildTracker.ActiveBuildRegistration reg = tracker.RegisterActive(soft.Handle!);
            Task bgTask = Task.Run(async () =>
            {
                using (reg)
                {
                    await soft.Handle!.WaitToCompletionAsync();
                }
            });
            reg.AttachTask(bgTask);

            Assert.Equal(1, tracker.InFlightCount);
            tracker.Dispose();

            await ProcessLeakTestHarness.WaitUntilAllDeadAsync(pids, "BackgroundBuildTracker.Dispose");
            await bgTask.WaitAsync(TimeSpan.FromSeconds(3));
            Assert.Equal(0, tracker.InFlightCount);
        }
        finally
        {
            ProcessLeakTestHarness.CleanupTestArtifacts(pids, pidFile);
        }
    }
}

public sealed class ProcessLeakWorkspaceHostDisposeTests
{
    [Fact]
    public async Task WorkspaceHostDisposeKillsRunningBuildStartedViaActionStart()
    {
        string root = Path.Combine(Path.GetTempPath(), $"semantic-dispose-builds-{Guid.NewGuid():N}");
        Directory.CreateDirectory(root);
        string pidFile = Path.Combine(root, "build.pids");
        string scriptPath = Path.Combine(root, "hold.ps1");
        int[]? pids = null;
        try
        {
            await TestSolutionHelpers.WriteOfflineClearNuGetConfigAsync(root);
            if (OperatingSystem.IsWindows())
            {
                await File.WriteAllTextAsync(scriptPath, $"""
                    $c = Start-Process -FilePath ping -ArgumentList '-n','30','127.0.0.1' -PassThru -WindowStyle Hidden
                    Set-Content -Path '{pidFile.Replace("'", "''", StringComparison.Ordinal)}' -Value ($PID.ToString() + ',' + $c.Id)
                    Start-Sleep -Seconds 30
                    """);
            }
            else
            {
                await File.WriteAllTextAsync(scriptPath, $"""
                    sleep 30 &
                    child=$!
                    printf '%s,%s\n' "$$" "$child" > '{pidFile}'
                    wait
                    """);
            }

            string execCmd = OperatingSystem.IsWindows()
                ? $"powershell -NoProfile -NonInteractive -ExecutionPolicy Bypass -File &quot;{scriptPath}&quot;"
                : $"sh &quot;{scriptPath}&quot;";
            string coreLibPath = typeof(object).Assembly.Location;
            await File.WriteAllTextAsync(Path.Combine(root, "Hold.csproj"), $"""
                <Project Sdk="Microsoft.NET.Sdk">
                  <PropertyGroup>
                    <TargetFramework>net8.0</TargetFramework>
                    <DisableImplicitFrameworkReferences>true</DisableImplicitFrameworkReferences>
                  </PropertyGroup>
                  <ItemGroup>
                    <Reference Include="System.Private.CoreLib"><HintPath>{coreLibPath}</HintPath></Reference>
                  </ItemGroup>
                  <Target Name="HoldBuild" BeforeTargets="CoreCompile" Condition="'$(DesignTimeBuild)' != 'true'">
                    <Exec Command="{execCmd}" />
                  </Target>
                </Project>
                """);
            await File.WriteAllTextAsync(Path.Combine(root, "Hold.cs"), "namespace Hold; public sealed class Marker { }\n");
            string slnPath = Path.Combine(root, "Hold.sln");
            await File.WriteAllTextAsync(slnPath, """
                Microsoft Visual Studio Solution File, Format Version 12.00
                # Visual Studio Version 17
                Project("{FAE04EC0-301F-11D3-BF4B-00C04F79EFBC}") = "Hold", "Hold.csproj", "{22222222-2222-2222-2222-222222222222}"
                EndProject
                Global
                GlobalSection(SolutionConfigurationPlatforms) = preSolution
                Debug|Any CPU = Debug|Any CPU
                EndGlobalSection
                GlobalSection(ProjectConfigurationPlatforms) = postSolution
                {22222222-2222-2222-2222-222222222222}.Debug|Any CPU.ActiveCfg = Debug|Any CPU
                {22222222-2222-2222-2222-222222222222}.Debug|Any CPU.Build.0 = Debug|Any CPU
                EndGlobalSection
                EndGlobal
                """);

            using WorkspaceHost host = await WorkspaceHost.LoadAsync(slnPath, "Debug", allowAutoRestore: false);
            AgentResult started = await host.BuildAsync(new AgentRequest(Action: "start"));
            Assert.Equal("ok", started.Status);

            pids = await ProcessLeakTestHarness.WaitForPublishedPidsAsync(pidFile, timeoutSeconds: 15);
            Assert.True(host.HasActiveBuilds);

            host.Dispose();

            await ProcessLeakTestHarness.WaitUntilAllDeadAsync(pids, "WorkspaceHost.Dispose (_builds)");
            Assert.False(host.HasActiveBuilds);
        }
        finally
        {
            ProcessLeakTestHarness.CleanupTestArtifacts(pids, pidFile);
            TestSolutionHelpers.TryDeleteDirectory(root);
        }
    }
}

#pragma warning restore CS1591
