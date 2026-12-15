#pragma warning disable CS1591 // Test fixtures are executable contracts, not public library API.
using System.Text.Json;
using Xunit;

namespace Semantic.Core.Tests;

public sealed class DegradedWorkspaceTests
{
    [Fact]
    public async Task HostLoadsInDegradedModeWhenSolutionCannotBeOpened()
    {
        string root = await CreateBrokenSolutionAsync();
        try
        {
            using WorkspaceHost host = await WorkspaceHost.LoadAsync(Path.Combine(root, "Broken.sln"), "Debug");
            AgentResult status = await host.WorkspaceAsync(new AgentRequest(Action: "status"));
            using JsonDocument data = JsonDocument.Parse(JsonSerializer.Serialize(status.Data));

            if (!host.Degraded)
                throw new Xunit.Sdk.XunitException(JsonSerializer.Serialize(status.Data) + " | " + string.Join(" | ", host.LoadWarnings));
            Assert.True(data.RootElement.GetProperty("degraded").GetBoolean());
            Assert.Contains(host.LoadWarnings, warning => warning.Contains("degraded", StringComparison.OrdinalIgnoreCase));
        }
        finally
        {
            TryDelete(root);
        }
    }

    [Fact]
    public async Task DegradedHostServesSearchAndOutline()
    {
        string root = await CreateBrokenSolutionAsync();
        try
        {
            using WorkspaceHost host = await WorkspaceHost.LoadAsync(Path.Combine(root, "Broken.sln"), "Debug");
            AgentResult search = await host.SearchAsync(new AgentRequest(Query: "BrokenType", Kind: "text"));
            AgentResult outline = await host.ReadAsync(new AgentRequest(Target: "Broken.cs", View: "outline"));

            Assert.Equal("ok", search.Status);
            Assert.True(search.Degraded);
            Assert.Equal("ok", outline.Status);
            Assert.True(outline.Degraded);
        }
        finally
        {
            TryDelete(root);
        }
    }

    [Fact]
    public async Task UnresolvedTestPackageDoesNotDegradeAUsableProductionSolution()
    {
        string root = await CreateProductionWithBrokenTestAsync();
        try
        {
            using WorkspaceHost host = await WorkspaceHost.LoadAsync(Path.Combine(root, "Mixed.sln"), "Debug");

            Assert.False(host.Degraded, string.Join(" | ", host.LoadWarnings));
            AgentResult status = await host.WorkspaceAsync(new AgentRequest(Action: "status"));
            Assert.False(status.Degraded);
        }
        finally
        {
            TryDelete(root);
        }
    }

    [Fact]
    public async Task OneUnrestoredProjectDoesNotDegradeTheRestOfTheSolution()
    {
        string root = await CreateMixedRestoreStateAsync();
        try
        {
            using WorkspaceHost host = await WorkspaceHost.LoadAsync(Path.Combine(root, "Partial.sln"), "Debug");

            Assert.False(host.Degraded, string.Join(" | ", host.LoadWarnings));
            Assert.Contains(host.LoadWarnings,
                warning => warning.Contains("Feature", StringComparison.Ordinal));

            AgentResult status = await host.WorkspaceAsync(new AgentRequest(Action: "status"));
            using JsonDocument data = JsonDocument.Parse(JsonSerializer.Serialize(status.Data));
            JsonElement unresolved = data.RootElement.GetProperty("unresolvedProjects");

            Assert.Equal(JsonValueKind.Array, unresolved.ValueKind);
            Assert.Contains(unresolved.EnumerateArray(),
                item => item.GetString()?.Contains("Feature", StringComparison.Ordinal) == true);
        }
        finally
        {
            TryDelete(root);
        }
    }

    [Fact]
    public async Task DegradedHostRefusesSemanticRefactoring()
    {
        string root = await CreateBrokenSolutionAsync();
        try
        {
            using WorkspaceHost host = await WorkspaceHost.LoadAsync(Path.Combine(root, "Broken.sln"), "Debug");
            AgentResult rename = await host.RefactorAsync(new AgentRequest(Operation: "rename", Target: "M:BrokenType.Run"));

            Assert.Equal("error", rename.Status);
            Assert.True(rename.Degraded);
            Assert.Contains("degraded", rename.Summary, StringComparison.OrdinalIgnoreCase);
        }
        finally
        {
            TryDelete(root);
        }
    }

    [Fact]
    public async Task DegradedHostAllowsTextScopedEditWithEmptyEditsArrayAndInferredOperation()
    {
        string root = await CreateBrokenSolutionAsync();
        try
        {
            using WorkspaceHost host = await WorkspaceHost.LoadAsync(Path.Combine(root, "Broken.sln"), "Debug");
            Assert.True(host.Degraded);

            // Empty `edits: []` alongside `oldText`/`newText` and omitted operation must fall through to edit.
            using JsonDocument argsDoc = JsonDocument.Parse(
                "{\"edits\":[],\"oldText\":\"=> 42;\",\"newText\":\"=> 99;\"}");
            AgentResult edited = await host.RefactorAsync(new AgentRequest(
                Operation: null,
                Target: "Broken.cs",
                Mode: "apply",
                Arguments: argsDoc.RootElement.Clone()));

            Assert.Equal("applied", edited.Status);
            Assert.True(edited.Degraded);
            string onDisk = await File.ReadAllTextAsync(Path.Combine(root, "Broken.cs"));
            Assert.Contains("=> 99;", onDisk, StringComparison.Ordinal);
            Assert.DoesNotContain("=> 42;", onDisk, StringComparison.Ordinal);
        }
        finally
        {
            TryDelete(root);
        }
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
            TryDelete(root);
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
            TryDelete(root);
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
            TryDelete(root);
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
            TryDelete(root);
        }
    }

    [Fact]
    public async Task ReloadRefreshesUnresolvedProjectsAfterRestoreOutputAppears()
    {
        string root = await CreateMixedRestoreStateAsync();
        try
        {
            using WorkspaceHost host = await WorkspaceHost.LoadAsync(Path.Combine(root, "Partial.sln"), "Debug");
            Assert.Contains(host.UnresolvedProjects,
                project => project.Contains("Feature", StringComparison.Ordinal));

            string featureObj = Path.Combine(root, "Feature", "obj");
            Directory.CreateDirectory(featureObj);
            await File.WriteAllTextAsync(Path.Combine(featureObj, "project.assets.json"),
                "{\"version\":3,\"libraries\":{}}");

            await host.ReloadSolutionAsync("Debug");

            Assert.Empty(host.UnresolvedProjects);
            AgentResult status = await host.WorkspaceAsync(new AgentRequest(Action: "status"));
            using JsonDocument data = JsonDocument.Parse(JsonSerializer.Serialize(status.Data));
            Assert.Empty(data.RootElement.GetProperty("unresolvedProjects").EnumerateArray());
        }
        finally
        {
            TryDelete(root);
        }
    }

    private static async Task<string> CreateBrokenSolutionAsync()
    {
        string root = Path.Combine(Path.GetTempPath(), "semantic-degraded", Guid.NewGuid().ToString("N"));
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

    private static async Task<string> CreateProductionWithBrokenTestAsync()
    {
        string root = Path.Combine(Path.GetTempPath(), "semantic-production", Guid.NewGuid().ToString("N"));
        Directory.CreateDirectory(Path.Combine(root, "tests"));
        await File.WriteAllTextAsync(Path.Combine(root, "Production.csproj"),
            "<Project Sdk=\"Microsoft.NET.Sdk\"><PropertyGroup><TargetFramework>net8.0</TargetFramework></PropertyGroup></Project>");
        await File.WriteAllTextAsync(Path.Combine(root, "Production.cs"),
            "namespace Production; public sealed class ProductionType { public int Run() => 42; }");
        await File.WriteAllTextAsync(Path.Combine(root, "tests", "Production.Tests.csproj"),
            "<Project Sdk=\"Microsoft.NET.Sdk\"><PropertyGroup><TargetFramework>net8.0</TargetFramework></PropertyGroup>" +
            "<ItemGroup><PackageReference Include=\"Package.That.Does.Not.Exist.For.Mcp.Tests\" Version=\"99.99.99\" /></ItemGroup></Project>");
        await File.WriteAllTextAsync(Path.Combine(root, "tests", "ProductionTests.cs"),
            "namespace Production.Tests; public sealed class ProductionTests { }");
        await File.WriteAllTextAsync(Path.Combine(root, "Mixed.sln"),
            "Microsoft Visual Studio Solution File, Format Version 12.00\r\n" +
            "# Visual Studio Version 17\r\n" +
            "Project(\"{FAE04EC0-301F-11D3-BF4B-00C04F79EFBC}\") = \"Production\", \"Production.csproj\", \"{33333333-3333-3333-3333-333333333333}\"\r\n" +
            "EndProject\r\n" +
            "Project(\"{FAE04EC0-301F-11D3-BF4B-00C04F79EFBC}\") = \"Production.Tests\", \"tests\\Production.Tests.csproj\", \"{44444444-4444-4444-4444-444444444444}\"\r\n" +
            "EndProject\r\nGlobal\r\n" +
            "GlobalSection(SolutionConfigurationPlatforms) = preSolution\r\nDebug|Any CPU = Debug|Any CPU\r\nEndGlobalSection\r\n" +
            "GlobalSection(ProjectConfigurationPlatforms) = postSolution\r\n" +
            "{33333333-3333-3333-3333-333333333333}.Debug|Any CPU.ActiveCfg = Debug|Any CPU\r\n" +
            "{33333333-3333-3333-3333-333333333333}.Debug|Any CPU.Build.0 = Debug|Any CPU\r\n" +
            "{44444444-4444-4444-4444-444444444444}.Debug|Any CPU.ActiveCfg = Debug|Any CPU\r\n" +
            "{44444444-4444-4444-4444-444444444444}.Debug|Any CPU.Build.0 = Debug|Any CPU\r\n" +
            "EndGlobalSection\r\nEndGlobal\r\n");
        return root;
    }

    private static async Task<string> CreateMixedRestoreStateAsync()
    {
        string root = Path.Combine(Path.GetTempPath(), "semantic-partial", Guid.NewGuid().ToString("N"));
        string coreDirectory = Path.Combine(root, "Core");
        string featureDirectory = Path.Combine(root, "Feature");
        Directory.CreateDirectory(coreDirectory);
        Directory.CreateDirectory(featureDirectory);
        await File.WriteAllTextAsync(Path.Combine(coreDirectory, "Core.csproj"),
            "<Project Sdk=\"Microsoft.NET.Sdk\"><PropertyGroup><TargetFramework>net8.0</TargetFramework>" +
            "</PropertyGroup><ItemGroup><PackageReference Include=\"Package.That.Does.Not.Exist.For.Mcp.Tests\" " +
            "Version=\"1.0.0\" /></ItemGroup></Project>");
        Directory.CreateDirectory(Path.Combine(coreDirectory, "obj"));
        await File.WriteAllTextAsync(Path.Combine(coreDirectory, "obj", "project.assets.json"),
            "{\"version\":3,\"libraries\":{\"Package.That.Does.Not.Exist.For.Mcp.Tests/1.0.0\":{}}}");
        await File.WriteAllTextAsync(Path.Combine(coreDirectory, "Core.cs"),
            "namespace Core; public sealed class CoreType { public int Run() => 1; }");
        await File.WriteAllTextAsync(Path.Combine(featureDirectory, "Feature.csproj"),
            "<Project Sdk=\"Microsoft.NET.Sdk\"><PropertyGroup><TargetFramework>net8.0</TargetFramework>" +
            "<RestoreIgnoreFailedSources>true</RestoreIgnoreFailedSources></PropertyGroup>" +
            "<ItemGroup><PackageReference Include=\"Package.That.Does.Not.Exist.For.Mcp.Tests\" " +
            "Version=\"99.99.99\" /></ItemGroup></Project>");
        await File.WriteAllTextAsync(Path.Combine(featureDirectory, "Feature.cs"),
            "namespace Feature; public sealed class FeatureType { public int Run() => 2; }");
        await File.WriteAllTextAsync(Path.Combine(root, "Partial.sln"),
            "Microsoft Visual Studio Solution File, Format Version 12.00\r\n" +
            "# Visual Studio Version 17\r\n" +
            "Project(\"{FAE04EC0-301F-11D3-BF4B-00C04F79EFBC}\") = \"Core\", \"Core\\Core.csproj\", " +
            "\"{55555555-5555-5555-5555-555555555555}\"\r\nEndProject\r\n" +
            "Project(\"{FAE04EC0-301F-11D3-BF4B-00C04F79EFBC}\") = \"Feature\", \"Feature\\Feature.csproj\", " +
            "\"{66666666-6666-6666-6666-666666666666}\"\r\nEndProject\r\nGlobal\r\n" +
            "GlobalSection(SolutionConfigurationPlatforms) = preSolution\r\n" +
            "Debug|Any CPU = Debug|Any CPU\r\nEndGlobalSection\r\n" +
            "GlobalSection(ProjectConfigurationPlatforms) = postSolution\r\n" +
            "{55555555-5555-5555-5555-555555555555}.Debug|Any CPU.ActiveCfg = Debug|Any CPU\r\n" +
            "{55555555-5555-5555-5555-555555555555}.Debug|Any CPU.Build.0 = Debug|Any CPU\r\n" +
            "{66666666-6666-6666-6666-666666666666}.Debug|Any CPU.ActiveCfg = Debug|Any CPU\r\n" +
            "{66666666-6666-6666-6666-666666666666}.Debug|Any CPU.Build.0 = Debug|Any CPU\r\n" +
            "EndGlobalSection\r\nEndGlobal\r\n");
        return root;
    }

    private static void TryDelete(string path)
    {
        try { Directory.Delete(path, recursive: true); }
        catch (IOException) { }
        catch (UnauthorizedAccessException) { }
    }
}

#pragma warning restore CS1591
