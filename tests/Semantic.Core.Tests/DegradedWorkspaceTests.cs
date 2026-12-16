#pragma warning disable CS1591 // Test fixtures are executable contracts, not public library API.
using System.Text.Json;
using Xunit;

namespace Semantic.Core.Tests;

public sealed class BrokenDegradedHostFixture : IAsyncLifetime
{
    private string _root = null!;
    internal WorkspaceHost Host { get; private set; } = null!;

    public async Task InitializeAsync()
    {
        _root = await DegradedTestSolutions.CreateBrokenSolutionAsync();
        Host = await WorkspaceHost.LoadAsync(Path.Combine(_root, "Broken.sln"), "Debug", allowAutoRestore: false);
    }

    public Task DisposeAsync()
    {
        Host.Dispose();
        TestSolutionHelpers.TryDeleteDirectory(_root);
        return Task.CompletedTask;
    }
}

public sealed class DegradedWorkspaceTests(BrokenDegradedHostFixture fixture) : IClassFixture<BrokenDegradedHostFixture>
{
    [Fact]
    public async Task HostLoadsInDegradedModeWhenSolutionCannotBeOpened()
    {
        WorkspaceHost host = fixture.Host;
        AgentResult status = await host.WorkspaceAsync(new AgentRequest(Action: "status"));
        using JsonDocument data = JsonDocument.Parse(JsonSerializer.Serialize(status.Data));

        if (!host.Degraded)
            throw new Xunit.Sdk.XunitException(JsonSerializer.Serialize(status.Data) + " | " + string.Join(" | ", host.LoadWarnings));
        Assert.True(data.RootElement.GetProperty("degraded").GetBoolean());
        Assert.Contains(host.LoadWarnings, warning => warning.Contains("degraded", StringComparison.OrdinalIgnoreCase));
    }

    [Fact]
    public async Task DegradedHostServesSearchAndOutline()
    {
        WorkspaceHost host = fixture.Host;
        AgentResult search = await host.SearchAsync(new AgentRequest(Query: "BrokenType", Kind: "text"));
        AgentResult outline = await host.ReadAsync(new AgentRequest(Target: "Broken.cs", View: "outline"));

        Assert.Equal("ok", search.Status);
        Assert.True(search.Degraded);
        Assert.Equal("ok", outline.Status);
        Assert.True(outline.Degraded);
    }

    [Fact]
    public async Task DegradedHostRefusesSemanticRefactoring()
    {
        WorkspaceHost host = fixture.Host;
        AgentResult rename = await host.RefactorAsync(new AgentRequest(Operation: "rename", Target: "M:BrokenType.Run"));

        Assert.Equal("error", rename.Status);
        Assert.True(rename.Degraded);
        Assert.Contains("degraded", rename.Summary, StringComparison.OrdinalIgnoreCase);
    }

    [Theory]
    [InlineData("")]                 // default layout: obj/project.assets.json
    [InlineData("Debug")]            // per-configuration layout
    [InlineData("Debug.R27")]        // multi-version configuration layout
    [InlineData("Debug R27")]        // sanitized configuration name
    public void FindsProjectAssetsFileRegardlessOfIntermediateOutputLayout(string objSubdirectory)
    {
        string root = Path.Combine(Path.GetTempPath(), "semantic-assets", Guid.NewGuid().ToString("N"));
        string objDirectory = Path.Combine(root, "obj", objSubdirectory);
        Directory.CreateDirectory(objDirectory);
        File.WriteAllText(Path.Combine(objDirectory, "project.assets.json"), "{\"libraries\":{}}");
        try
        {
            string? found = WorkspaceHost.FindProjectAssetsFile(root);

            Assert.NotNull(found);
            Assert.Equal(Path.Combine(objDirectory, "project.assets.json"), found);
        }
        finally
        {
            TestSolutionHelpers.TryDeleteDirectory(root);
        }
    }

    [Theory]
    [InlineData(new[] { "Release.R27" }, "Release.R27")]                // only another configuration restored
    [InlineData(new[] { "Release.R27", "Debug.R27" }, null)]          // active configuration restored too
    [InlineData(new[] { "" }, null)]                                  // default layout serves every configuration
    [InlineData(new string[0], null)]                                 // nothing restored: reported elsewhere
    public void ReportsARestoreMadeOnlyForAnotherConfiguration(string[] restored, string? expected)
    {
        string root = Path.Combine(Path.GetTempPath(), "semantic-assets", Guid.NewGuid().ToString("N"));
        Directory.CreateDirectory(Path.Combine(root, "obj"));
        foreach (string folder in restored)
        {
            Directory.CreateDirectory(Path.Combine(root, "obj", folder));
            File.WriteAllText(Path.Combine(root, "obj", folder, "project.assets.json"), "{\"libraries\":{}}");
        }
        try
        {
            Assert.Equal(expected, WorkspaceHost.FindOtherConfigurationRestore(root, "Debug.R27"));
        }
        finally
        {
            TestSolutionHelpers.TryDeleteDirectory(root);
        }
    }

    [Fact]
    public void FindsNoProjectAssetsFileWhenNothingWasRestored()
    {
        string root = Path.Combine(Path.GetTempPath(), "semantic-assets", Guid.NewGuid().ToString("N"));
        Directory.CreateDirectory(Path.Combine(root, "obj"));
        try
        {
            Assert.Null(WorkspaceHost.FindProjectAssetsFile(root));
        }
        finally
        {
            TestSolutionHelpers.TryDeleteDirectory(root);
        }
    }

    [Fact]
    public void FindsTheSameShallowestAssetsFileDeterministicallyWhenPathsTie()
    {
        string root = Path.Combine(Path.GetTempPath(), "semantic-assets", Guid.NewGuid().ToString("N"));
        string first = Path.Combine(root, "obj", "Bravo");
        string second = Path.Combine(root, "obj", "Alpha");
        Directory.CreateDirectory(first);
        Directory.CreateDirectory(second);
        File.WriteAllText(Path.Combine(first, "project.assets.json"), "{\"libraries\":{}}");
        File.WriteAllText(Path.Combine(second, "project.assets.json"), "{\"libraries\":{}}");
        try
        {
            Assert.Equal(Path.Combine(second, "project.assets.json"), WorkspaceHost.FindProjectAssetsFile(root));
        }
        finally
        {
            TestSolutionHelpers.TryDeleteDirectory(root);
        }
    }
}

#pragma warning restore CS1591
