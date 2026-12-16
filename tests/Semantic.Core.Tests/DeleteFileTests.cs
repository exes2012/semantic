#pragma warning disable CS1591 // Test fixtures are executable contracts, not public library API.
using System.Text.Json;
using Semantic.Daemon;
using Xunit;

namespace Semantic.Core.Tests;

internal static class DeleteFileTestSolutions
{
    internal static string CreateSdkSolution(string dir, out string unusedPath, out string usedPath)
    {
        Directory.CreateDirectory(Path.Combine(dir, "App"));
        TestSolutionHelpers.WriteOfflineClearNuGetConfig(dir);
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
}

public sealed class DeleteFileTests : IDisposable
{
    private readonly string _root = Path.Combine(Path.GetTempPath(), "semantic-delete-file", Guid.NewGuid().ToString("N"));

    [Fact]
    public async Task DeleteFilePreviewIsDiffOnlyApplyDeletesUnreferencedFileAndUndoRestores()
    {
        string dir = Path.Combine(_root, "unreferenced");
        string slnPath = DeleteFileTestSolutions.CreateSdkSolution(dir, out string unusedPath, out _);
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

    public void Dispose() => TestSolutionHelpers.TryDeleteDirectory(_root);
}

public sealed class DeleteFileReferencedTests : IDisposable
{
    private readonly string _root = Path.Combine(Path.GetTempPath(), "semantic-delete-ref", Guid.NewGuid().ToString("N"));

    [Fact]
    public async Task DeleteFileRefusesReferencedFileListingUpToTenLocationsAndAllowsForce()
    {
        string dir = Path.Combine(_root, "referenced");
        string slnPath = DeleteFileTestSolutions.CreateSdkSolution(dir, out string unusedPath, out string usedPath);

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

    public void Dispose() => TestSolutionHelpers.TryDeleteDirectory(_root);
}

#pragma warning restore CS1591
