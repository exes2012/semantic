#pragma warning disable CS1591 // Test fixtures are executable contracts, not public library API.
using System.Text.Json;
using Xunit;

namespace Semantic.Core.Tests;

public sealed partial class WorkspaceHostTests
{
    [Fact]
    public async Task SymbolSearchSupportsStructuredFiltersAndResultPages()
    {
        AgentResult byKind = await _host.SearchAsync(new AgentRequest(Query: "Add", Kind: "symbol",
            Arguments: Arguments("{\"symbolKinds\":[\"Method\"],\"project\":\"Fixture\"}")));
        ResultPage<SymbolHit> kindPage = Assert.IsType<ResultPage<SymbolHit>>(byKind.Data);
        Assert.NotEmpty(kindPage.Items);
        Assert.All(kindPage.Items, hit => Assert.Equal("Method", hit.Kind));

        AgentResult byPath = await _host.SearchAsync(new AgentRequest(Query: "Feature", Kind: "symbol",
            Arguments: Arguments("{\"path\":\"Features/**\",\"symbolKinds\":[\"NamedType\"]}")));
        ResultPage<SymbolHit> pathPage = Assert.IsType<ResultPage<SymbolHit>>(byPath.Data);
        Assert.Contains(pathPage.Items, hit => hit.Name.EndsWith("Feature", StringComparison.Ordinal));
        Assert.All(pathPage.Items, hit => Assert.StartsWith("Features/", hit.File, StringComparison.Ordinal));

        AgentResult implementation = await _host.SearchAsync(new AgentRequest(Query: "Calculator", Kind: "symbol",
            Arguments: Arguments("{\"implements\":\"Fixture.ICalculator\"}")));
        ResultPage<SymbolHit> implementationPage = Assert.IsType<ResultPage<SymbolHit>>(implementation.Data);
        Assert.Contains(implementationPage.Items, hit => hit.Name == "Fixture.Calculator");
        Assert.DoesNotContain(implementationPage.Items, hit => hit.Name == "Fixture.Other");

        AgentResult bareName = await _host.SearchAsync(new AgentRequest(Query: "Calculator", Kind: "symbol",
            Arguments: Arguments("{\"implements\":\"ICalculator\"}")));
        ResultPage<SymbolHit> bareNamePage = Assert.IsType<ResultPage<SymbolHit>>(bareName.Data);
        Assert.Contains(bareNamePage.Items, hit => hit.Name == "Fixture.Calculator");
        Assert.DoesNotContain(bareNamePage.Items, hit => hit.Name == "Fixture.Other");
    }

    [Fact]
    public async Task FilteredSearchNeverFallsBackToLibraryTypes()
    {
        AgentResult result = await _host.SearchAsync(new AgentRequest(Query: "String", Kind: "symbol",
            Arguments: Arguments("{\"symbolKinds\":[\"NamedType\"]}")));
        ResultPage<SymbolHit> page = Assert.IsType<ResultPage<SymbolHit>>(result.Data);
        Assert.DoesNotContain(page.Items, hit => hit.File.StartsWith('['));
    }

    [Fact]
    public async Task SymbolSearchFindsAttributesAccessibilityModifiersGlobsAndRanksExactNames()
    {
        AgentResult attribute = await _host.SearchAsync(new AgentRequest(Query: "AddWorks", Kind: "symbol",
            Arguments: Arguments("{\"withAttribute\":\"Fact\",\"symbolKinds\":[\"Method\"]}")));
        ResultPage<SymbolHit> attributePage = Assert.IsType<ResultPage<SymbolHit>>(attribute.Data);
        Assert.Contains(attributePage.Items, hit => hit.Name.StartsWith("Fixture.CalculatorTests.AddWorks", StringComparison.Ordinal));

        AgentResult fullAttribute = await _host.SearchAsync(new AgentRequest(Query: "AddWorks", Kind: "symbol",
            Arguments: Arguments("{\"withAttribute\":\"FactAttribute\"}")));
        Assert.NotEmpty(Assert.IsType<ResultPage<SymbolHit>>(fullAttribute.Data).Items);

        AgentResult modifier = await _host.SearchAsync(new AgentRequest(Query: "DefaultValue", Kind: "symbol",
            Arguments: Arguments("{\"symbolKinds\":[\"Field\"],\"accessibility\":[\"Public\"],\"modifiers\":[\"const\"]}")));
        Assert.Contains(Assert.IsType<ResultPage<SymbolHit>>(modifier.Data).Items,
            hit => hit.Name.EndsWith("DefaultValue", StringComparison.Ordinal));

        AgentResult glob = await _host.SearchAsync(new AgentRequest(Query: "Feature", Kind: "symbol",
            Arguments: Arguments("{\"name\":\"Feat*\",\"path\":\"Features/**\"}")));
        Assert.NotEmpty(Assert.IsType<ResultPage<SymbolHit>>(glob.Data).Items);

        ResultPage<SymbolHit> ranked = Assert.IsType<ResultPage<SymbolHit>>(
            (await _host.SearchAsync(new AgentRequest(Query: "Add", Kind: "symbol"))).Data);
        Assert.StartsWith("Fixture.Calculator.Add", ranked.Items[0].Name, StringComparison.Ordinal);

        AgentResult rejected = await _host.SearchAsync(new AgentRequest(Query: "Add", Kind: "symbol",
            Arguments: Arguments("{\"unknownFilter\":true}")));
        Assert.Equal("error", rejected.Status);
        Assert.Contains("unknownFilter", rejected.Summary, StringComparison.Ordinal);
    }

    [Fact]
    public async Task TextSearchRanksGroupsAndReadsNonCSharpFiles()
    {
        string path = Path.Combine(_root, "TextHits.cs");
        await File.WriteAllTextAsync(path, """
namespace Fixture;
public static class TextHits
{
    public static string needle = "needle";
    public static string needles = "needles";
    public static string One() => needle;
    public static string Two() => needle;
    public static string Three() => needle;
    public static string Four() => needle;
}
""");
        await File.WriteAllTextAsync(Path.Combine(_root, "View.xaml"), "<Window><TextBlock Text=\"xaml-only-token\" /></Window>");
        _host.ReloadFromDisk(path);

        AgentResult groupedResult = await _host.SearchAsync(new AgentRequest(Query: "needle", Kind: "text",
            Arguments: Arguments("{\"maxPerFile\":2,\"contextLines\":1}")));
        ResultPage<object> grouped = Assert.IsType<ResultPage<object>>(groupedResult.Data);
        JsonElement groups = JsonSerializer.SerializeToElement(grouped.Items);
        JsonElement textGroup = Assert.Single(groups.EnumerateArray());
        Assert.Equal(6, textGroup.GetProperty("totalInFile").GetInt32());
        Assert.Equal(4, textGroup.GetProperty("hiddenInFile").GetInt32());
        Assert.Equal(2, textGroup.GetProperty("hits").GetArrayLength());
        Assert.True(textGroup.GetProperty("hits")[0].GetProperty("contextBefore").GetArrayLength() <= 1);

        AgentResult xamlResult = await _host.SearchAsync(new AgentRequest(Query: "xaml-only-token", Kind: "text",
            Arguments: Arguments("{\"extensions\":[\"xaml\"]}")));
        ResultPage<object> xaml = Assert.IsType<ResultPage<object>>(xamlResult.Data);
        Assert.NotEmpty(xaml.Items);
        Assert.Contains("View.xaml", JsonSerializer.Serialize(xaml.Items), StringComparison.Ordinal);

        AgentResult productionResult = await _host.SearchAsync(new AgentRequest(Query: "Add", Kind: "text",
            Arguments: Arguments("{\"wholeWord\":true}")));
        ResultPage<object> production = Assert.IsType<ResultPage<object>>(productionResult.Data);
        JsonElement productionGroups = JsonSerializer.SerializeToElement(production.Items);
        Assert.Contains("Calculator.cs", productionGroups[0].GetProperty("file").GetString(), StringComparison.Ordinal);
    }

    [Fact]
    public async Task TextSearchUsesFiveHitsPerFileWhenOptionsOmitMaxPerFile()
    {
        string path = Path.Combine(_root, "DefaultTextLimit.cs");
        await File.WriteAllTextAsync(path, """
namespace Fixture;
public static class DefaultTextLimit
{
    public static string One() => "default-token";
    public static string Two() => "default-token";
    public static string Three() => "default-token";
    public static string Four() => "default-token";
    public static string Five() => "default-token";
    public static string Six() => "default-token";
}
""");
        _host.ReloadFromDisk(path);

        AgentResult result = await _host.SearchAsync(new AgentRequest(Query: "default-token", Kind: "text",
            Arguments: Arguments("{}")));
        ResultPage<object> page = Assert.IsType<ResultPage<object>>(result.Data);

        Assert.Equal(5, page.Items.Count);
    }

    [Fact]
    public async Task GraphViewsTraverseTransitivelyFindPathsAndReportImpact()
    {
        SymbolHit add = await FindSymbol("Add", hit => hit.Name.StartsWith("Fixture.Calculator.Add", StringComparison.Ordinal));
        SymbolHit twice = await FindSymbol("Twice", hit => hit.Name.StartsWith("Fixture.AdvancedCalculator.Twice", StringComparison.Ordinal));
        SymbolHit quad = await FindSymbol("Quad", hit => hit.Name.StartsWith("Fixture.AdvancedCalculator.Quad", StringComparison.Ordinal));
        ResultPage<object> depthOne = Assert.IsType<ResultPage<object>>((await _host.ReadAsync(new AgentRequest(
            Target: add.Id, View: "callers", Arguments: Arguments("{\"depth\":1}")))).Data);
        JsonElement one = JsonSerializer.SerializeToElement(depthOne.Items);
        Assert.Contains(one.EnumerateArray(), item => item.GetProperty("id").GetString() == twice.Id && item.GetProperty("distance").GetInt32() == 1);
        Assert.DoesNotContain(one.EnumerateArray(), item => item.GetProperty("id").GetString() == quad.Id);

        ResultPage<object> depthTwo = Assert.IsType<ResultPage<object>>((await _host.ReadAsync(new AgentRequest(
            Target: add.Id, View: "callers", Arguments: Arguments("{\"depth\":2}")))).Data);
        JsonElement two = JsonSerializer.SerializeToElement(depthTwo.Items);
        Assert.Contains(two.EnumerateArray(), item => item.GetProperty("id").GetString() == quad.Id && item.GetProperty("distance").GetInt32() == 2);

        ResultPage<object> path = Assert.IsType<ResultPage<object>>((await _host.ReadAsync(new AgentRequest(
            Target: quad.Id, View: "path", Arguments: Arguments("{\"to\":\"" + add.Id + "\"}")))).Data);
        JsonElement chain = JsonSerializer.SerializeToElement(path.Items);
        Assert.Equal(new[] { quad.Id, twice.Id, add.Id }, chain.EnumerateArray().Select(item => item.GetProperty("id").GetString()).ToArray());

        ResultPage<object> impact = Assert.IsType<ResultPage<object>>((await _host.ReadAsync(new AgentRequest(
            Target: add.Id, View: "impact", Arguments: Arguments("{\"depth\":2}")))).Data);
        JsonElement impactItem = JsonSerializer.SerializeToElement(impact.Items)[0];
        Assert.True(impactItem.TryGetProperty("callers", out _));
        Assert.True(impactItem.TryGetProperty("signatureUsers", out _));
        Assert.True(impactItem.TryGetProperty("relatedTests", out _));
        Assert.True(impactItem.TryGetProperty("affectedProjects", out _));
        Assert.True(impactItem.TryGetProperty("configurations", out _));

        SymbolHit other = await FindSymbol("Get", hit => hit.Name.StartsWith("Fixture.Other.Get", StringComparison.Ordinal));
        ResultPage<object> missingPath = Assert.IsType<ResultPage<object>>((await _host.ReadAsync(new AgentRequest(
            Target: add.Id, View: "path", Arguments: Arguments("{\"to\":\"" + other.Id + "\"}")))).Data);
        Assert.Contains("path not found", JsonSerializer.Serialize(missingPath.Items), StringComparison.OrdinalIgnoreCase);
    }
}
