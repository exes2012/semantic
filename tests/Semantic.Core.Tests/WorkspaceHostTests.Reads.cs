#pragma warning disable CS1591 // Test fixtures are executable contracts, not public library API.
using System.Text.Json;
using Xunit;

namespace Semantic.Core.Tests;

public sealed partial class WorkspaceHostTests
{
    [Fact]
    public async Task OutlineIncludesFieldsAndSemanticRelationsAreDistinct()
    {
        AgentResult outline = await _host.ReadAsync(new AgentRequest(Target: "Calculator.cs", View: "outline"));
        string outlineJson = JsonSerializer.Serialize(outline.Data);
        Assert.Contains("DefaultValue", outlineJson);

        AgentResult addSearch = await _host.SearchAsync(new AgentRequest(Query: "Add", Kind: "symbol"));
        SymbolHit add = Assert.IsAssignableFrom<IEnumerable<SymbolHit>>(addSearch.Data)
            .Single(h => h.Name.StartsWith("Fixture.Calculator.Add", StringComparison.Ordinal));
        AgentResult callers = await _host.ReadAsync(new AgentRequest(Target: add.Handle, View: "callers"));
        Assert.Contains("Twice", JsonSerializer.Serialize(callers.Data));

        AgentResult calculatorSearch = await _host.SearchAsync(new AgentRequest(Query: "Calculator", Kind: "symbol"));
        SymbolHit calculator = Assert.IsAssignableFrom<IEnumerable<SymbolHit>>(calculatorSearch.Data)
            .Single(h => h.Name == "Fixture.Calculator");
        AgentResult hierarchy = await _host.ReadAsync(new AgentRequest(Target: calculator.Handle, View: "hierarchy"));
        string hierarchyJson = JsonSerializer.Serialize(hierarchy.Data);
        Assert.Contains("AdvancedCalculator", hierarchyJson);
    }

    [Fact]
    public async Task FileOutlineSupportsSinceVersionAndReferencesCarryContainingHandles()
    {
        AgentResult first = await _host.ReadAsync(new AgentRequest(Target: "Calculator.cs", View: "outline"));
        Assert.NotNull(first.Version?.Document);
        AgentResult unchanged = await _host.ReadAsync(new AgentRequest(Target: "Calculator.cs", View: "outline",
            SinceVersion: first.Version!.Document));
        Assert.Equal("unchanged", unchanged.Status);

        AgentResult addSearch = await _host.SearchAsync(new AgentRequest(Query: "Add", Kind: "symbol"));
        SymbolHit add = Assert.IsAssignableFrom<IEnumerable<SymbolHit>>(addSearch.Data)
            .Single(h => h.Name.StartsWith("Fixture.Calculator.Add", StringComparison.Ordinal));
        AgentResult references = await _host.ReadAsync(new AgentRequest(Target: add.Handle, View: "references"));
        IEnumerable<ReferenceHit> hits = Assert.IsAssignableFrom<IEnumerable<ReferenceHit>>(references.Data);
        Assert.Contains(hits, hit => hit.ContainingSymbol?.Contains("Twice", StringComparison.Ordinal) == true &&
            hit.ContainingHandle?.StartsWith("sym:", StringComparison.Ordinal) == true);
    }
}

public sealed partial class WorkspaceHostExtendedReadOnlyTests
{
    private static readonly int[] _expectedPageReturns = [50, 50, 20];

    [Fact]
    public async Task ReferencesReportTotalAndTruncationInsteadOfSilentCap()
    {
        SymbolHit target = await FindSymbol("Ping", h => h.Name.StartsWith("Fixture.ManyReferences.Ping", StringComparison.Ordinal));

        AgentResult result = await _host.ReadAsync(new AgentRequest(Target: target.Handle, View: "references", Limit: 50));
        ResultPage<ReferenceHit> page = Assert.IsType<ResultPage<ReferenceHit>>(result.Data);

        Assert.Equal(50, page.Returned);
        Assert.Equal(120, page.Total);
        Assert.True(page.Truncated);
        Assert.Equal(50, page.NextOffset);
    }

    [Fact]
    public async Task ReferencePagesAreDisjointAndCoverTheTotal()
    {
        SymbolHit target = await FindSymbol("Ping", h => h.Name.StartsWith("Fixture.ManyReferences.Ping", StringComparison.Ordinal));
        var pages = new List<ResultPage<ReferenceHit>>();
        for (int offset = 0; offset < 120; offset += 50)
        {
            AgentResult result = await _host.ReadAsync(new AgentRequest(Target: target.Handle, View: "references",
                Limit: 50, Offset: offset));
            pages.Add(Assert.IsType<ResultPage<ReferenceHit>>(result.Data));
        }

        Assert.Equal(_expectedPageReturns, pages.Select(page => page.Returned));
        Assert.Equal(120, pages[0].Total);
        Assert.Equal(120, pages[1].Total);
        Assert.Equal(120, pages[2].Total);
        Assert.Equal(120, pages.SelectMany(page => page.Items).Select(hit => $"{hit.File}:{hit.Line}").Distinct().Count());
        Assert.True(pages[0].Truncated);
        Assert.True(pages[1].Truncated);
        Assert.False(pages[2].Truncated);
    }

    [Fact]
    public async Task BudgetClippingReducesItemsAndAlwaysReturnsValidJson()
    {
        AgentResult result = await _host.ReadAsync(new AgentRequest(Target: "BudgetCorpus.cs", View: "outline", Budget: 1));
        using JsonDocument data = JsonDocument.Parse(JsonSerializer.Serialize(result.Data));

        Assert.True(data.RootElement.GetProperty("truncated").GetBoolean());
        Assert.True(data.RootElement.GetProperty("returned").GetInt32() < data.RootElement.GetProperty("total").GetInt32());
    }

    [Fact]
    public async Task ReadServesXamlAndProjectFilesWithVersions()
    {
        AgentResult xaml = await _host.ReadAsync(new AgentRequest(Target: "View.xaml"));
        AgentResult project = await _host.ReadAsync(new AgentRequest(Target: "Fixture.csproj"));

        Assert.Equal("ok", xaml.Status);
        Assert.Equal("ok", project.Status);
        Assert.NotNull(xaml.Version?.Document);
        Assert.NotNull(project.Version?.Document);
        Assert.Contains("Window", JsonSerializer.Serialize(xaml.Data));
        Assert.Contains("TargetFramework", JsonSerializer.Serialize(project.Data));

        AgentResult unchanged = await _host.ReadAsync(new AgentRequest(Target: "View.xaml",
            SinceVersion: xaml.Version!.Document));
        Assert.Equal("unchanged", unchanged.Status);
    }
}

public sealed class WorkspaceHostUndoConcurrencyTests : WorkspaceHostIsolatedBase
{
    [Fact]
    public async Task UndoRestoresLastCommitButRejectsConcurrentChanges()
    {
        SymbolHit add = await FindSymbol("Add", h => h.Name.StartsWith("Fixture.Calculator.Add", StringComparison.Ordinal));
        using JsonDocument json = JsonDocument.Parse("{\"newName\":\"Sum\"}");
        AgentResult preview = await _host.RefactorAsync(new AgentRequest(Operation: "rename", Target: add.Handle,
            Arguments: json.RootElement.Clone()));
        string tx = Assert.IsType<RefactorPreview>(preview.Data).Transaction;
        Assert.Equal("applied", (await _host.RefactorAsync(new AgentRequest(Operation: "commit", Target: tx))).Status);
        Assert.Equal("undone", (await _host.RefactorAsync(new AgentRequest(Operation: "undo", Target: tx))).Status);
        Assert.Contains("Add", await File.ReadAllTextAsync(Path.Combine(_root, "Calculator.cs")));

        add = await FindSymbol("Add", h => h.Name.StartsWith("Fixture.Calculator.Add", StringComparison.Ordinal));
        preview = await _host.RefactorAsync(new AgentRequest(Operation: "rename", Target: add.Handle,
            Arguments: json.RootElement.Clone()));
        tx = Assert.IsType<RefactorPreview>(preview.Data).Transaction;
        Assert.Equal("applied", (await _host.RefactorAsync(new AgentRequest(Operation: "commit", Target: tx))).Status);
        await File.AppendAllTextAsync(Path.Combine(_root, "Calculator.cs"), " // another agent");
        AgentResult rejected = await _host.RefactorAsync(new AgentRequest(Operation: "undo", Target: tx));
        Assert.Equal("error", rejected.Status);
        Assert.Contains("another agent", await File.ReadAllTextAsync(Path.Combine(_root, "Calculator.cs")));
    }
}

public sealed class WorkspaceHostCommitConcurrencyTests : WorkspaceHostIsolatedBase
{
    [Fact]
    public async Task CommitRejectsExternalConcurrentEdit()
    {
        AgentResult search = await _host.SearchAsync(new AgentRequest(Query: "Add", Kind: "symbol"));
        SymbolHit hit = Assert.IsAssignableFrom<IEnumerable<SymbolHit>>(search.Data)
            .Single(h => h.Name.StartsWith("Fixture.Calculator.Add", StringComparison.Ordinal));
        using JsonDocument json = JsonDocument.Parse("{\"newName\":\"Sum\"}");
        AgentResult preview = await _host.RefactorAsync(new AgentRequest(Operation: "rename", Target: hit.Handle,
            Arguments: json.RootElement.Clone()));
        string tx = Assert.IsType<RefactorPreview>(preview.Data).Transaction;
        await File.AppendAllTextAsync(Path.Combine(_root, "Calculator.cs"), " // external");

        AgentResult commit = await _host.RefactorAsync(new AgentRequest(Operation: "commit", Target: tx));
        Assert.Equal("error", commit.Status);
        Assert.Contains("external", await File.ReadAllTextAsync(Path.Combine(_root, "Calculator.cs")));
    }
}

public sealed class WorkspaceHostSearchTotalsTests : WorkspaceHostIsolatedBase
{
    [Fact]
    public async Task SearchReportsTotalMatchesBeyondLimit()
    {
        string path = Path.Combine(_root, "SearchCorpus.cs");
        string source = "namespace Fixture;\n" + string.Join('\n', Enumerable.Range(0, 120)
            .Select(index => $"// needle {index}\npublic sealed class NeedleType{index} {{ public int Value => {index}; }}"));
        await File.WriteAllTextAsync(path, source);
        _host.ReloadFromDisk(path);

        AgentResult file = await _host.SearchAsync(new AgentRequest(Query: ".cs", Kind: "file", Limit: 1));
        AgentResult text = await _host.SearchAsync(new AgentRequest(Query: "needle", Kind: "text", Limit: 50));
        AgentResult regex = await _host.SearchAsync(new AgentRequest(Query: "needle", Kind: "regex", Limit: 50));
        AgentResult symbol = await _host.SearchAsync(new AgentRequest(Query: "NeedleType", Kind: "symbol", Limit: 50));

        AssertSearchPage(file, 1, 2);
        AssertSearchPage(text, 50, 120);
        AssertSearchPage(regex, 50, 120);
        AssertSearchPage(symbol, 50, 120);

        static void AssertSearchPage(AgentResult result, int returned, int minimumTotal)
        {
            using JsonDocument data = JsonDocument.Parse(JsonSerializer.Serialize(result.Data));
            Assert.Equal(returned, data.RootElement.GetProperty("returned").GetInt32());
            Assert.True(data.RootElement.GetProperty("total").GetInt32() >= minimumTotal);
            Assert.True(data.RootElement.GetProperty("truncated").GetBoolean());
        }
    }
}

#pragma warning restore CS1591
