#pragma warning disable CS1591 // Test fixtures are executable contracts, not public library API.
using Xunit;

namespace Semantic.Core.Tests;

public sealed class TaskContextRankingTests
{
    [Fact]
    public void IdentifiersAreSeparatedFromWordsAndVerbsAreDropped()
    {
        var terms = WorkspaceHost.ExtractTaskTerms("change how MaterialResolver resolves bump maps");

        Assert.Equal(["MaterialResolver"], terms.Identifiers);
        Assert.Contains("resolv", terms.Words);
        Assert.Contains("bump", terms.Words);
        Assert.DoesNotContain("change", terms.Words);
    }

    [Fact]
    public void DottedIdentifiersContributeEachSegment()
    {
        var terms = WorkspaceHost.ExtractTaskTerms("fix MaterialResolver.Resolve and _library");

        Assert.Contains("MaterialResolver", terms.Identifiers);
        Assert.Contains("Resolve", terms.Identifiers);
        Assert.Contains("_library", terms.Identifiers);
    }

    [Fact]
    public void TheNamedTypeAndItsMembersOutrankWordOnlyMatches()
    {
        var terms = WorkspaceHost.ExtractTaskTerms("change how MaterialResolver resolves bump maps");

        int type = WorkspaceHost.ScoreTaskSymbol("MaterialResolver", null, terms);
        int member = WorkspaceHost.ScoreTaskSymbol("ApplyBinding", "MaterialResolver", terms);
        int wordOnly = WorkspaceHost.ScoreTaskSymbol("BumpMode", "Unrelated", terms);
        int verbOnly = WorkspaceHost.ScoreTaskSymbol("ChangeSetsController", null, terms);

        Assert.True(type > member);
        Assert.True(member > wordOnly);
        Assert.True(wordOnly > 0);
        Assert.Equal(0, verbOnly);
    }
}
