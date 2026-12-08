#pragma warning disable CS1591 // Test fixtures are executable contracts, not public library API.
using Xunit;

namespace Semantic.Core.Tests;

public sealed class DiagnosticsPagingTests
{
    [Fact]
    public void APageUnderTheLimitIsNotMarkedTruncated()
    {
        ResultPage<string> page = WorkspaceHost.CreatePageForTest(
            Enumerable.Range(0, 30).Select(index => $"d{index}").ToArray(), 0, 100);

        Assert.False(page.Truncated);
        Assert.Null(page.NextOffset);
        Assert.Equal(30, page.Total);
        Assert.Equal(30, page.Returned);
    }

    [Fact]
    public void APageOverTheLimitReportsTheTotalAndTheNextOffset()
    {
        ResultPage<string> page = WorkspaceHost.CreatePageForTest(
            Enumerable.Range(0, 250).Select(index => $"d{index}").ToArray(), 0, 100);

        Assert.True(page.Truncated);
        Assert.Equal(100, page.NextOffset);
        Assert.Equal(250, page.Total);
        Assert.Equal(100, page.Returned);
    }

    [Fact]
    public void TheFinalPageClosesTheSequence()
    {
        ResultPage<string> page = WorkspaceHost.CreatePageForTest(
            Enumerable.Range(0, 250).Select(index => $"d{index}").ToArray(), 200, 100);

        Assert.False(page.Truncated);
        Assert.Null(page.NextOffset);
        Assert.Equal(50, page.Returned);
    }

    [Fact]
    public void ALargeInputStillReturnsOnlyOneBoundedPage()
    {
        ResultPage<string> page = WorkspaceHost.CreatePageForTest(
            Enumerable.Range(0, 5000).Select(index => $"d{index}").ToArray(), 0, 100);

        Assert.Equal(100, page.Items.Count);
        Assert.Equal(5000, page.Total);
        Assert.True(page.Truncated);
        Assert.Equal(100, page.NextOffset);
    }
}

#pragma warning restore CS1591
