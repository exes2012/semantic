#pragma warning disable CS1591 // Test fixtures are executable contracts, not public library API.
using System.Text.Json;
using Xunit;

namespace Semantic.Core.Tests;

public sealed class DeleteFileClassicCsprojTests : IDisposable
{
    private readonly string _root = Path.Combine(Path.GetTempPath(), "semantic-delete-classic", Guid.NewGuid().ToString("N"));

    [Fact]
    public async Task DeleteFileStripsExplicitCompileIncludeFromClassicCsprojAndUndoRestoresBoth()
    {
        string dir = Path.Combine(_root, "classic-csproj");
        Directory.CreateDirectory(Path.Combine(dir, "Legacy"));
        await TestSolutionHelpers.WriteOfflineClearNuGetConfigAsync(dir);
        string coreLib = typeof(object).Assembly.Location;

        string csprojPath = Path.Combine(dir, "Legacy", "Legacy.csproj");
        string originalCsproj = $$"""
            <?xml version="1.0" encoding="utf-8"?>
            <Project Sdk="Microsoft.NET.Sdk">
              <PropertyGroup>
                <TargetFramework>net8.0</TargetFramework>
                <EnableDefaultCompileItems>false</EnableDefaultCompileItems>
                <DisableImplicitFrameworkReferences>true</DisableImplicitFrameworkReferences>
              </PropertyGroup>
              <ItemGroup>
                <Reference Include="System.Private.CoreLib"><HintPath>{{coreLib}}</HintPath></Reference>
              </ItemGroup>
              <ItemGroup>
                <Compile Include="Keep.cs" />
                <Compile Include="Dead.cs" />
              </ItemGroup>
            </Project>
            """;
        await File.WriteAllTextAsync(csprojPath, originalCsproj);

        string keepPath = Path.Combine(dir, "Legacy", "Keep.cs");
        string deadPath = Path.Combine(dir, "Legacy", "Dead.cs");
        await File.WriteAllTextAsync(keepPath, "namespace Legacy; public sealed class Keep { public int Ok() => 1; }\n");
        string originalDead = "namespace Legacy; public sealed class Dead { public int Gone() => 2; }\n";
        await File.WriteAllTextAsync(deadPath, originalDead);

        string slnPath = Path.Combine(dir, "Legacy.sln");
        await File.WriteAllTextAsync(slnPath, """
            Microsoft Visual Studio Solution File, Format Version 12.00
            Project("{FAE04EC0-301F-11D3-BF4B-00C04F79EFBC}") = "Legacy", "Legacy\Legacy.csproj", "{C3333333-3333-3333-3333-333333333333}"
            EndProject
            Global
            GlobalSection(SolutionConfigurationPlatforms) = preSolution
            Debug|Any CPU = Debug|Any CPU
            EndGlobalSection
            GlobalSection(ProjectConfigurationPlatforms) = postSolution
            {C3333333-3333-3333-3333-333333333333}.Debug|Any CPU.ActiveCfg = Debug|Any CPU
            {C3333333-3333-3333-3333-333333333333}.Debug|Any CPU.Build.0 = Debug|Any CPU
            EndGlobalSection
            EndGlobal
            """);

        using WorkspaceHost host = await WorkspaceHost.LoadAsync(slnPath, "Debug");
        Assert.False(host.Degraded, string.Join(" | ", host.LoadWarnings));

        // 1. Preview shows both Dead.cs deletion and Legacy.csproj Compile removal without writing.
        AgentResult preview = await host.RefactorAsync(new AgentRequest(
            Operation: "delete_file",
            Target: "Legacy/Dead.cs",
            Mode: "preview"));
        Assert.Equal("ok", preview.Status);
        RefactorPreview previewData = Assert.IsType<RefactorPreview>(preview.Data);
        Assert.Contains("Legacy/Legacy.csproj", previewData.Files);
        Assert.Contains("Legacy/Dead.cs", previewData.Files);
        Assert.Equal(originalCsproj, await File.ReadAllTextAsync(csprojPath));
        Assert.True(File.Exists(deadPath));

        // 2. Apply deletes Dead.cs AND removes <Compile Include="Dead.cs" /> while keeping Keep.cs and XML header.
        AgentResult applied = await host.RefactorAsync(new AgentRequest(
            Operation: "delete_file",
            Target: "Legacy/Dead.cs",
            Mode: "apply"));
        Assert.Equal("applied", applied.Status);
        Assert.False(File.Exists(deadPath));

        string updatedCsproj = await File.ReadAllTextAsync(csprojPath);
        Assert.DoesNotContain("Dead.cs", updatedCsproj, StringComparison.OrdinalIgnoreCase);
        Assert.Contains("<Compile Include=\"Keep.cs\" />", updatedCsproj, StringComparison.Ordinal);
        Assert.StartsWith("<?xml version=\"1.0\" encoding=\"utf-8\"?>", updatedCsproj, StringComparison.Ordinal);

        // 3. Undo restores both Dead.cs and the exact <Compile Include="Dead.cs" /> entry.
        AgentResult undone = await host.RefactorAsync(new AgentRequest(Operation: "undo", Target: ""));
        Assert.Equal("undone", undone.Status);
        Assert.True(File.Exists(deadPath));
        Assert.Equal(originalDead, await File.ReadAllTextAsync(deadPath));
        Assert.Equal(originalCsproj, await File.ReadAllTextAsync(csprojPath));
    }

    public void Dispose() => TestSolutionHelpers.TryDeleteDirectory(_root);
}

public sealed class DeleteFileGuardTests : IDisposable
{
    private readonly string _root = Path.Combine(Path.GetTempPath(), "semantic-delete-guard", Guid.NewGuid().ToString("N"));

    [Fact]
    public async Task DeleteFileRejectsManifestFilesAndOutsideSolutionPaths()
    {
        string dir = Path.Combine(_root, "guards");
        string slnPath = DeleteFileTestSolutions.CreateSdkSolution(dir, out _, out _);

        using WorkspaceHost host = await WorkspaceHost.LoadAsync(slnPath, "Debug");

        AgentResult slnErr = await host.RefactorAsync(new AgentRequest(
            Operation: "delete_file", Target: "Sample.sln", Mode: "apply"));
        Assert.Equal("error", slnErr.Status);
        Assert.True(File.Exists(slnPath));

        AgentResult csprojErr = await host.RefactorAsync(new AgentRequest(
            Operation: "delete_file", Target: "App/App.csproj", Mode: "apply"));
        Assert.Equal("error", csprojErr.Status);
        Assert.True(File.Exists(Path.Combine(dir, "App", "App.csproj")));

        AgentResult escapeErr = await host.RefactorAsync(new AgentRequest(
            Operation: "delete_file", Target: "../escape.cs", Mode: "apply"));
        Assert.Equal("error", escapeErr.Status);
    }

    public void Dispose() => TestSolutionHelpers.TryDeleteDirectory(_root);
}

public sealed class DeleteFileDegradedTests : IDisposable
{
    private readonly string _root = Path.Combine(Path.GetTempPath(), "semantic-delete-degraded", Guid.NewGuid().ToString("N"));

    [Fact]
    public async Task DeleteFileDegradedRefusesWithoutForceWithRestoreReasonAndAllowsWithForce()
    {
        string dir = Path.Combine(_root, "degraded-delete");
        Directory.CreateDirectory(dir);
        await TestSolutionHelpers.WriteOfflineClearNuGetConfigAsync(dir);
        await File.WriteAllTextAsync(Path.Combine(dir, "Broken.csproj"),
            "<Project Sdk=\"Microsoft.NET.Sdk\"><PropertyGroup><TargetFramework>net8.0</TargetFramework><RestoreIgnoreFailedSources>true</RestoreIgnoreFailedSources></PropertyGroup>" +
            "<ItemGroup><PackageReference Include=\"Package.That.Does.Not.Exist.For.Mcp.Tests\" Version=\"99.99.99\" /></ItemGroup></Project>");
        string brokenCs = Path.Combine(dir, "Broken.cs");
        string originalCs = "namespace Broken; public sealed class BrokenType { public int Run() => 42; }\n";
        await File.WriteAllTextAsync(brokenCs, originalCs);
        string slnPath = Path.Combine(dir, "Broken.sln");
        await File.WriteAllTextAsync(slnPath, """
            Microsoft Visual Studio Solution File, Format Version 12.00
            Project("{FAE04EC0-301F-11D3-BF4B-00C04F79EFBC}") = "Broken", "Broken.csproj", "{22222222-2222-2222-2222-222222222222}"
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

        using WorkspaceHost host = await WorkspaceHost.LoadAsync(slnPath, "Debug", allowAutoRestore: true);
        Assert.True(host.Degraded);

        AgentResult refused = await host.RefactorAsync(new AgentRequest(
            Operation: "delete_file", Target: "Broken.cs", Mode: "apply"));
        Assert.Equal("error", refused.Status);
        Assert.True(refused.Degraded);
        Assert.StartsWith("degraded: restore failed (", refused.Summary, StringComparison.Ordinal);
        Assert.True(File.Exists(brokenCs));

        using JsonDocument forceArgs = JsonDocument.Parse("{\"force\":true}");
        AgentResult forced = await host.RefactorAsync(new AgentRequest(
            Operation: "delete_file", Target: "Broken.cs", Mode: "apply", Arguments: forceArgs.RootElement.Clone()));
        Assert.Equal("applied", forced.Status);
        Assert.False(File.Exists(brokenCs));

        AgentResult undone = await host.RefactorAsync(new AgentRequest(Operation: "undo", Target: ""));
        Assert.Equal("undone", undone.Status);
        Assert.True(File.Exists(brokenCs));
        Assert.Equal(originalCs, await File.ReadAllTextAsync(brokenCs));
    }

    public void Dispose() => TestSolutionHelpers.TryDeleteDirectory(_root);
}

#pragma warning restore CS1591
