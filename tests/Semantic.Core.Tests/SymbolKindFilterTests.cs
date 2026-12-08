#pragma warning disable CS1591 // Test fixtures are executable contracts, not public library API.
using Semantic.Core.Analysis;
using Microsoft.CodeAnalysis;
using Microsoft.CodeAnalysis.CSharp;
using Xunit;

namespace Semantic.Core.Tests;

public sealed class SymbolKindFilterTests
{
    private static readonly Compilation _compilation = CSharpCompilation.Create("kinds",
        [CSharpSyntaxTree.ParseText("class C { C() {} void M() {} int P { get; set; } } interface I {} record R; enum E { A }")],
        [MetadataReference.CreateFromFile(typeof(object).Assembly.Location)]);

    [Theory]
    [InlineData("C", "class", true)]
    [InlineData("C", "NamedType", true)]
    [InlineData("C", "interface", false)]
    [InlineData("I", "interface", true)]
    [InlineData("R", "record", true)]
    [InlineData("R", "class", true)]
    [InlineData("E", "enum", true)]
    [InlineData("C", "type", true)]
    public void MatchesCSharpWordsAndRoslynNames(string type, string kind, bool expected) =>
        Assert.Equal(expected, SymbolKindFilter.Matches(_compilation.GetTypeByMetadataName(type)!,
            new HashSet<string>([kind], StringComparer.OrdinalIgnoreCase)));

    [Fact]
    public void SeparatesConstructorsFromMethodsOnlyWhenAsked()
    {
        INamedTypeSymbol type = _compilation.GetTypeByMetadataName("C")!;
        IMethodSymbol constructor = type.InstanceConstructors.Single();
        var constructors = new HashSet<string>(["constructor"], StringComparer.OrdinalIgnoreCase);
        Assert.True(SymbolKindFilter.Matches(constructor, constructors));
        Assert.False(SymbolKindFilter.Matches(type.GetMembers("M").Single(), constructors));
        Assert.True(SymbolKindFilter.Matches(type.GetMembers("P").Single(), new HashSet<string>(["property"], StringComparer.OrdinalIgnoreCase)));
    }

    [Fact]
    public void ValidateNamesTheAcceptedKinds()
    {
        Assert.Null(SymbolKindFilter.Validate(["class", "Method", "NamedType"]));
        Assert.Contains("'klass'", SymbolKindFilter.Validate(["klass"]), StringComparison.Ordinal);
    }
}
