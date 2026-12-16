#pragma warning disable CS1591 // Test fixtures are executable contracts, not public library API.
using System.Collections.Concurrent;
using System.Diagnostics;
using System.Text.Json;
using Semantic.Core.Indexing;
using Semantic.Daemon;
using Xunit;

namespace Semantic.Core.Tests;

internal static class V2RegressionFixtures
{
    internal static string CreateMinimalSolution(string dir, List<string> solutionPaths, string slnName = "Fixture.sln")
    {
        Directory.CreateDirectory(Path.Combine(dir, "Lib"));
        Directory.CreateDirectory(Path.Combine(dir, "App"));
        TestSolutionHelpers.WriteOfflineClearNuGetConfig(dir);
        string coreLib = typeof(object).Assembly.Location;

        File.WriteAllText(Path.Combine(dir, "Lib", "Lib.csproj"), $"""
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

        File.WriteAllText(Path.Combine(dir, "App", "App.csproj"), $"""
            <Project Sdk="Microsoft.NET.Sdk">
              <PropertyGroup>
                <TargetFramework>net8.0</TargetFramework>
                <DisableImplicitFrameworkReferences>true</DisableImplicitFrameworkReferences>
              </PropertyGroup>
              <ItemGroup>
                <Reference Include="System.Private.CoreLib"><HintPath>{coreLib}</HintPath></Reference>
                <ProjectReference Include="..\Lib\Lib.csproj" />
              </ItemGroup>
            </Project>
            """);

        File.WriteAllText(Path.Combine(dir, "Lib", "Greeter.cs"), """
            namespace Lib;
            public class Greeter
            {
                public string Format(string name) => "Hello " + name;
            #if EXTRA_FLAG
                public int ConditionalMethod() => 99;
            #endif
            }
            """);

        File.WriteAllText(Path.Combine(dir, "App", "Helper.cs"), """
            namespace App;
            public static class Helper
            {
                public static int Double(int x) => x * 2;
            }
            """);

        string slnPath = Path.Combine(dir, slnName);
        File.WriteAllText(slnPath, """
            Microsoft Visual Studio Solution File, Format Version 12.00
            # Visual Studio Version 17
            Project("{FAE04EC0-301F-11D3-BF4B-00C04F79EFBC}") = "Lib", "Lib\Lib.csproj", "{A1111111-1111-1111-1111-111111111111}"
            EndProject
            Project("{FAE04EC0-301F-11D3-BF4B-00C04F79EFBC}") = "App", "App\App.csproj", "{B2222222-2222-2222-2222-222222222222}"
            EndProject
            Global
            GlobalSection(SolutionConfigurationPlatforms) = preSolution
            Debug|Any CPU = Debug|Any CPU
            EndGlobalSection
            GlobalSection(ProjectConfigurationPlatforms) = postSolution
            {A1111111-1111-1111-1111-111111111111}.Debug|Any CPU.ActiveCfg = Debug|Any CPU
            {A1111111-1111-1111-1111-111111111111}.Debug|Any CPU.Build.0 = Debug|Any CPU
            {B2222222-2222-2222-2222-222222222222}.Debug|Any CPU.ActiveCfg = Debug|Any CPU
            {B2222222-2222-2222-2222-222222222222}.Debug|Any CPU.Build.0 = Debug|Any CPU
            EndGlobalSection
            EndGlobal
            """);
        solutionPaths.Add(slnPath);
        return slnPath;
    }

    internal static void Cleanup(string root, IEnumerable<string> solutionPaths)
    {
        foreach (string sln in solutionPaths)
            TestSolutionHelpers.TryDeleteFile(DocumentIndexCache.CachePath(sln));
        TestSolutionHelpers.TryDeleteDirectory(root);
    }
}

public sealed class V2BugFixRegressionTests : IDisposable
{
    private readonly string _root = Path.Combine(Path.GetTempPath(), "semantic-v2-reg-wt", Guid.NewGuid().ToString("N"));
    private readonly List<string> _solutionPaths = [];

    [Fact]
    public async Task WorktreeHostedSolutionWatchesSyncsAndRefactorsWithoutClobberingDiskEdits()
    {
        string wtDir = Path.Combine(_root, "repo", ".worktrees", "feat-1");
        string slnPath = V2RegressionFixtures.CreateMinimalSolution(wtDir, _solutionPaths, "WtFixture.sln");
        string helperPath = Path.Combine(wtDir, "App", "Helper.cs");

        // Relative-to-solution-root policy allows own files inside .worktrees/<name>/ while still blocking nested .worktrees/.
        Assert.True(WorkspaceFileFilter.ShouldObserve(helperPath, wtDir));
        Assert.False(WorkspaceFileFilter.ShouldObserve(Path.Combine(wtDir, ".worktrees", "nested", "X.cs"), wtDir));
        Assert.False(WorkspaceFileFilter.ShouldObserve(Path.Combine(wtDir, "obj", "Debug", "X.g.cs"), wtDir));

        using WorkspaceHost host = await WorkspaceHost.LoadAsync(slnPath, "Debug");
        await host.WarmIndexesAsync();
        var logs = new ConcurrentBag<string>();
        using var watcher = new WorkspaceFileWatcher(wtDir, host, static () => { }, logs.Add, debounceMs: 40);

        await File.WriteAllTextAsync(helperPath, """
            namespace App;
            public static class Helper
            {
                public static int Double(int x) => x * 2;
                public static int WorktreeEditedMethod() => 777;
            }
            """);

        var sw = Stopwatch.StartNew();
        bool found = false;
        while (sw.Elapsed < TimeSpan.FromSeconds(5))
        {
            AgentResult s = await host.SearchAsync(new AgentRequest(Query: "WorktreeEditedMethod", Kind: "symbol"));
            if (s.Data is ResultPage<SymbolHit> page && page.Items.Count == 1)
            {
                found = true;
                break;
            }
            await Task.Delay(40);
        }
        Assert.True(found, "Watcher + ReloadFromDisk must observe files inside a .worktrees/<name>/ solution.");

        // Refactor commit must preserve WorktreeEditedMethod on disk AND update in-memory ReadAsync(body)!
        using JsonDocument renameArgs = JsonDocument.Parse("""{"newName":"DoubleWt"}""");
        AgentResult applied = await host.RefactorAsync(new AgentRequest(
            Operation: "rename",
            Target: "M:App.Helper.Double(System.Int32)",
            Mode: "apply",
            Arguments: renameArgs.RootElement.Clone()));
        Assert.Equal("applied", applied.Status);

        string diskText = await File.ReadAllTextAsync(helperPath);
        Assert.Contains("DoubleWt", diskText, StringComparison.Ordinal);
        Assert.Contains("WorktreeEditedMethod", diskText, StringComparison.Ordinal);

        AgentResult memBody = await host.ReadAsync(new AgentRequest(Target: "App/Helper.cs", View: "body"));
        string memJson = JsonSerializer.Serialize(memBody.Data);
        Assert.Contains("DoubleWt", memJson, StringComparison.Ordinal);
        Assert.Contains("WorktreeEditedMethod", memJson, StringComparison.Ordinal);
        Assert.Empty(logs);
    }

    public void Dispose() => V2RegressionFixtures.Cleanup(_root, _solutionPaths);
}

public sealed class V2ProjectReloadFingerprintTests : IDisposable
{
    private readonly string _root = Path.Combine(Path.GetTempPath(), "semantic-v2-reg-fp", Guid.NewGuid().ToString("N"));
    private readonly List<string> _solutionPaths = [];

    [Fact]
    public async Task ProjectReloadAndCompilationFingerprintInvalidateStaleDiskCache()
    {
        string dir = Path.Combine(_root, "csproj-reload");
        string slnPath = V2RegressionFixtures.CreateMinimalSolution(dir, _solutionPaths, "ReloadCache.sln");
        string libProj = Path.Combine(dir, "Lib", "Lib.csproj");

        using (WorkspaceHost host = await WorkspaceHost.LoadAsync(slnPath, "Debug"))
        {
            await host.WarmIndexesAsync();
            AgentResult before = await host.SearchAsync(new AgentRequest(Query: "ConditionalMethod", Kind: "symbol"));
            Assert.Empty(Assert.IsType<ResultPage<SymbolHit>>(before.Data).Items);

            // Add EXTRA_FLAG define to Lib.csproj -> ReloadSolutionAsync must bypass stale cache and index ConditionalMethod!
            string updatedProj = (await File.ReadAllTextAsync(libProj)).Replace(
                "</PropertyGroup>",
                "  <DefineConstants>$(DefineConstants);EXTRA_FLAG</DefineConstants>\n  </PropertyGroup>",
                StringComparison.Ordinal);
            await File.WriteAllTextAsync(libProj, updatedProj);

            await host.ReloadSolutionAsync();
            AgentResult after = await host.SearchAsync(new AgentRequest(Query: "ConditionalMethod", Kind: "symbol"));
            Assert.Single(Assert.IsType<ResultPage<SymbolHit>>(after.Data).Items);
        }

        // Restart with unchanged Lib.csproj -> 100% cache hit and ConditionalMethod still present!
        using (WorkspaceHost cached = await WorkspaceHost.LoadAsync(slnPath, "Debug"))
        {
            await cached.WarmIndexesAsync();
            Assert.Equal(0, cached.IndexStore.CacheMisses);
            Assert.True(cached.IndexStore.CacheHits >= 2);
            AgentResult hit = await cached.SearchAsync(new AgentRequest(Query: "ConditionalMethod", Kind: "symbol"));
            Assert.Single(Assert.IsType<ResultPage<SymbolHit>>(hit.Data).Items);
        }

        // Remove EXTRA_FLAG offline -> CompilationFingerprint mismatch invalidates Lib cache automatically on next startup!
        string revertedProj = (await File.ReadAllTextAsync(libProj)).Replace(
            "  <DefineConstants>$(DefineConstants);EXTRA_FLAG</DefineConstants>\n",
            "",
            StringComparison.Ordinal);
        await File.WriteAllTextAsync(libProj, revertedProj);

        using (WorkspaceHost restarted = await WorkspaceHost.LoadAsync(slnPath, "Debug"))
        {
            await restarted.WarmIndexesAsync();
            Assert.True(restarted.IndexStore.CacheMisses >= 1, "Offline .csproj change must invalidate Lib documents in disk cache.");
            AgentResult gone = await restarted.SearchAsync(new AgentRequest(Query: "ConditionalMethod", Kind: "symbol"));
            Assert.Empty(Assert.IsType<ResultPage<SymbolHit>>(gone.Data).Items);
        }
    }

    public void Dispose() => V2RegressionFixtures.Cleanup(_root, _solutionPaths);
}

public sealed class V2MultiTargetingFanOutTests : IDisposable
{
    private readonly string _root = Path.Combine(Path.GetTempPath(), "semantic-v2-reg-tfm", Guid.NewGuid().ToString("N"));
    private readonly List<string> _solutionPaths = [];

    [Fact]
    public async Task MultiTargetingFanOutUpdatesAllTfmsAndCatchesSecondTfmErrors()
    {
        string dir = Path.Combine(_root, "multi-tfm");
        Directory.CreateDirectory(Path.Combine(dir, "Multi"));
        await TestSolutionHelpers.WriteOfflineClearNuGetConfigAsync(dir);
        string coreLib = typeof(object).Assembly.Location;
        await File.WriteAllTextAsync(Path.Combine(dir, "Multi", "Multi.csproj"), $"""
            <Project Sdk="Microsoft.NET.Sdk">
              <PropertyGroup>
                <TargetFrameworks>net8.0;net48</TargetFrameworks>
                <LangVersion>12.0</LangVersion>
                <DisableImplicitFrameworkReferences>true</DisableImplicitFrameworkReferences>
              </PropertyGroup>
              <ItemGroup>
                <Reference Include="System.Private.CoreLib"><HintPath>{coreLib}</HintPath></Reference>
              </ItemGroup>
            </Project>
            """);

        string dualCs = Path.Combine(dir, "Multi", "Dual.cs");
        await File.WriteAllTextAsync(dualCs, """
            namespace Multi;
            public class Dual
            {
                public int Shared() => 1;
            #if NET8_0
                public int OnlyNet8() => 8;
            #endif
            #if NET48
                public int OnlyNet48() => 48;
            #endif
            }
            """);

        string slnPath = Path.Combine(dir, "Multi.sln");
        await File.WriteAllTextAsync(slnPath, """
            Microsoft Visual Studio Solution File, Format Version 12.00
            Project("{FAE04EC0-301F-11D3-BF4B-00C04F79EFBC}") = "Multi", "Multi\Multi.csproj", "{D1111111-1111-1111-1111-111111111111}"
            EndProject
            """);
        _solutionPaths.Add(slnPath);

        using WorkspaceHost host = await WorkspaceHost.LoadAsync(slnPath, "Debug");
        await host.WarmIndexesAsync();
        Assert.Equal(2, host.ProjectCount);

        // 1. Edit Dual.cs with new symbols in BOTH TFMs + compile error ONLY in #if NET48!
        await File.WriteAllTextAsync(dualCs, """
            namespace Multi;
            public class Dual
            {
                public int Shared() => 1;
            #if NET8_0
                public int OnlyNet8() => 8;
                public int AddedInNet8() => 88;
            #endif
            #if NET48
                public int OnlyNet48() => UndefinedInNet48;
                public int AddedInNet48() => 4848;
            #endif
            }
            """);
        host.ReloadFromDisk(dualCs);

        Assert.Single(Assert.IsType<ResultPage<SymbolHit>>((await host.SearchAsync(new AgentRequest(Query: "AddedInNet8", Kind: "symbol"))).Data).Items);
        Assert.Single(Assert.IsType<ResultPage<SymbolHit>>((await host.SearchAsync(new AgentRequest(Query: "AddedInNet48", Kind: "symbol"))).Data).Items);

        AgentResult fileVerify = await host.VerifyAsync(new AgentRequest(Target: "Multi/Dual.cs", Scope: "file", View: "semantic"));
        Assert.Contains("CS0103", JsonSerializer.Serialize(fileVerify.Data), StringComparison.Ordinal);

        // 2. Adding a new .cs file must add it to BOTH TFMs.
        string extraCs = Path.Combine(dir, "Multi", "Extra.cs");
        await File.WriteAllTextAsync(extraCs, """
            namespace Multi;
            public class Extra
            {
            #if NET48
                public int ExtraNet48() => 1;
            #endif
            }
            """);
        host.ReloadFromDisk(extraCs);
        Assert.Single(Assert.IsType<ResultPage<SymbolHit>>((await host.SearchAsync(new AgentRequest(Query: "ExtraNet48", Kind: "symbol"))).Data).Items);

        // 3. Deleting Dual.cs must purge symbols from BOTH TFMs (zero ghosts!).
        File.Delete(dualCs);
        host.ReloadFromDisk(dualCs);
        Assert.Empty(Assert.IsType<ResultPage<SymbolHit>>((await host.SearchAsync(new AgentRequest(Query: "OnlyNet48", Kind: "symbol"))).Data).Items);
        Assert.Empty(Assert.IsType<ResultPage<SymbolHit>>((await host.SearchAsync(new AgentRequest(Query: "OnlyNet8", Kind: "symbol"))).Data).Items);
    }

    public void Dispose() => V2RegressionFixtures.Cleanup(_root, _solutionPaths);
}

public sealed class V2ChangeSignatureEdgeTests : IDisposable
{
    private readonly string _root = Path.Combine(Path.GetTempPath(), "semantic-v2-reg-sig", Guid.NewGuid().ToString("N"));
    private readonly List<string> _solutionPaths = [];

    [Fact]
    public async Task ChangeSignatureHandlesRecursionNestedCallsReturnTypeAndExtensions()
    {
        string dir = Path.Combine(_root, "sig-edits");
        string slnPath = V2RegressionFixtures.CreateMinimalSolution(dir, _solutionPaths, "SigEdits.sln");
        string edgeFile = Path.Combine(dir, "App", "EdgeCases.cs");
        await File.WriteAllTextAsync(edgeFile, """
            namespace App;
            public static class StringExt
            {
                public static string Shout(this string s, string suffix) => s + suffix;
            }
            public class CallerBox
            {
                public int Fact(int n) => n <= 1 ? 1 : n * Fact(n - 1);
                public string Wrap(string s) => "[" + s + "]";
                public string NestedWrap(string s) => Wrap(Wrap(s));
                public string UseExt(string s) => s.Shout("!");
            }
            """);

        using WorkspaceHost host = await WorkspaceHost.LoadAsync(slnPath, "Debug");
        await host.WarmIndexesAsync();

        // 1. Recursive method Fact(int n) -> Fact(int n, int acc)
        using (JsonDocument args = JsonDocument.Parse("""{"declaration":"public int Fact(int n, int acc)","argumentDefaults":{"acc":"1"}}"""))
        {
            AgentResult res = await host.RefactorAsync(new AgentRequest(
                Operation: "change_signature", Target: "M:App.CallerBox.Fact(System.Int32)", Mode: "apply", Arguments: args.RootElement.Clone()));
            Assert.Equal("applied", res.Status);
            Assert.Contains("Fact(n - 1, 1)", await File.ReadAllTextAsync(edgeFile), StringComparison.Ordinal);
        }

        // 2. Nested call Wrap(Wrap(s)) -> Wrap(Wrap(s, "t"), "t")
        using (JsonDocument args = JsonDocument.Parse("""{"declaration":"public string Wrap(string s, string tag)","argumentDefaults":{"tag":"\"t\""}}"""))
        {
            AgentResult res = await host.RefactorAsync(new AgentRequest(
                Operation: "change_signature", Target: "M:App.CallerBox.Wrap(System.String)", Mode: "apply", Arguments: args.RootElement.Clone()));
            Assert.Equal("applied", res.Status);
            Assert.Contains("Wrap(Wrap(s, \"t\"), \"t\")", await File.ReadAllTextAsync(edgeFile), StringComparison.Ordinal);
        }

        // 3. Extension method adding parameter BEFORE suffix
        using (JsonDocument args = JsonDocument.Parse("""{"declaration":"public static string Shout(this string s, int repeat, string suffix)","argumentDefaults":{"repeat":"2"}}"""))
        {
            AgentResult res = await host.RefactorAsync(new AgentRequest(
                Operation: "change_signature", Target: "M:App.StringExt.Shout(System.String,System.String)", Mode: "apply", Arguments: args.RootElement.Clone()));
            Assert.Equal("applied", res.Status);
            Assert.Contains("s.Shout(2, \"!\")", await File.ReadAllTextAsync(edgeFile), StringComparison.Ordinal);
        }

        // 4. Return type change int -> long
        using (JsonDocument args = JsonDocument.Parse("""{"declaration":"public static long Double(int x)"}"""))
        {
            AgentResult res = await host.RefactorAsync(new AgentRequest(
                Operation: "change_signature", Target: "M:App.Helper.Double(System.Int32)", Mode: "apply", Arguments: args.RootElement.Clone()));
            Assert.Equal("applied", res.Status);
            Assert.Contains("public static long Double(int x)", await File.ReadAllTextAsync(Path.Combine(dir, "App", "Helper.cs")), StringComparison.Ordinal);
        }

        // Verify entire solution compiles cleanly after all 4 signature rewrites!
        AgentResult verify = await host.VerifyAsync(new AgentRequest(Scope: "solution", View: "semantic"));
        Assert.Contains("No errors or warnings.", JsonSerializer.Serialize(verify.Data), StringComparison.Ordinal);
    }

    public void Dispose() => V2RegressionFixtures.Cleanup(_root, _solutionPaths);
}

#pragma warning restore CS1591
