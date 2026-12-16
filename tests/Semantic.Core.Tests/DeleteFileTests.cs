#pragma warning disable CS1591 // Test fixtures are executable contracts, not public library API.
using System.Text.Json;
using Semantic.Daemon;
using Xunit;

namespace Semantic.Core.Tests;

public sealed class DeleteFileTests : IDisposable
{
    private readonly string _root;

    public DeleteFileTests()
    {
        _root = Path.Combine(Path.GetTempPath(), "semantic-delete-file", Guid.NewGuid().ToString("N"));
        Directory.CreateDirectory(_root);
    }

    [Fact]
    public async Task DeleteFilePreviewIsDiffOnlyApplyDeletesUnreferencedFileAndUndoRestores()
    {
        string dir = Path.Combine(_root, "unreferenced");
        string slnPath = CreateSdkSolution(dir, out string unusedPath, out _);
        string originalText = await File.ReadAllTextAsync(unusedPath);

        using WorkspaceHost host = await WorkspaceHost.LoadAsync(slnPath, "Debug");
        await host.WarmIndexesAsync();
        Assert.False(host.Degraded, string.Join(" | ", host.LoadWarnings));

        // 1. Preview mode must return diff WITHOUT deleting the file on disk.
        AgentResult preview = await host.RefactorAsync(new AgentRequest(
            Operation: "delete_file",
            Target: "App/Unused.cs",
            Mode: "preview"));
        Assert.Equal("ok", preview.Status);
        Assert.True(File.Exists(unusedPath), "Preview must never delete file on disk.");
        RefactorPreview previewData = Assert.IsType<RefactorPreview>(preview.Data);
        Assert.Equal("delete_file", previewData.Operation);
        Assert.Contains("App/Unused.cs", previewData.Files);
        Assert.Contains(previewData.Diff, line => line.StartsWith('-') && line.Contains("UnusedHelper", StringComparison.Ordinal));

        // 2. Apply mode deletes the file on disk and removes its symbols from the solution.
        AgentResult applied = await host.RefactorAsync(new AgentRequest(
            Operation: "delete_file",
            Target: "App/Unused.cs",
            Mode: "apply"));
        Assert.Equal("applied", applied.Status);
        Assert.False(File.Exists(unusedPath), "Apply must delete target file from disk.");

        AgentResult searchAfterDelete = await host.SearchAsync(new AgentRequest(Query: "UnusedHelper", Kind: "symbol"));
        Assert.Empty(Assert.IsType<ResultPage<SymbolHit>>(searchAfterDelete.Data).Items);

        using JsonDocument appliedJson = JsonDocument.Parse(JsonSerializer.Serialize(applied.Data, ToolJson.WireOptions));
        string undoId = appliedJson.RootElement.GetProperty("undoId").GetString()!;

        // 3. Undo restores the deleted file and re-adds it to Roslyn.
        AgentResult undone = await host.RefactorAsync(new AgentRequest(Operation: "undo", Target: undoId));
        Assert.Equal("undone", undone.Status);
        Assert.True(File.Exists(unusedPath), "Undo must restore deleted file.");
        Assert.Equal(originalText, await File.ReadAllTextAsync(unusedPath));

        AgentResult searchAfterUndo = await host.SearchAsync(new AgentRequest(Query: "UnusedHelper", Kind: "symbol"));
        Assert.Single(Assert.IsType<ResultPage<SymbolHit>>(searchAfterUndo.Data).Items);
    }

    [Fact]
    public async Task DeleteFileRefusesReferencedFileListingUpToTenLocationsAndAllowsForce()
    {
        string dir = Path.Combine(_root, "referenced");
        string slnPath = CreateSdkSolution(dir, out string unusedPath, out string usedPath);

        // Add >10 external reference lines across two files to verify the 10-location cap and non-empty check.
        string caller1 = Path.Combine(dir, "App", "Caller1.cs");
        string caller2 = Path.Combine(dir, "App", "Caller2.cs");
        await File.WriteAllTextAsync(caller1, """
            namespace App;
            public sealed class Caller1
            {
                public int C1() => UsedService.Compute(1);
                public int C2() => UsedService.Compute(2);
                public int C3() => UsedService.Compute(3);
                public int C4() => UsedService.Compute(4);
                public int C5() => UsedService.Compute(5);
                public int C6() => UsedService.Compute(6);
                public string ObjToString(object o) => o.ToString() ?? "";
            }
            """);
        await File.WriteAllTextAsync(caller2, """
            namespace App;
            public sealed class Caller2
            {
                public int D1() => UsedService.Compute(1);
                public int D2() => UsedService.Compute(2);
                public int D3() => UsedService.Compute(3);
                public int D4() => UsedService.Compute(4);
                public int D5() => UsedService.Compute(5);
                public int D6() => UsedService.Compute(6);
            }
            """);

        // Also add an unreferenced class overriding Object.ToString() to ensure base overrides do not false-positive.
        string overrideOnlyPath = Path.Combine(dir, "App", "UnusedOverride.cs");
        await File.WriteAllTextAsync(overrideOnlyPath, """
            namespace App;
            public sealed class UnusedOverride
            {
                public override string ToString() => "unused";
            }
            """);

        using WorkspaceHost host = await WorkspaceHost.LoadAsync(slnPath, "Debug");
        Assert.False(host.Degraded, string.Join(" | ", host.LoadWarnings));

        // 1. Unreferenced file that overrides Object.ToString() is allowed without force.
        AgentResult deleteOverride = await host.RefactorAsync(new AgentRequest(
            Operation: "delete_file",
            Target: "App/UnusedOverride.cs",
            Mode: "apply"));
        Assert.Equal("applied", deleteOverride.Status);
        Assert.False(File.Exists(overrideOnlyPath));

        // 2. Referenced file is refused without force and lists up to 10 external referencing locations.
        AgentResult refused = await host.RefactorAsync(new AgentRequest(
            Operation: "delete_file",
            Target: "App/UsedService.cs",
            Mode: "apply"));
        Assert.Equal("error", refused.Status);
        Assert.True(File.Exists(usedPath), "Refused delete_file must leave file intact on disk.");
        Assert.Contains("referenced", refused.Summary, StringComparison.OrdinalIgnoreCase);

        using JsonDocument refusedJson = JsonDocument.Parse(JsonSerializer.Serialize(refused.Data, ToolJson.WireOptions));
        JsonElement locations = refusedJson.RootElement.GetProperty("locations");
        Assert.Equal(10, locations.GetArrayLength());
        Assert.True(refusedJson.RootElement.GetProperty("truncated").GetBoolean());
        foreach (JsonElement loc in locations.EnumerateArray())
        {
            string locStr = loc.GetString()!;
            Assert.Contains(locStr, refused.Summary, StringComparison.Ordinal);
            Assert.True(
                locStr.StartsWith("App/Caller1.cs:", StringComparison.OrdinalIgnoreCase) ||
                locStr.StartsWith("App/Caller2.cs:", StringComparison.OrdinalIgnoreCase),
                $"Unexpected reference location: {locStr}");
        }

        // 3. Passing arguments.force=true (also verified through RpcDispatcher) overrides the check.
        var dispatcher = new RpcDispatcher(host, static () => { });
        using JsonDocument rpcParams = JsonDocument.Parse("""
            {"operation":"delete_file","target":"App/UsedService.cs","mode":"apply","force":true}
            """);
        (RpcResponse rpcResp, bool _) = await dispatcher.DispatchAsync(
            new RpcRequest(JsonDocument.Parse("1").RootElement.Clone(), "refactor", rpcParams.RootElement.Clone()),
            CancellationToken.None);
        Assert.Null(rpcResp.Error);
        AgentResult forced = Assert.IsType<AgentResult>(rpcResp.Result);
        Assert.Equal("applied", forced.Status);
        Assert.False(File.Exists(usedPath), "Forced delete_file must remove file from disk.");
        Assert.True(File.Exists(unusedPath));
    }

    [Fact]
    public async Task DeleteFileStripsExplicitCompileIncludeFromClassicCsprojAndUndoRestoresBoth()
    {
        string dir = Path.Combine(_root, "classic-csproj");
        Directory.CreateDirectory(Path.Combine(dir, "Legacy"));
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

    [Fact]
    public async Task DeleteFileRejectsManifestFilesAndOutsideSolutionPaths()
    {
        string dir = Path.Combine(_root, "guards");
        string slnPath = CreateSdkSolution(dir, out _, out _);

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

    [Fact]
    public async Task DeleteFileDegradedRefusesWithoutForceWithRestoreReasonAndAllowsWithForce()
    {
        string dir = Path.Combine(_root, "degraded-delete");
        Directory.CreateDirectory(dir);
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

    private static string CreateSdkSolution(string dir, out string unusedPath, out string usedPath)
    {
        Directory.CreateDirectory(Path.Combine(dir, "App"));
        string coreLib = typeof(object).Assembly.Location;

        File.WriteAllText(Path.Combine(dir, "App", "App.csproj"), $"""
            <Project Sdk="Microsoft.NET.Sdk">
              <PropertyGroup>
                <TargetFramework>net8.0</TargetFramework>
                <DisableImplicitFrameworkReferences>true</DisableImplicitFrameworkReferences>
              </PropertyGroup>
              <ItemGroup>
                <Reference Include="System.Private.CoreLib"><HintPath>{coreLib}</HintPath></Reference>
              </ItemGroup>
            </Project>
            """);

        unusedPath = Path.Combine(dir, "App", "Unused.cs");
        File.WriteAllText(unusedPath, """
            namespace App;
            public sealed class UnusedHelper
            {
                public int SelfCalling() => PrivateLeaf();
                private int PrivateLeaf() => 42;
            }
            """);

        usedPath = Path.Combine(dir, "App", "UsedService.cs");
        File.WriteAllText(usedPath, """
            namespace App;
            public sealed class UsedService
            {
                public static int Compute(int x) => x + 1;
                public override string ToString() => nameof(UsedService);
            }
            """);

        string slnPath = Path.Combine(dir, "Sample.sln");
        File.WriteAllText(slnPath, """
            Microsoft Visual Studio Solution File, Format Version 12.00
            Project("{FAE04EC0-301F-11D3-BF4B-00C04F79EFBC}") = "App", "App\App.csproj", "{E1111111-1111-1111-1111-111111111111}"
            EndProject
            Global
            GlobalSection(SolutionConfigurationPlatforms) = preSolution
            Debug|Any CPU = Debug|Any CPU
            EndGlobalSection
            GlobalSection(ProjectConfigurationPlatforms) = postSolution
            {E1111111-1111-1111-1111-111111111111}.Debug|Any CPU.ActiveCfg = Debug|Any CPU
            {E1111111-1111-1111-1111-111111111111}.Debug|Any CPU.Build.0 = Debug|Any CPU
            EndGlobalSection
            EndGlobal
            """);
        return slnPath;
    }

    public void Dispose()
    {
        try { if (Directory.Exists(_root)) Directory.Delete(_root, recursive: true); }
        catch (IOException) { }
        catch (UnauthorizedAccessException) { }
    }
}
