#pragma warning disable CS1591 // Test fixtures are executable contracts, not public library API.
using Xunit;

namespace Semantic.Core.Tests;

public sealed partial class WorkspaceHostTests
{
    [Fact]
    public async Task ExactTypeHitCarriesTheOtherFilesOfItsFolder()
    {
        var result = await _host.SearchAsync(new AgentRequest(Query: "Calculator", Kind: "symbol",
            Arguments: Arguments("{\"area\":true}")));
        List<SymbolHit> hits = Assert.IsAssignableFrom<IEnumerable<SymbolHit>>(result.Data).ToList();

        SymbolHit calculator = hits.First(hit => hit.Name == "Fixture.Calculator");
        Assert.NotNull(calculator.Area);
        AreaFile tests = Assert.Single(calculator.Area!.Files, file => file.File == "CalculatorTests.cs");
        Assert.Contains(tests.Types, type => type.StartsWith("CalculatorTests (class, ", StringComparison.Ordinal));
        Assert.DoesNotContain(calculator.Area.Files, file => file.File == "Calculator.cs");
        Assert.All(hits.Where(hit => hit != calculator), hit => Assert.Null(hit.Area));
    }

    [Fact]
    public async Task ExactTypeHitHasNoAreaUnlessAsked()
    {
        var result = await _host.SearchAsync(new AgentRequest(Query: "Calculator", Kind: "symbol"));
        List<SymbolHit> hits = Assert.IsAssignableFrom<IEnumerable<SymbolHit>>(result.Data).ToList();

        Assert.Contains(hits, hit => hit.Name == "Fixture.Calculator");
        Assert.All(hits, hit => Assert.Null(hit.Area));
    }
}

public sealed class WorkspaceHostPartialTypeSearchTests : WorkspaceHostIsolatedBase
{
    [Fact]
    public async Task SearchListsEveryFileOfAPartialType()
    {
        string first = Path.Combine(_root, "Split.Core.cs");
        string second = Path.Combine(_root, "Split.Extras.cs");
        await File.WriteAllTextAsync(first, "namespace Fixture; public partial class Split { public int A() => 1; }");
        await File.WriteAllTextAsync(second, "namespace Fixture; public partial class Split { public int B() => 2; }");
        _host.ReloadFromDisk(first);
        _host.ReloadFromDisk(second);

        SymbolHit split = await FindSymbol("Split", hit => hit.Kind == "NamedType" && hit.Name == "Fixture.Split");
        SymbolHit calculator = await FindSymbol("Calculator", hit => hit.Kind == "NamedType" && hit.Name == "Fixture.Calculator");

        Assert.NotNull(split.Parts);
        Assert.Equal(2, split.Parts!.Count);
        Assert.Contains(split.Parts, part => part.EndsWith("Split.Core.cs", StringComparison.Ordinal));
        Assert.Contains(split.Parts, part => part.EndsWith("Split.Extras.cs", StringComparison.Ordinal));
        Assert.Null(calculator.Parts);
    }
}

public sealed class WorkspaceHostAreaDelegateTests : WorkspaceHostIsolatedBase
{
    [Fact]
    public async Task AreaDescribesDelegatesWithoutAMemberCount()
    {
        // Handlers.cs sits next to Calculator.cs in the fixture root, so it is in the same folder.
        string handlers = Path.Combine(_root, "Handlers.cs");
        await File.WriteAllTextAsync(handlers, "namespace Fixture; public delegate int Handler(int x);");
        _host.ReloadFromDisk(handlers);

        var result = await _host.SearchAsync(new AgentRequest(Query: "Calculator", Kind: "symbol",
            Arguments: Arguments("{\"area\":true}")));
        List<SymbolHit> hits = Assert.IsAssignableFrom<IEnumerable<SymbolHit>>(result.Data).ToList();

        SymbolHit calculator = hits.First(hit => hit.Name == "Fixture.Calculator");
        Assert.NotNull(calculator.Area);
        AreaFile handlerFile = Assert.Single(calculator.Area!.Files, file => file.File == "Handlers.cs");
        Assert.Contains("Handler (delegate)", handlerFile.Types);
    }
}

#pragma warning restore CS1591
