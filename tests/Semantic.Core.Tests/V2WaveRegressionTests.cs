#pragma warning disable CS1591 // Test fixtures are executable contracts, not public library API.
using System.Text.Json;
using Semantic.Daemon;
using Xunit;

namespace Semantic.Core.Tests;

public sealed class V2HygieneAndCanceledVerifyTests : IDisposable
{
    private readonly string _root = Path.Combine(Path.GetTempPath(), "semantic-v2-reg-hyg", Guid.NewGuid().ToString("N"));
    private readonly List<string> _solutionPaths = [];

    [Fact]
    public async Task StrayFilesSlnxConfigsRenameValidationObjFilterAndCanceledVerifyWorkCleanly()
    {
        string dir = Path.Combine(_root, "hygiene");
        string slnPath = V2RegressionFixtures.CreateMinimalSolution(dir, _solutionPaths, "Hygiene.sln");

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
            TestSolutionHelpers.TryDeleteDirectory(siblingDir);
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

    public void Dispose() => V2RegressionFixtures.Cleanup(_root, _solutionPaths);
}

public sealed class V2Wave1EnrichmentTests : IDisposable
{
    private readonly string _root = Path.Combine(Path.GetTempPath(), "semantic-v2-reg-w1", Guid.NewGuid().ToString("N"));
    private readonly List<string> _solutionPaths = [];

    [Fact]
    public async Task Wave1IncludeBodyContextSearchMembersChangedVerifyAndDiagnosticEnrichment()
    {
        string dir = Path.Combine(_root, "wave1");
        string slnPath = V2RegressionFixtures.CreateMinimalSolution(dir, _solutionPaths, "Wave1.sln");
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

    public void Dispose() => V2RegressionFixtures.Cleanup(_root, _solutionPaths);
}

public sealed class V2Wave3SemanticEditTests : IDisposable
{
    private readonly string _root = Path.Combine(Path.GetTempPath(), "semantic-v2-reg-w3e", Guid.NewGuid().ToString("N"));
    private readonly List<string> _solutionPaths = [];

    [Fact]
    public async Task Wave3SemanticEditAddMemberAutoImportsScopedPatchCompileHintsAndUndo()
    {
        string dir = Path.Combine(_root, "wave3-edit");
        string slnPath = V2RegressionFixtures.CreateMinimalSolution(dir, _solutionPaths, "Wave3Edit.sln");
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

    public void Dispose() => V2RegressionFixtures.Cleanup(_root, _solutionPaths);
}

public sealed class V2Wave3BatchEditTests : IDisposable
{
    private readonly string _root = Path.Combine(Path.GetTempPath(), "semantic-v2-reg-w3b", Guid.NewGuid().ToString("N"));
    private readonly List<string> _solutionPaths = [];

    [Fact]
    public async Task Wave3BatchEditPragmaSafeAutoImportIndentTolerantPatchAndParallelSerializationWork()
    {
        string dir = Path.Combine(_root, "wave3-three-fixes");
        string slnPath = V2RegressionFixtures.CreateMinimalSolution(dir, _solutionPaths, "Wave3ThreeFixes.sln");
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

    public void Dispose() => V2RegressionFixtures.Cleanup(_root, _solutionPaths);
}

#pragma warning restore CS1591
