#pragma warning disable CS1591 // Test fixtures are executable contracts, not public library API.
using Xunit;

namespace Semantic.Core.Tests;

public sealed class AgentResultNextTests
{
    [Fact]
    public void WithNextAttachesTheSuggestions()
    {
        AgentResult result = new AgentResult("ok", "done")
            .WithNext("verify diagnostics --offset 100");

        Assert.NotNull(result.Next);
        Assert.Equal("verify diagnostics --offset 100", Assert.Single(result.Next!));
    }

    [Fact]
    public void WithNextOnNoActionsLeavesTheResultUntouched()
    {
        var original = new AgentResult("ok", "done");

        Assert.Null(original.WithNext().Next);
    }

    [Fact]
    public void ErrorResultsStillCarryRecoveryActions()
    {
        AgentResult result = AgentResult.Error("no solution loaded", "workspace open <path>");

        Assert.Equal("workspace open <path>", Assert.Single(result.Next!));
    }
}

#pragma warning restore CS1591
