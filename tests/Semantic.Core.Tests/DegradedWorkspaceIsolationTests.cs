#pragma warning disable CS1591 // Test fixtures are executable contracts, not public library API.
using System.Text.Json;
using Xunit;

namespace Semantic.Core.Tests;

internal static class DegradedTestSolutions
{
    internal static async Task<string> CreateBrokenSolutionAsync()
    {
        string root = Path.Combine(Path.GetTempPath(), "semantic-degraded", Guid.NewGuid().ToString("N"));
        Directory.CreateDirectory(root);
        await TestSolutionHelpers.WriteOfflineClearNuGetConfigAsync(root);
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

    internal static async Task<string> CreateProductionWithBrokenTestAsync()
    {
        string root = Path.Combine(Path.GetTempPath(), "semantic-production", Guid.NewGuid().ToString("N"));
        Directory.CreateDirectory(Path.Combine(root, "tests"));
        await TestSolutionHelpers.WriteOfflineClearNuGetConfigAsync(root);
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

    internal static async Task<string> CreateMixedRestoreStateAsync()
    {
        string root = Path.Combine(Path.GetTempPath(), "semantic-partial", Guid.NewGuid().ToString("N"));
        string coreDirectory = Path.Combine(root, "Core");
        string featureDirectory = Path.Combine(root, "Feature");
        Directory.CreateDirectory(coreDirectory);
        Directory.CreateDirectory(featureDirectory);
        await TestSolutionHelpers.WriteOfflineClearNuGetConfigAsync(root);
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
}

public sealed class DegradedHostTextEditTests
{
    [Fact]
    public async Task DegradedHostAllowsTextScopedEditWithEmptyEditsArrayAndInferredOperation()
    {
        string root = await DegradedTestSolutions.CreateBrokenSolutionAsync();
        try
        {
            using WorkspaceHost host = await WorkspaceHost.LoadAsync(
                Path.Combine(root, "Broken.sln"), "Debug", allowAutoRestore: false);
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
            TestSolutionHelpers.TryDeleteDirectory(root);
        }
    }
}

public sealed class DegradedUnresolvedTestProjectTests
{
    [Fact]
    public async Task UnresolvedTestPackageDoesNotDegradeAUsableProductionSolution()
    {
        string root = await DegradedTestSolutions.CreateProductionWithBrokenTestAsync();
        try
        {
            using WorkspaceHost host = await WorkspaceHost.LoadAsync(
                Path.Combine(root, "Mixed.sln"), "Debug", allowAutoRestore: false);

            Assert.False(host.Degraded, string.Join(" | ", host.LoadWarnings));
            AgentResult status = await host.WorkspaceAsync(new AgentRequest(Action: "status"));
            Assert.False(status.Degraded);
        }
        finally
        {
            TestSolutionHelpers.TryDeleteDirectory(root);
        }
    }
}

public sealed class DegradedPartialSolutionTests
{
    [Fact]
    public async Task OneUnrestoredProjectDoesNotDegradeTheRestOfTheSolution()
    {
        string root = await DegradedTestSolutions.CreateMixedRestoreStateAsync();
        try
        {
            using WorkspaceHost host = await WorkspaceHost.LoadAsync(
                Path.Combine(root, "Partial.sln"), "Debug", allowAutoRestore: false);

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
            TestSolutionHelpers.TryDeleteDirectory(root);
        }
    }
}

public sealed class DegradedPartialReloadTests
{
    [Fact]
    public async Task ReloadRefreshesUnresolvedProjectsAfterRestoreOutputAppears()
    {
        string root = await DegradedTestSolutions.CreateMixedRestoreStateAsync();
        try
        {
            using WorkspaceHost host = await WorkspaceHost.LoadAsync(
                Path.Combine(root, "Partial.sln"), "Debug", allowAutoRestore: false);
            Assert.Contains(host.UnresolvedProjects,
                project => project.Contains("Feature", StringComparison.Ordinal));

            string featureObj = Path.Combine(root, "Feature", "obj");
            Directory.CreateDirectory(featureObj);
            await File.WriteAllTextAsync(Path.Combine(featureObj, "project.assets.json"),
                "{\"version\":3,\"libraries\":{}}");

            await host.ReloadSolutionAsync("Debug", allowAutoRestore: false);

            Assert.Empty(host.UnresolvedProjects);
            AgentResult status = await host.WorkspaceAsync(new AgentRequest(Action: "status"));
            using JsonDocument data = JsonDocument.Parse(JsonSerializer.Serialize(status.Data));
            Assert.Empty(data.RootElement.GetProperty("unresolvedProjects").EnumerateArray());
        }
        finally
        {
            TestSolutionHelpers.TryDeleteDirectory(root);
        }
    }
}

#pragma warning restore CS1591
