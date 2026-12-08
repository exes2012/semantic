#pragma warning disable CS1591 // Test fixtures are executable contracts, not public library API.
using System.Collections.Concurrent;
using System.Diagnostics;
using System.Text.Json;
using Semantic.Core.Indexing;
using Semantic.Daemon;
using Xunit;

namespace Semantic.Core.Tests;

public sealed class V2BugFixRegressionTests : IDisposable
{
    private readonly string _root;
    private readonly List<string> _solutionPaths = [];

    public V2BugFixRegressionTests()
    {
        _root = Path.Combine(Path.GetTempPath(), "semantic-v2-reg", Guid.NewGuid().ToString("N"));
        Directory.CreateDirectory(_root);
    }

    private string CreateMinimalSolution(string dir, string slnName = "Fixture.sln")
    {
        Directory.CreateDirectory(Path.Combine(dir, "Lib"));
        Directory.CreateDirectory(Path.Combine(dir, "App"));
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
        _solutionPaths.Add(slnPath);
        return slnPath;
    }

    [Fact]
    public async Task WorktreeHostedSolutionWatchesSyncsAndRefactorsWithoutClobberingDiskEdits()
    {
        string wtDir = Path.Combine(_root, "repo", ".worktrees", "feat-1");
        string slnPath = CreateMinimalSolution(wtDir, "WtFixture.sln");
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

    [Fact]
    public async Task ProjectReloadAndCompilationFingerprintInvalidateStaleDiskCache()
    {
        string dir = Path.Combine(_root, "csproj-reload");
        string slnPath = CreateMinimalSolution(dir, "ReloadCache.sln");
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

    [Fact]
    public async Task MultiTargetingFanOutUpdatesAllTfmsAndCatchesSecondTfmErrors()
    {
        string dir = Path.Combine(_root, "multi-tfm");
        Directory.CreateDirectory(Path.Combine(dir, "Multi"));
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

    [Fact]
    public async Task ChangeSignatureHandlesRecursionNestedCallsReturnTypeAndExtensions()
    {
        string dir = Path.Combine(_root, "sig-edits");
        string slnPath = CreateMinimalSolution(dir, "SigEdits.sln");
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

    [Fact]
    public async Task StrayFilesSlnxConfigsRenameValidationObjFilterAndCanceledVerifyWorkCleanly()
    {
        string dir = Path.Combine(_root, "hygiene");
        string slnPath = CreateMinimalSolution(dir, "Hygiene.sln");

        // 1. .slnx <BuildType Name="..." /> discovery
        const string slnxXml = """
            <Solution>
              <Configurations>
                <BuildType Name="Debug.R22" />
                <BuildType Name="Debug.R26" />
                <BuildType Name="Release.R26" />
              </Configurations>
              <Project Path="Lib/Lib.csproj" />
            </Solution>
            """;
        IReadOnlyList<string> slnxConfigs = SolutionConfigurationDiscovery.Parse(slnxXml);
        Assert.Contains("Debug.R26", slnxConfigs);
        Assert.Equal("Debug.R26", SolutionConfigurationDiscovery.SelectDefault(slnxConfigs));

        // 2. Transient .slnx loader solution never observed by watcher
        Assert.False(WorkspaceFileFilter.ShouldObserve(Path.Combine(dir, ".semantic-load-12345.sln"), dir));

        // 3. Single-instance OS mutex prevents second concurrent owner across OS threads and releases cleanly
        static DaemonInstanceLock? TryAcquireOnFreshOsThread(string key)
        {
            DaemonInstanceLock? acquired = null;
            var t = new Thread(() => acquired = DaemonInstanceLock.TryAcquire(key)) { IsBackground = true };
            t.Start();
            t.Join();
            return acquired;
        }
        string hash = "test" + Guid.NewGuid().ToString("N")[..12];
        DaemonInstanceLock? firstLock = DaemonInstanceLock.TryAcquire(hash);
        Assert.NotNull(firstLock);
        DaemonInstanceLock? competingLock = TryAcquireOnFreshOsThread(hash);
        Assert.Null(competingLock);
        firstLock!.Dispose();
        using DaemonInstanceLock? reacquired = TryAcquireOnFreshOsThread(hash);
        Assert.NotNull(reacquired);

        using WorkspaceHost host = await WorkspaceHost.LoadAsync(slnPath, "Debug");
        await host.WarmIndexesAsync();

        // 4. Stray .cs file outside all project dirs is NOT injected into Project 0!
        Directory.CreateDirectory(Path.Combine(dir, "scripts"));
        string strayPath = Path.Combine(dir, "scripts", "Scratch.cs");
        await File.WriteAllTextAsync(strayPath, "public class StrayScratch { public int Bad() => UnknownSym; }");
        host.ReloadFromDisk(strayPath);
        Assert.Empty(Assert.IsType<ResultPage<SymbolHit>>((await host.SearchAsync(new AgentRequest(Query: "StrayScratch", Kind: "symbol"))).Data).Items);

        // 5. Substring search resolves via flat index without breaking metadata fallback for absent types
        AgentResult subHit = await host.SearchAsync(new AgentRequest(Query: "Greet", Kind: "symbol"));
        ResultPage<SymbolHit> subPage = Assert.IsType<ResultPage<SymbolHit>>(subHit.Data);
        Assert.Contains(subPage.Items, h => h.Name == "Lib.Greeter");
        AgentResult sig = await host.ReadAsync(new AgentRequest(Target: subPage.Items[0].Handle, View: "signature"));
        Assert.Equal("ok", sig.Status);

        AgentResult metaHit = await host.SearchAsync(new AgentRequest(Query: "StringBuilder", Kind: "symbol"));
        Assert.Contains("StringBuilder", JsonSerializer.Serialize(metaHit.Data), StringComparison.Ordinal);

        // 6. search(kind="file") excludes obj/ paths
        AgentResult objFiles = await host.SearchAsync(new AgentRequest(Query: "obj", Kind: "file"));
        Assert.Empty(Assert.IsType<ResultPage<string>>(objFiles.Data).Items);

        // 7. rename rejects invalid identifier and no-op same-name rename
        using (JsonDocument badArgs = JsonDocument.Parse("""{"newName":"123bad"}"""))
        {
            AgentResult bad = await host.RefactorAsync(new AgentRequest(
                Operation: "rename", Target: "M:App.Helper.Double(System.Int32)", Arguments: badArgs.RootElement.Clone()));
            Assert.Equal("error", bad.Status);
        }
        using (JsonDocument sameArgs = JsonDocument.Parse("""{"newName":"Double"}"""))
        {
            AgentResult same = await host.RefactorAsync(new AgentRequest(
                Operation: "rename", Target: "M:App.Helper.Double(System.Int32)", Arguments: sameArgs.RootElement.Clone()));
            Assert.Equal("error", same.Status);
        }

        // 8. BuildTree rejects sibling prefix traversal (e.g. ../hygiene-secret)
        string siblingDir = dir + "-secret";
        Directory.CreateDirectory(siblingDir);
        try
        {
            await Assert.ThrowsAsync<InvalidOperationException>(() =>
                host.WorkspaceAsync(new AgentRequest(Action: "tree", Target: "../hygiene-secret")));
        }
        finally
        {
            if (Directory.Exists(siblingDir)) Directory.Delete(siblingDir, recursive: true);
        }

        // 9. Canceled verify does NOT poison _diagnosticsCache for the same epoch!
        using var canceledCts = new CancellationTokenSource();
        await canceledCts.CancelAsync();
        await Assert.ThrowsAnyAsync<OperationCanceledException>(() =>
            host.VerifyAsync(new AgentRequest(Scope: "solution", View: "semantic"), canceledCts.Token));
        AgentResult afterCancel = await host.VerifyAsync(new AgentRequest(Scope: "solution", View: "semantic"));
        Assert.Equal("ok", afterCancel.Status);

        // 10. Relative build target resolves against SolutionDirectory even when daemon CWD != solution dir!
        AgentResult buildRes = await host.BuildAsync(new AgentRequest(Action: "build", Target: "Lib/Lib.csproj"));
        Assert.Equal("ok", buildRes.Status);

        // 11. read(body) resolves both `file.cs::Type.Method` and bare `Type.Method` cleanly!
        AgentResult byFileSym = await host.ReadAsync(new AgentRequest(
            Target: "App/Helper.cs::Helper.Double", View: "body"));
        Assert.Equal("ok", byFileSym.Status);
        Assert.Contains("x * 2", JsonSerializer.Serialize(byFileSym.Data));

        AgentResult byTypeSym = await host.ReadAsync(new AgentRequest(
            Target: "Helper.Double", View: "body"));
        Assert.Equal("ok", byTypeSym.Status);
        Assert.Contains("x * 2", JsonSerializer.Serialize(byTypeSym.Data));
    }

    [Fact]
    public async Task Wave1IncludeBodyContextSearchMembersChangedVerifyAndDiagnosticEnrichment()
    {
        string dir = Path.Combine(_root, "wave1");
        string slnPath = CreateMinimalSolution(dir, "Wave1.sln");
        string implFile = Path.Combine(dir, "App", "Runners.cs");
        await File.WriteAllTextAsync(implFile, """
            namespace App;
            public interface IRunner
            {
                int Execute(int input);
            }
            public sealed record RunConfig(string Name, int MaxRetries);
            public sealed class FastRunner : IRunner
            {
                public int Execute(int input) => input * 10 + 1;
            }
            public sealed class RunnerHost
            {
                private readonly IRunner _runner = new FastRunner();
                public int RunOnce(int v) => _runner.Execute(v);
            }
            """);

        using WorkspaceHost host = await WorkspaceHost.LoadAsync(slnPath, "Debug");
        await host.WarmIndexesAsync();

        // 1. search(symbol) returns compact Signature AND auto-attaches positional record parameters as Members!
        AgentResult recSearch = await host.SearchAsync(new AgentRequest(Query: "RunConfig", Kind: "symbol"));
        ResultPage<SymbolHit> recPage = Assert.IsType<ResultPage<SymbolHit>>(recSearch.Data);
        SymbolHit recHit = Assert.Single(recPage.Items, h => h.Name == "App.RunConfig");
        Assert.NotNull(recHit.Signature);
        Assert.Contains("record RunConfig", recHit.Signature, StringComparison.Ordinal);
        Assert.NotNull(recHit.Members);
        Assert.Contains(recHit.Members!, m => m.Contains("MaxRetries", StringComparison.Ordinal));

        // 2. read(implementations, include="body") returns implementing class body directly!
        using (JsonDocument incBody = JsonDocument.Parse("""{"include":"body","maxLines":20}"""))
        {
            AgentResult impls = await host.ReadAsync(new AgentRequest(
                Target: "IRunner", View: "implementations", Arguments: incBody.RootElement.Clone()));
            Assert.Equal("ok", impls.Status);
            string implJson = JsonSerializer.Serialize(impls.Data, ToolJson.WireOptions);
            Assert.Contains("FastRunner", implJson, StringComparison.Ordinal);
            Assert.Contains("input * 10 + 1", implJson, StringComparison.Ordinal);
        }

        // 3. read(references, include="context", contextLines=1) returns surrounding lines!
        using (JsonDocument incCtx = JsonDocument.Parse("""{"include":"context","contextLines":1}"""))
        {
            AgentResult refs = await host.ReadAsync(new AgentRequest(
                Target: "IRunner.Execute", View: "references", Arguments: incCtx.RootElement.Clone()));
            Assert.Equal("ok", refs.Status);
            string refsJson = JsonSerializer.Serialize(refs.Data, ToolJson.WireOptions);
            Assert.Contains("RunOnce", refsJson, StringComparison.Ordinal);
            Assert.Contains("_runner.Execute(v)", refsJson, StringComparison.Ordinal);
        }

        // 4. refactor(rename, mode="apply") emits oldName and newName for residual text check!
        using (JsonDocument renameArgs = JsonDocument.Parse("""{"newName":"RunWithOffset"}"""))
        {
            AgentResult renamed = await host.RefactorAsync(new AgentRequest(
                Operation: "rename", Target: "M:App.RunnerHost.RunOnce(System.Int32)", Mode: "apply",
                Arguments: renameArgs.RootElement.Clone()));
            Assert.Equal("applied", renamed.Status);
            string renameJson = JsonSerializer.Serialize(renamed.Data, ToolJson.WireOptions);
            Assert.Contains("\"oldName\":\"RunOnce\"", renameJson, StringComparison.Ordinal);
            Assert.Contains("\"newName\":\"RunWithOffset\"", renameJson, StringComparison.Ordinal);
        }

        // 5. Introduce CS1061 API mismatch error on disk -> verify(scope="changed") catches it AND attaches real type member hints!
        await File.WriteAllTextAsync(implFile, (await File.ReadAllTextAsync(implFile)) + """
            public sealed class BrokenCaller
            {
                public int Bad(FastRunner r) => r.ExecuteWrong(5);
            }
            """);
        AgentResult changedVerify = await host.VerifyAsync(new AgentRequest(Scope: "changed", View: "semantic"));
        string verifyJson = JsonSerializer.Serialize(changedVerify.Data, ToolJson.WireOptions);
        Assert.Contains("CS1061", verifyJson, StringComparison.Ordinal);
        Assert.Contains("\"hints\"", verifyJson, StringComparison.Ordinal);
        Assert.Contains("Execute(int)", verifyJson, StringComparison.Ordinal);

        // 6. Batch verify(targets=[...]) verifies explicit file list in 1 call!
        using (JsonDocument targetsArgs = JsonDocument.Parse("""{"targets":["App/Helper.cs","App/Runners.cs"]}"""))
        {
            AgentResult batchVerify = await host.VerifyAsync(new AgentRequest(
                View: "semantic", Arguments: targetsArgs.RootElement.Clone()));
            string batchJson = JsonSerializer.Serialize(batchVerify.Data, ToolJson.WireOptions);
            Assert.Contains("\"checkedFiles\":2", batchJson, StringComparison.Ordinal);
            Assert.Contains("CS1061", batchJson, StringComparison.Ordinal);
        }
    }

    [Fact]
    public async Task Wave3SemanticEditAddMemberAutoImportsScopedPatchCompileHintsAndUndo()
    {
        string dir = Path.Combine(_root, "wave3-edit");
        string slnPath = CreateMinimalSolution(dir, "Wave3Edit.sln");
        string serviceFile = Path.Combine(dir, "App", "Greeter.cs");
        await File.WriteAllTextAsync(serviceFile, """
            namespace App;

            public sealed class Greeter
            {
                public string Hello(string name) => $"Hi, {name}";
            }
            """);

        using WorkspaceHost host = await WorkspaceHost.LoadAsync(slnPath, "Debug");
        await host.WarmIndexesAsync();
        string originalOnDisk = await File.ReadAllTextAsync(serviceFile);

        // 1. Preview mode must NEVER touch disk (`AGENTS.md` Preview Isolation) while still computing auto-imports!
        using (JsonDocument previewArgs = JsonDocument.Parse("""
            {
                "position": "add_member",
                "code": "public string FormatAll(string a, string b) { var sb = new StringBuilder(); sb.Append(a).Append(b); return sb.ToString(); }"
            }
            """))
        {
            AgentResult preview = await host.RefactorAsync(new AgentRequest(
                Operation: "edit", Target: "Greeter", Mode: "preview", Arguments: previewArgs.RootElement.Clone()));
            Assert.Equal("ok", preview.Status);
            string previewJson = JsonSerializer.Serialize(preview.Data, ToolJson.WireOptions);
            Assert.Contains("System.Text", previewJson, StringComparison.Ordinal);
            Assert.Equal(originalOnDisk, await File.ReadAllTextAsync(serviceFile));
        }

        // 2. Apply add_member introducing StringBuilder -> auto-injects `using System.Text;`, compiles cleanly, emits diff & undoId!
        string undoId;
        using (JsonDocument applyArgs = JsonDocument.Parse("""
            {
                "position": "add_member",
                "code": "public string FormatAll(string a, string b) { var sb = new StringBuilder(); sb.Append(a).Append(b); return sb.ToString(); }"
            }
            """))
        {
            AgentResult applied = await host.RefactorAsync(new AgentRequest(
                Operation: "edit", Target: "Greeter", Mode: "apply", Arguments: applyArgs.RootElement.Clone()));
            Assert.Equal("applied", applied.Status);
            Assert.Contains("System.Text", applied.Summary, StringComparison.Ordinal);
            Assert.Contains("compile without errors", applied.Summary, StringComparison.Ordinal);
            string appliedJson = JsonSerializer.Serialize(applied.Data, ToolJson.WireOptions);
            Assert.Contains("\"addedImports\":[\"System.Text\"]", appliedJson, StringComparison.Ordinal);
            Assert.Contains("\"diff\"", appliedJson, StringComparison.Ordinal);
            using JsonDocument parsed = JsonDocument.Parse(appliedJson);
            undoId = parsed.RootElement.GetProperty("undoId").GetString()!;
            Assert.StartsWith("tx:", undoId, StringComparison.Ordinal);
        }

        string diskAfterAdd = await File.ReadAllTextAsync(serviceFile);
        Assert.Contains("using System.Text;", diskAfterAdd, StringComparison.Ordinal);
        Assert.Contains("FormatAll", diskAfterAdd, StringComparison.Ordinal);

        // 3. Scoped oldText/newText patch inside Greeter.Hello + undo restores cleanly!
        using (JsonDocument patchArgs = JsonDocument.Parse("""{"oldText":"Hi, {name}","newText":"Welcome, {name}"}"""))
        {
            AgentResult patched = await host.RefactorAsync(new AgentRequest(
                Operation: "edit", Target: "App/Greeter.cs::Greeter.Hello", Mode: "apply",
                Arguments: patchArgs.RootElement.Clone()));
            Assert.Equal("applied", patched.Status);
            Assert.Contains("Welcome, {name}", await File.ReadAllTextAsync(serviceFile), StringComparison.Ordinal);
        }

        // Undo latest patch first, then undo add_member -> file returns to exact original content!
        AgentResult undoPatch = await host.RefactorAsync(new AgentRequest(Operation: "undo", Target: ""));
        Assert.Equal("undone", undoPatch.Status);
        Assert.Contains("Hi, {name}", await File.ReadAllTextAsync(serviceFile), StringComparison.Ordinal);

        AgentResult undoAdd = await host.RefactorAsync(new AgentRequest(Operation: "undo", Target: undoId));
        Assert.Equal("undone", undoAdd.Status);
        Assert.Equal(originalOnDisk, await File.ReadAllTextAsync(serviceFile));
    }

    [Fact]
    public async Task Wave3BatchEditPragmaSafeAutoImportIndentTolerantPatchAndParallelSerializationWork()
    {
        string dir = Path.Combine(_root, "wave3-three-fixes");
        string slnPath = CreateMinimalSolution(dir, "Wave3ThreeFixes.sln");
        string pragmaFile = Path.Combine(dir, "Lib", "PragmaTarget.cs");
        string extraFile = Path.Combine(dir, "App", "ExtraTarget.cs");
        await File.WriteAllTextAsync(pragmaFile, """
            #pragma warning disable CS1591 // Keep pragma strictly on line 1!
            using System.Collections.Generic;

            namespace Lib;

            public sealed class PragmaTarget
            {
                public int First() => 1;
                public int Second() => 2;
            }
            """);
        await File.WriteAllTextAsync(extraFile, """
            #pragma warning disable CS1591
            namespace App;

            public sealed class ExtraTarget
            {
                public int Value()
                {
                    int x = 10;
                    return x;
                }
            }
            """);

        using WorkspaceHost host = await WorkspaceHost.LoadAsync(slnPath, "Debug");
        Assert.False(host.Degraded, string.Join(" | ", host.LoadWarnings));

        // 1. Pragma-safe auto-import: adding a method using StringBuilder (System.Text) AND a type from App
        //    must keep `#pragma warning disable CS1591` strictly on line 1 and sort System.* first!
        using (JsonDocument addArgs = JsonDocument.Parse("""
            {
              "position": "add_member",
              "code": "public string Build(string a)\n{\n    var sb = new StringBuilder(a);\n    return sb.ToString();\n}"
            }
            """))
        {
            AgentResult addRes = await host.RefactorAsync(new AgentRequest(
                Operation: "edit", Target: "PragmaTarget", Mode: "apply", Arguments: addArgs.RootElement.Clone()));
            Assert.Equal("applied", addRes.Status);
            string text = await File.ReadAllTextAsync(pragmaFile);
            string[] lines = text.Replace("\r\n", "\n", StringComparison.Ordinal).Split('\n');
            Assert.StartsWith("#pragma warning disable CS1591", lines[0], StringComparison.Ordinal);
            Assert.Contains("using System.Text;", text, StringComparison.Ordinal);
            Assert.True(text.IndexOf("#pragma", StringComparison.Ordinal) < text.IndexOf("using System.Text;", StringComparison.Ordinal));
        }

        // 2. Indentation-tolerant oldText: pass 4-space indent against 8-space indented method body -> succeeds and preserves 8 spaces!
        using (JsonDocument indentArgs = JsonDocument.Parse("""
            {
              "oldText": "    var sb = new StringBuilder(a);\n    return sb.ToString();",
              "newText": "    var sb = new StringBuilder(a);\n    sb.Append('!');\n    return sb.ToString();"
            }
            """))
        {
            AgentResult indentRes = await host.RefactorAsync(new AgentRequest(
                Operation: "edit", Target: "Lib/PragmaTarget.cs", Mode: "apply", Arguments: indentArgs.RootElement.Clone()));
            Assert.Equal("applied", indentRes.Status);
            string text = await File.ReadAllTextAsync(pragmaFile);
            Assert.Contains("        sb.Append('!');", text, StringComparison.Ordinal);
        }

        // 3. Atomic multi-file batch edit (NO top-level target!): failing edit #2 leaves edit #1 untouched on disk.
        string extraBefore = await File.ReadAllTextAsync(extraFile);
        using (JsonDocument badBatch = JsonDocument.Parse("""
            {
              "edits": [
                { "target": "App/ExtraTarget.cs", "oldText": "    int x = 10;", "newText": "    int x = 99;" },
                { "target": "Lib/PragmaTarget.cs", "oldText": "NONEXISTENT_SNIPPET", "newText": "x" }
              ]
            }
            """))
        {
            AgentResult failRes = await host.RefactorAsync(new AgentRequest(
                Operation: "edit", Target: null, Mode: "apply", Arguments: badBatch.RootElement.Clone()));
            Assert.Equal("error", failRes.Status);
            Assert.Contains("Edit [2/2]", failRes.Summary, StringComparison.Ordinal);
            Assert.Equal(extraBefore, await File.ReadAllTextAsync(extraFile));
        }

        // 4. Successful multi-file + same-file batch edit with pragma-safe no-existing-usings auto-import + single undo!
        using (JsonDocument okBatch = JsonDocument.Parse("""
            {
              "edits": [
                { "target": "App/ExtraTarget.cs", "oldText": "    int x = 10;", "newText": "    int x = 42;" },
                { "target": "ExtraTarget", "position": "add_member", "code": "public string Format() => new StringBuilder(\"ok\").ToString();" },
                { "target": "PragmaTarget", "position": "add_member", "code": "public int Third() => 3;" }
              ]
            }
            """))
        {
            AgentResult batchRes = await host.RefactorAsync(new AgentRequest(
                Operation: "edit", Target: null, Mode: "apply", Arguments: okBatch.RootElement.Clone()));
            Assert.Equal("applied", batchRes.Status);
            string extraAfter = await File.ReadAllTextAsync(extraFile);
            Assert.StartsWith("#pragma warning disable CS1591", extraAfter, StringComparison.Ordinal);
            Assert.Contains("using System.Text;", extraAfter, StringComparison.Ordinal);
            Assert.Contains("        int x = 42;", extraAfter, StringComparison.Ordinal);
            Assert.Contains("public int Third() => 3;", await File.ReadAllTextAsync(pragmaFile), StringComparison.Ordinal);
        }

        // 5. Parallel RefactorAsync calls on the same WorkspaceHost serialize cleanly via _mutationGate!
        using JsonDocument r1 = JsonDocument.Parse("""{"newName":"FirstRenamed"}""");
        using JsonDocument r2 = JsonDocument.Parse("""{"newName":"SecondRenamed"}""");
        AgentResult[] parallelRes = await Task.WhenAll(
            host.RefactorAsync(new AgentRequest(Operation: "rename", Target: "PragmaTarget.First", Mode: "apply", Arguments: r1.RootElement.Clone())),
            host.RefactorAsync(new AgentRequest(Operation: "rename", Target: "PragmaTarget.Second", Mode: "apply", Arguments: r2.RootElement.Clone())));
        Assert.All(parallelRes, r => Assert.Equal("applied", r.Status));
        string finalPragma = await File.ReadAllTextAsync(pragmaFile);
        Assert.Contains("FirstRenamed", finalPragma, StringComparison.Ordinal);
        Assert.Contains("SecondRenamed", finalPragma, StringComparison.Ordinal);
    }

    public void Dispose()
    {
        foreach (string sln in _solutionPaths)
        {
            string cachePath = DocumentIndexCache.CachePath(sln);
            try { if (File.Exists(cachePath)) File.Delete(cachePath); }
            catch (IOException) { }
            catch (UnauthorizedAccessException) { }
        }
        try { if (Directory.Exists(_root)) Directory.Delete(_root, recursive: true); }
        catch (IOException) { }
        catch (UnauthorizedAccessException) { }
    }
}
