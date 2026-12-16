#pragma warning disable CS1591 // Test fixtures are executable contracts, not public library API.
using System.Text.Json;
using Semantic.Core.Process;
using Xunit;

namespace Semantic.Core.Tests;

public sealed class Wave9DegradedEditTests
{
    [Fact]
    public async Task DegradedEditDoesNotClaimCleanCompileInMemory()
    {
        string root = await Wave9Fixtures.CreateBrokenUnrestorableSolutionAsync();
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
            TestSolutionHelpers.TryDeleteDirectory(root);
        }
    }
}

public sealed class Wave9AutoRestoreAndSoftTimeoutTests
{
    [Fact]
    public async Task AutoRestoreNeverTouchesDiskInPreviewAndRestoresOnlyObjOnNormalOpen()
    {
        string root = await Wave9Fixtures.CreateRestorableUnrestoredSolutionAsync();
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
            TestSolutionHelpers.TryDeleteDirectory(objDir);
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
            TestSolutionHelpers.TryDeleteDirectory(root);
        }
    }

    private static bool HasAnyFiles(string dir) =>
        Directory.Exists(dir) && Directory.EnumerateFiles(dir, "*", SearchOption.AllDirectories).Any();
}

public sealed class Wave9AutoRestoreLockTests
{
    [Fact]
    public async Task AutoRestoreSkipsCleanlyWhenSolutionLockIsHeldByParallelBuild()
    {
        string root = await Wave9Fixtures.CreateRestorableUnrestoredSolutionAsync();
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
            TestSolutionHelpers.TryDeleteDirectory(root);
        }
    }
}

public sealed class Wave9DegradedRecoverTests
{
    [Fact]
    public async Task DegradedWorkspaceRecoversAutomaticallyAfterRestoreSucceeds()
    {
        string root = await Wave9Fixtures.CreateRestorableUnrestoredSolutionAsync();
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
            TestSolutionHelpers.TryDeleteDirectory(root);
        }
    }
}

#pragma warning restore CS1591
