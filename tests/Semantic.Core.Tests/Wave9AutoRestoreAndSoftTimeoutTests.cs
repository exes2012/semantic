#pragma warning disable CS1591 // Test fixtures are executable contracts, not public library API.
using System.Diagnostics;
using System.Text.Json;
using Semantic.Core.Process;
using Xunit;

namespace Semantic.Core.Tests;

public sealed class Wave9AutoRestoreAndSoftTimeoutTests
{
    [Fact]
    public async Task DegradedEditDoesNotClaimCleanCompileInMemory()
    {
        string root = await CreateBrokenUnrestorableSolutionAsync();
        try
        {
            using WorkspaceHost host = await WorkspaceHost.LoadAsync(
                Path.Combine(root, "Broken.sln"), "Debug", allowAutoRestore: false);
            Assert.True(host.Degraded);

            using JsonDocument argsDoc = JsonDocument.Parse(
                "{\"oldText\":\"=> 42;\",\"newText\":\"=> 99;\"}");
            AgentResult edited = await host.RefactorAsync(new AgentRequest(
                Operation: "edit",
                Target: "Broken.cs",
                Mode: "apply",
                Arguments: argsDoc.RootElement.Clone()));

            Assert.Equal("applied", edited.Status);
            Assert.True(edited.Degraded);
            Assert.Contains("verification skipped", edited.Summary, StringComparison.OrdinalIgnoreCase);
            Assert.DoesNotContain("compile without errors", edited.Summary, StringComparison.OrdinalIgnoreCase);

            using JsonDocument data = JsonDocument.Parse(JsonSerializer.Serialize(edited.Data, ToolJson.WireOptions));
            Assert.True(data.RootElement.TryGetProperty("checksSkipped", out JsonElement skipped));
            Assert.Equal(JsonValueKind.Array, skipped.ValueKind);
            Assert.True(skipped.GetArrayLength() >= 1);
        }
        finally
        {
            TryDelete(root);
        }
    }

    [Fact]
    public async Task AutoRestoreNeverTouchesDiskInPreviewAndRestoresOnlyObjOnNormalOpen()
    {
        string root = await CreateRestorableUnrestoredSolutionAsync();
        string slnPath = Path.Combine(root, "FreshWorktree.sln");
        string objDir = Path.Combine(root, "obj");
        string binDir = Path.Combine(root, "bin");
        try
        {
            Assert.False(Directory.Exists(objDir));
            Assert.False(Directory.Exists(binDir));

            // 1. Preview mode (`allowAutoRestore: false`): MUST NOT run dotnet restore (no project.assets.json, no bin/).
            using (WorkspaceHost previewHost = await WorkspaceHost.LoadAsync(slnPath, "Debug", allowAutoRestore: false))
            {
                Assert.True(previewHost.Degraded);
                Assert.True(previewHost.DeferredAutoRestore);
                Assert.Null(previewHost.AutoRestore);
                Assert.False(File.Exists(Path.Combine(objDir, "project.assets.json")),
                    "Preview load must never run dotnet restore (project.assets.json must not exist)");
                Assert.False(HasAnyFiles(binDir), "Preview load must never emit compiled files into bin/");

                // Transitioning to a non-preview call runs deferred auto-restore once and recovers cleanly.
                await previewHost.EnsureAutoRestoredIfDeferredAsync();
                Assert.False(previewHost.Degraded, string.Join(" | ", previewHost.LoadWarnings));
                Assert.False(previewHost.DeferredAutoRestore);
                Assert.NotNull(previewHost.AutoRestore);
                Assert.True(previewHost.AutoRestore!.Succeeded, previewHost.AutoRestore.Summary);
            }

            // Reset obj/ and verify direct normal load (`allowAutoRestore: true`) restores ONLY obj/, recovers, and surfaces in status.
            TryDelete(objDir);
            using WorkspaceHost host = await WorkspaceHost.LoadAsync(slnPath, "Debug", allowAutoRestore: true);
            Assert.False(host.Degraded, string.Join(" | ", host.LoadWarnings));
            Assert.NotNull(host.AutoRestore);
            Assert.True(host.AutoRestore!.Attempted);
            Assert.True(host.AutoRestore.Succeeded, host.AutoRestore.Summary);
            Assert.True(File.Exists(Path.Combine(objDir, "project.assets.json")), "obj/project.assets.json must be created");
            Assert.False(HasAnyFiles(binDir), "Auto-restore must only touch obj/, never emit files into bin/");

            AgentResult status = await host.WorkspaceAsync(new AgentRequest(Action: "status"));
            using JsonDocument statusJson = JsonDocument.Parse(JsonSerializer.Serialize(status.Data, ToolJson.WireOptions));
            Assert.False(statusJson.RootElement.GetProperty("degraded").GetBoolean());
            JsonElement ar = statusJson.RootElement.GetProperty("autoRestore");
            Assert.True(ar.GetProperty("attempted").GetBoolean());
            Assert.True(ar.GetProperty("succeeded").GetBoolean());
        }
        finally
        {
            TryDelete(root);
        }
    }

    [Fact]
    public async Task AutoRestoreSkipsCleanlyWhenSolutionLockIsHeldByParallelBuild()
    {
        string root = await CreateRestorableUnrestoredSolutionAsync();
        string slnPath = Path.Combine(root, "FreshWorktree.sln");
        try
        {
            using IDisposable? heldLock = await SolutionBuildLock.TryAcquireAsync(slnPath, TimeSpan.FromSeconds(1));
            Assert.NotNull(heldLock);

            using WorkspaceHost host = await WorkspaceHost.LoadAsync(slnPath, "Debug", allowAutoRestore: true);
            Assert.True(host.Degraded);
            Assert.NotNull(host.AutoRestore);
            Assert.True(host.AutoRestore!.Attempted);
            Assert.False(host.AutoRestore.Succeeded);
            Assert.Equal("lock_busy", host.AutoRestore.Error);
            Assert.False(File.Exists(Path.Combine(root, "obj", "project.assets.json")),
                "Locked auto-restore must not run dotnet restore");
        }
        finally
        {
            TryDelete(root);
        }
    }

    [Fact]
    public async Task DegradedWorkspaceRecoversAutomaticallyAfterRestoreSucceeds()
    {
        string root = await CreateRestorableUnrestoredSolutionAsync();
        string slnPath = Path.Combine(root, "FreshWorktree.sln");
        try
        {
            using WorkspaceHost host = await WorkspaceHost.LoadAsync(slnPath, "Debug", allowAutoRestore: false);
            Assert.True(host.Degraded);

            AgentResult restore = await host.BuildAsync(new AgentRequest(Action: "restore"));
            Assert.Equal("ok", restore.Status);
            Assert.False(host.Degraded, "Degraded workspace should auto-reload after successful restore");
        }
        finally
        {
            TryDelete(root);
        }
    }

    [Fact]
    public async Task SoftTimeoutReturnsPartialWithoutKillingThenWritesFullArtifactAndDeliversOnce()
    {
        var psi = OperatingSystem.IsWindows()
            ? new ProcessStartInfo("cmd.exe")
            {
                RedirectStandardOutput = true,
                RedirectStandardError = true,
                UseShellExecute = false,
                CreateNoWindow = true,
            }
            : new ProcessStartInfo("sh")
            {
                RedirectStandardOutput = true,
                RedirectStandardError = true,
                UseShellExecute = false,
            };

        if (OperatingSystem.IsWindows())
        {
            psi.ArgumentList.Add("/C");
            psi.ArgumentList.Add("echo CS_PARTIAL_BEFORE & ping -n 2 127.0.0.1 >nul & echo CS_FINAL_AFTER");
        }
        else
        {
            psi.ArgumentList.Add("-c");
            psi.ArgumentList.Add("echo CS_PARTIAL_BEFORE; sleep 1.2; echo CS_FINAL_AFTER");
        }

        SoftBoundedProcessResult soft = await BoundedProcessRunner.RunSoftBoundedAsync(
            psi,
            softTimeout: TimeSpan.FromMilliseconds(350),
            hardTimeout: TimeSpan.FromSeconds(15),
            pipeGrace: TimeSpan.FromMilliseconds(200),
            ownedLease1: null,
            ownedLease2: null,
            ct: CancellationToken.None);

        Assert.True(soft.StillRunning, "Process exceeding soft timeout must continue in background, not be killed");
        Assert.NotNull(soft.Handle);
        Assert.Contains("CS_PARTIAL_BEFORE", soft.PartialOutput ?? string.Empty, StringComparison.Ordinal);
        Assert.DoesNotContain("CS_FINAL_AFTER", soft.PartialOutput ?? string.Empty, StringComparison.Ordinal);

        string partialLog = BackgroundBuildTracker.FormatPartialLog(
            soft.PartialOutput ?? string.Empty, "dotnet demo", soft.ElapsedSeconds, 15);
        (string artifactId, string artifactHandle) = BackgroundBuildTracker.CreateBuildArtifact(partialLog);
        string artifactPath = Path.Combine(BackgroundBuildTracker.ArtifactDirectory(), artifactId + ".log");
        try
        {
            string beforeText = await File.ReadAllTextAsync(artifactPath);
            Assert.Contains("CS_PARTIAL_BEFORE", beforeText, StringComparison.Ordinal);
            Assert.Contains("STILL RUNNING IN BACKGROUND", beforeText, StringComparison.Ordinal);

            var tracker = new BackgroundBuildTracker();
            IDisposable lease = tracker.BeginInFlight();
            _ = Task.Run(async () =>
            {
                using (lease)
                {
                    (BoundedProcessResult finalProc, double dur) = await soft.Handle!.WaitToCompletionAsync();
                    string finalSummary = FormattableString.Invariant($"dotnet demo exited {finalProc.ExitCode} in {dur:F1}s");
                    string fullLog = BackgroundBuildTracker.FormatCompletedLog(finalProc.Output, finalSummary);
                    BackgroundBuildTracker.UpdateBuildArtifactAtomic(artifactId, fullLog);
                    tracker.RecordCompleted(new BackgroundBuildReport(
                        "dotnet demo", artifactHandle, finalProc.ExitCode, finalProc.TimedOut, dur, finalSummary));
                }
            });

            bool finished = await tracker.WaitAllAsync(TimeSpan.FromSeconds(10));
            Assert.True(finished, "Background build should finish within 10s");

            string afterText = await File.ReadAllTextAsync(artifactPath);
            Assert.Contains("CS_FINAL_AFTER", afterText, StringComparison.Ordinal);
            Assert.Contains("FINAL RESULT: dotnet demo exited 0", afterText, StringComparison.Ordinal);

            IReadOnlyList<BackgroundBuildReport> firstDrain = tracker.DrainCompleted();
            Assert.Single(firstDrain);
            Assert.Equal(0, firstDrain[0].ExitCode);
            Assert.False(firstDrain[0].TimedOut);
            Assert.Equal(artifactHandle, firstDrain[0].Artifact);
            Assert.Empty(tracker.DrainCompleted());
        }
        finally
        {
            if (File.Exists(artifactPath)) File.Delete(artifactPath);
        }
    }

    [Fact]
    public async Task FreshWorktreeInheritsManifestRestoresOnFirstLoadAndReportsFailureReasonWhenBroken()
    {
        string repo = Path.Combine(Path.GetTempPath(), "semantic-wave9-wt", Guid.NewGuid().ToString("N"));
        try
        {
            // 1. Main repo with untracked .semantic.json inside src/ and registered git worktree .worktrees/wt.
            string mainSrc = Path.Combine(repo, "src");
            string wtRoot = Path.Combine(repo, ".worktrees", "wt");
            string wtSrc = Path.Combine(wtRoot, "src");
            Directory.CreateDirectory(Path.Combine(repo, ".git", "worktrees", "wt"));
            Directory.CreateDirectory(mainSrc);
            Directory.CreateDirectory(wtSrc);
            await File.WriteAllTextAsync(Path.Combine(wtRoot, ".git"),
                $"gitdir: {Path.Combine(repo, ".git", "worktrees", "wt")}\n");
            await File.WriteAllTextAsync(Path.Combine(mainSrc, ".semantic.json"),
                "{\"configuration\":\"Debug\"}");

            await File.WriteAllTextAsync(Path.Combine(wtSrc, "FreshWt.csproj"),
                "<Project Sdk=\"Microsoft.NET.Sdk\"><PropertyGroup><TargetFramework>net8.0</TargetFramework></PropertyGroup>" +
                "<ItemGroup><PackageReference Include=\"Microsoft.Build.Locator\" Version=\"1.7.8\" /></ItemGroup></Project>");
            await File.WriteAllTextAsync(Path.Combine(wtSrc, "Demo.cs"),
                "namespace FreshWt; public sealed class Demo { public int Value() => 7; }");
            string wtSln = Path.Combine(wtSrc, "FreshWt.sln");
            await File.WriteAllTextAsync(wtSln, """
                Microsoft Visual Studio Solution File, Format Version 12.00
                Project("{FAE04EC0-301F-11D3-BF4B-00C04F79EFBC}") = "FreshWt", "FreshWt.csproj", "{88888888-8888-8888-8888-888888888888}"
                EndProject
                Global
                GlobalSection(SolutionConfigurationPlatforms) = preSolution
                Debug|Any CPU = Debug|Any CPU
                Release|Any CPU = Release|Any CPU
                EndGlobalSection
                GlobalSection(ProjectConfigurationPlatforms) = postSolution
                {88888888-8888-8888-8888-888888888888}.Debug|Any CPU.ActiveCfg = Debug|Any CPU
                {88888888-8888-8888-8888-888888888888}.Debug|Any CPU.Build.0 = Debug|Any CPU
                {88888888-8888-8888-8888-888888888888}.Release|Any CPU.ActiveCfg = Release|Any CPU
                {88888888-8888-8888-8888-888888888888}.Release|Any CPU.Build.0 = Release|Any CPU
                EndGlobalSection
                EndGlobal
                """);

            using (WorkspaceHost wtHost = await WorkspaceHost.LoadAsync(wtSln, configuration: null, allowAutoRestore: true))
            {
                Assert.False(wtHost.Degraded, string.Join(" | ", wtHost.LoadWarnings));
                Assert.Equal("Debug", wtHost.Configuration);
                Assert.Contains("src\\.semantic.json", wtHost.Manifest.Path, StringComparison.OrdinalIgnoreCase);
                Assert.NotNull(wtHost.AutoRestore);
                Assert.True(wtHost.AutoRestore!.Succeeded, wtHost.AutoRestore.Summary);
                Assert.True(File.Exists(Path.Combine(wtSrc, "obj", "project.assets.json")));
            }

            // 2. When restore genuinely fails on first load, degraded messages surface 'degraded: restore failed (<reason>)'.
            string brokenRoot = await CreateBrokenUnrestorableSolutionAsync();
            try
            {
                using WorkspaceHost broken = await WorkspaceHost.LoadAsync(
                    Path.Combine(brokenRoot, "Broken.sln"), "Debug", allowAutoRestore: true);
                Assert.True(broken.Degraded);
                Assert.NotNull(broken.AutoRestore);
                Assert.True(broken.AutoRestore!.Attempted);
                Assert.False(broken.AutoRestore.Succeeded);
                Assert.Contains(broken.LoadWarnings, w => w.StartsWith("degraded: restore failed (", StringComparison.Ordinal));

                AgentResult rename = await broken.RefactorAsync(new AgentRequest(Operation: "rename", Target: "M:BrokenType.Run"));
                Assert.Equal("error", rename.Status);
                Assert.StartsWith("degraded: restore failed (", rename.Summary, StringComparison.Ordinal);

                AgentResult verify = await broken.VerifyAsync(new AgentRequest(View: "semantic"));
                Assert.Equal("error", verify.Status);
                Assert.StartsWith("degraded: restore failed (", verify.Summary, StringComparison.Ordinal);

                AgentResult status = await broken.WorkspaceAsync(new AgentRequest(Action: "status"));
                Assert.StartsWith("degraded: restore failed (", status.Summary, StringComparison.Ordinal);
            }
            finally
            {
                TryDelete(brokenRoot);
            }
        }
        finally
        {
            TryDelete(repo);
        }
    }

    private static async Task<string> CreateBrokenUnrestorableSolutionAsync()
    {
        string root = Path.Combine(Path.GetTempPath(), "semantic-wave9-broken", Guid.NewGuid().ToString("N"));
        Directory.CreateDirectory(root);
        await File.WriteAllTextAsync(Path.Combine(root, "Broken.csproj"),
            "<Project Sdk=\"Microsoft.NET.Sdk\"><PropertyGroup><TargetFramework>net8.0</TargetFramework><RestoreIgnoreFailedSources>true</RestoreIgnoreFailedSources></PropertyGroup>" +
            "<ItemGroup><PackageReference Include=\"Package.That.Does.Not.Exist.For.Mcp.Tests\" Version=\"99.99.99\" /></ItemGroup></Project>");
        await File.WriteAllTextAsync(Path.Combine(root, "Broken.cs"),
            "namespace Broken; public sealed class BrokenType { public int Run() => 42; }");
        await File.WriteAllTextAsync(Path.Combine(root, "Broken.sln"),
            "Microsoft Visual Studio Solution File, Format Version 12.00\r\n" +
            "# Visual Studio Version 17\r\n" +
            "Project(\"{FAE04EC0-301F-11D3-BF4B-00C04F79EFBC}\") = \"Broken\", \"Broken.csproj\", \"{22222222-2222-2222-2222-222222222222}\"\r\n" +
            "EndProject\r\nGlobal\r\n" +
            "GlobalSection(SolutionConfigurationPlatforms) = preSolution\r\n" +
            "Debug|Any CPU = Debug|Any CPU\r\nEndGlobalSection\r\n" +
            "GlobalSection(ProjectConfigurationPlatforms) = postSolution\r\n" +
            "{22222222-2222-2222-2222-222222222222}.Debug|Any CPU.ActiveCfg = Debug|Any CPU\r\n" +
            "{22222222-2222-2222-2222-222222222222}.Debug|Any CPU.Build.0 = Debug|Any CPU\r\n" +
            "EndGlobalSection\r\nEndGlobal\r\n");
        return root;
    }

    private static async Task<string> CreateRestorableUnrestoredSolutionAsync()
    {
        string root = Path.Combine(Path.GetTempPath(), "semantic-wave9-fresh", Guid.NewGuid().ToString("N"));
        Directory.CreateDirectory(root);
        // Uses Microsoft.Build.Locator 1.7.8 which is already in the local NuGet cache from building Semantic.Core.
        await File.WriteAllTextAsync(Path.Combine(root, "FreshWorktree.csproj"),
            "<Project Sdk=\"Microsoft.NET.Sdk\"><PropertyGroup><TargetFramework>net8.0</TargetFramework></PropertyGroup>" +
            "<ItemGroup><PackageReference Include=\"Microsoft.Build.Locator\" Version=\"1.7.8\" /></ItemGroup></Project>");
        await File.WriteAllTextAsync(Path.Combine(root, "Demo.cs"),
            "namespace FreshWorktree; public sealed class Demo { public int Value() => 7; }");
        await File.WriteAllTextAsync(Path.Combine(root, "FreshWorktree.sln"),
            "Microsoft Visual Studio Solution File, Format Version 12.00\r\n" +
            "# Visual Studio Version 17\r\n" +
            "Project(\"{FAE04EC0-301F-11D3-BF4B-00C04F79EFBC}\") = \"FreshWorktree\", \"FreshWorktree.csproj\", \"{77777777-7777-7777-7777-777777777777}\"\r\n" +
            "EndProject\r\nGlobal\r\n" +
            "GlobalSection(SolutionConfigurationPlatforms) = preSolution\r\n" +
            "Debug|Any CPU = Debug|Any CPU\r\nEndGlobalSection\r\n" +
            "GlobalSection(ProjectConfigurationPlatforms) = postSolution\r\n" +
            "{77777777-7777-7777-7777-777777777777}.Debug|Any CPU.ActiveCfg = Debug|Any CPU\r\n" +
            "{77777777-7777-7777-7777-777777777777}.Debug|Any CPU.Build.0 = Debug|Any CPU\r\n" +
            "EndGlobalSection\r\nEndGlobal\r\n");
        return root;
    }

    private static bool HasAnyFiles(string dir) =>
        Directory.Exists(dir) && Directory.EnumerateFiles(dir, "*", SearchOption.AllDirectories).Any();

    private static void TryDelete(string path)
    {
        try { Directory.Delete(path, recursive: true); }
        catch (IOException) { }
        catch (UnauthorizedAccessException) { }
    }
}

#pragma warning restore CS1591
