#pragma warning disable CS1591 // Test fixtures are executable contracts, not public library API.
using System.Diagnostics;
using System.Text.Json;
using Xunit;

namespace Semantic.Core.Tests;

public sealed class SemanticEditBatchAndHintTests : IAsyncLifetime
{
    private string _root = null!;
    private WorkspaceHost _host = null!;

    public async Task InitializeAsync()
    {
        _root = Path.Combine(Path.GetTempPath(), "semantic-edit-b1b", Guid.NewGuid().ToString("N"));
        Directory.CreateDirectory(_root);
        await File.WriteAllTextAsync(Path.Combine(_root, "Fixture.csproj"),
            "<Project Sdk=\"Microsoft.NET.Sdk\"><PropertyGroup><TargetFramework>net8.0</TargetFramework><RootNamespace>Fixture</RootNamespace></PropertyGroup></Project>");
        await File.WriteAllTextAsync(Path.Combine(_root, "Worker.cs"),
            "namespace Fixture;\n" +
            "public class Worker\n" +
            "{\n" +
            "    public int Alpha() => 1;\n" +
            "    public int Beta() => 2;\n" +
            "}\n");
        await File.WriteAllTextAsync(Path.Combine(_root, "Notes.cs"),
            "namespace Fixture;\n" +
            "public class Notes\n" +
            "{\n" +
            "    public int BaseLine() => 10;\n" +
            "}\n");
        await File.WriteAllTextAsync(Path.Combine(_root, "Calc.cs"),
            "namespace Fixture;\n" +
            "public class Calc\n" +
            "{\n" +
            "    public int ComputeSum(int leftVal, int rightVal)\n" +
            "    {\n" +
            "        return leftVal + rightVal;\n" +
            "    }\n\n" +
            "    public int ComputeDiff(int lhs, int rhs)\n" +
            "    {\n" +
            "        return lhs - rhs;\n" +
            "    }\n" +
            "}\n");
        await File.WriteAllTextAsync(Path.Combine(_root, "Other.cs"),
            "namespace Fixture;\npublic class Other { public int Get() => 1; }\n");
        await File.WriteAllTextAsync(Path.Combine(_root, "Fixture.sln"),
            "Microsoft Visual Studio Solution File, Format Version 12.00\r\n" +
            "# Visual Studio Version 17\r\n" +
            "Project(\"{FAE04EC0-301F-11D3-BF4B-00C04F79EFBC}\") = \"Fixture\", \"Fixture.csproj\", \"{11111111-1111-1111-1111-111111111111}\"\r\n" +
            "EndProject\r\nGlobal\r\n" +
            "GlobalSection(SolutionConfigurationPlatforms) = preSolution\r\n" +
            "Debug|Any CPU = Debug|Any CPU\r\nEndGlobalSection\r\n" +
            "GlobalSection(ProjectConfigurationPlatforms) = postSolution\r\n" +
            "{11111111-1111-1111-1111-111111111111}.Debug|Any CPU.ActiveCfg = Debug|Any CPU\r\n" +
            "{11111111-1111-1111-1111-111111111111}.Debug|Any CPU.Build.0 = Debug|Any CPU\r\n" +
            "EndGlobalSection\r\nEndGlobal\r\n");

        _host = await WorkspaceHost.LoadAsync(Path.Combine(_root, "Fixture.sln"), "Debug");
    }

    public Task DisposeAsync()
    {
        _host.Dispose();
        string cachePath = Indexing.DocumentIndexCache.CachePath(Path.Combine(_root, "Fixture.sln"));
        try
        {
            if (File.Exists(cachePath)) File.Delete(cachePath);
        }
        catch (Exception ex) when (ex is IOException or UnauthorizedAccessException)
        {
            Trace.TraceWarning($"Ignoring cache cleanup failure: {ex.Message}");
        }
        try
        {
            if (Directory.Exists(_root)) Directory.Delete(_root, recursive: true);
        }
        catch (Exception ex) when (ex is IOException or UnauthorizedAccessException)
        {
            Trace.TraceWarning($"Ignoring temp dir cleanup failure: {ex.Message}");
        }
        return Task.CompletedTask;
    }

    private static JsonElement Arguments(string json)
    {
        using JsonDocument document = JsonDocument.Parse(json);
        return document.RootElement.Clone();
    }

    [Fact]
    public async Task MixedBatchSupportsSymbolAndRangePositionsAndNewBatchFileSymbolWithoutTopTarget()
    {
        JsonElement args = Arguments("""
        {
          "autoImport": false,
          "verify": false,
          "edits": [
            { "target": "Worker.cs::Worker.Alpha", "position": "replace", "code": "public int Alpha() => 11;" },
            { "target": "Worker.cs::Worker", "position": "add_member", "code": "public int Gamma() => 33;" },
            { "target": "Notes.cs:4-4", "position": "insert_after", "code": "public int AfterLine() => 20;" },
            { "target": "Notes.cs:4-4", "position": "insert_before", "code": "public int BeforeLine() => 5;" },
            { "target": "Worker.cs:1-1", "position": "replace", "code": "namespace Fixture;" },
            { "target": "Helper.cs", "create": true, "code": "namespace Fixture;\npublic class Helper\n{\n    public int Help() => 1;\n}\n" },
            { "target": "Helper.cs::Helper.Help", "position": "replace", "code": "public int Help() => 99;" },
            { "target": "Other.cs", "oldText": "public int Get() => 1;", "newText": "public int Get() => 42;" }
          ]
        }
        """);

        AgentResult previewRes = await _host.RefactorAsync(new AgentRequest(
            Operation: "edit",
            Target: null,
            Mode: "preview",
            Arguments: args));
        Assert.Equal("ok", previewRes.Status);
        Assert.DoesNotContain("Gamma", await File.ReadAllTextAsync(Path.Combine(_root, "Worker.cs")), StringComparison.Ordinal);

        AgentResult res = await _host.RefactorAsync(new AgentRequest(
            Operation: "edit",
            Target: null,
            Mode: "apply",
            Arguments: args));
        Assert.Equal("applied", res.Status);

        string worker = await File.ReadAllTextAsync(Path.Combine(_root, "Worker.cs"));
        Assert.Contains("public int Alpha() => 11;", worker, StringComparison.Ordinal);
        Assert.Contains("public int Gamma() => 33;", worker, StringComparison.Ordinal);
        Assert.DoesNotContain("Alpha() => 1;", worker, StringComparison.Ordinal);

        string notes = await File.ReadAllTextAsync(Path.Combine(_root, "Notes.cs"));
        int beforeIdx = notes.IndexOf("BeforeLine", StringComparison.Ordinal);
        int baseIdx = notes.IndexOf("BaseLine", StringComparison.Ordinal);
        int afterIdx = notes.IndexOf("AfterLine", StringComparison.Ordinal);
        Assert.True(beforeIdx >= 0 && baseIdx > beforeIdx && afterIdx > baseIdx, $"Unexpected Notes.cs layout:\n{notes}");

        string helper = await File.ReadAllTextAsync(Path.Combine(_root, "Helper.cs"));
        Assert.Contains("public int Help() => 99;", helper, StringComparison.Ordinal);

        string other = await File.ReadAllTextAsync(Path.Combine(_root, "Other.cs"));
        Assert.Contains("public int Get() => 42;", other, StringComparison.Ordinal);

        // Also verify file:start-end with position='add_member'.
        AgentResult addViaRange = await _host.RefactorAsync(new AgentRequest(
            Operation: "edit",
            Target: null,
            Mode: "apply",
            Arguments: Arguments("""
            {
              "autoImport": false,
              "verify": false,
              "edits": [
                { "target": "Other.cs:2-2", "position": "add_member", "code": "public int Extra() => 7;" }
              ]
            }
            """)));
        Assert.Equal("applied", addViaRange.Status);
        string otherUpdated = await File.ReadAllTextAsync(Path.Combine(_root, "Other.cs"));
        Assert.Contains("public int Extra() => 7;", otherUpdated, StringComparison.Ordinal);
    }

    [Fact]
    public async Task OldTextMissEmitsNearestSymbolLineHintAndGenericTips()
    {
        AgentResult fuzzyMiss = await _host.RefactorAsync(new AgentRequest(
            Operation: "edit",
            Target: "Calc.cs",
            Mode: "apply",
            Arguments: Arguments("""
            {
              "oldText": "return leftVal + rightVal + missing;",
              "newText": "return leftVal + rightVal;"
            }
            """)));
        Assert.Equal("error", fuzzyMiss.Status);
        Assert.Contains("Tip: if you are replacing a whole symbol, use target=\"Calc.cs::Calc.ComputeSum\", position=\"replace\", code=... (no oldText needed).", fuzzyMiss.Summary, StringComparison.Ordinal);

        AgentResult lineHintMiss = await _host.RefactorAsync(new AgentRequest(
            Operation: "edit",
            Target: "Calc.cs",
            Mode: "apply",
            Arguments: Arguments("""
            {
              "oldText": "completelyUnrelatedTokenXyz",
              "newText": "ignored",
              "lineHint": 11
            }
            """)));
        Assert.Equal("error", lineHintMiss.Status);
        Assert.Contains("Tip: if you are replacing a whole symbol, use target=\"Calc.cs::Calc.ComputeDiff\", position=\"replace\", code=... (no oldText needed).", lineHintMiss.Summary, StringComparison.Ordinal);

        AgentResult genericMiss = await _host.RefactorAsync(new AgentRequest(
            Operation: "edit",
            Target: "Calc.cs",
            Mode: "apply",
            Arguments: Arguments("""
            {
              "oldText": "completelyUnrelatedTokenXyz",
              "newText": "ignored"
            }
            """)));
        Assert.Equal("error", genericMiss.Status);
        Assert.Contains("Tip: if you are replacing a whole symbol, use target=\"Calc.cs::<symbol>\", position=\"replace\", code=... (no oldText needed).", genericMiss.Summary, StringComparison.Ordinal);
    }

    [Fact]
    public async Task SymbolSearchPopulatesEndLineOnSourceHits()
    {
        AgentResult search = await _host.SearchAsync(new AgentRequest(Query: "ComputeSum", Kind: "symbol", Limit: 10));
        Assert.Equal("ok", search.Status);
        IEnumerable<SymbolHit> hits = Assert.IsAssignableFrom<IEnumerable<SymbolHit>>(search.Data);
        SymbolHit hit = Assert.Single(hits, h => h.Name.Contains(".ComputeSum(", StringComparison.Ordinal));
        Assert.Equal(4, hit.Line);
        Assert.True(hit.EndLine >= 7, $"Expected EndLine >= 7, got {hit.EndLine}");
    }
}
#pragma warning restore CS1591
