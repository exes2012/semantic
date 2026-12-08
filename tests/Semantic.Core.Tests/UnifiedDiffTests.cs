#pragma warning disable CS1591 // Test fixtures are executable contracts, not public library API.
using System.Globalization;
using Xunit;

namespace Semantic.Core.Tests;

public sealed class UnifiedDiffTests
{
    private static string Lines(int count) =>
        string.Join("\n", Enumerable.Range(1, count).Select(index => $"line {index}"));

    [Fact]
    public void TwoDistantEditsDoNotRewriteEverythingBetweenThem()
    {
        string before = Lines(300);
        string after = before
            .Replace("line 10\n", "line 10 CHANGED\n", StringComparison.Ordinal)
            .Replace("line 290\n", "line 290 CHANGED\n", StringComparison.Ordinal);

        string[] diff = WorkspaceHost.BuildDiffLines(before, after);

        Assert.Equal(2, diff.Count(line => line.StartsWith("@@", StringComparison.Ordinal)));
        Assert.Contains("-line 10", diff);
        Assert.Contains("+line 10 CHANGED", diff);
        Assert.DoesNotContain("-line 150", diff);
        Assert.True(diff.Length < 30, $"expected a small diff, got {diff.Length} lines");
    }

    [Fact]
    public void AnInsertionDoesNotShiftEveryFollowingLine()
    {
        string before = Lines(100);
        string after = before.Replace("line 50\n", "line 50\ninserted\n", StringComparison.Ordinal);

        string[] diff = WorkspaceHost.BuildDiffLines(before, after);

        Assert.Contains("+inserted", diff);
        Assert.Single(diff, line => line.StartsWith('+'));
        Assert.DoesNotContain(diff, line => line.StartsWith('-'));
    }

    [Fact]
    public void AnInsertionAtTheBeginningIsRepresentedAsOneInsert()
    {
        string[] diff = WorkspaceHost.BuildDiffLines("line 1\nline 2", "inserted\nline 1\nline 2");

        Assert.Contains("+inserted", diff);
        Assert.Single(diff, line => line.StartsWith('+'));
        Assert.DoesNotContain(diff, line => line.StartsWith('-'));
    }

    [Fact]
    public void ADeletionDoesNotRewriteTheFollowingLines()
    {
        string before = Lines(100);
        string after = before.Replace("line 50\n", "", StringComparison.Ordinal);

        string[] diff = WorkspaceHost.BuildDiffLines(before, after);

        Assert.Contains("-line 50", diff);
        Assert.Single(diff, line => line.StartsWith('-'));
        Assert.DoesNotContain(diff, line => line.StartsWith('+'));
    }

    [Fact]
    public void ADeletionAtTheBeginningIsRepresentedAsOneDelete()
    {
        string[] diff = WorkspaceHost.BuildDiffLines("line 1\nline 2", "line 2");

        Assert.Contains("-line 1", diff);
        Assert.Single(diff, line => line.StartsWith('-'));
        Assert.DoesNotContain(diff, line => line.StartsWith('+'));
    }

    [Fact]
    public void IdenticalInputProducesNoHunks()
    {
        string text = Lines(50);

        Assert.Empty(WorkspaceHost.BuildDiffLines(text, text));
        Assert.Empty(WorkspaceHost.BuildDiffLines("", ""));
    }

    [Fact]
    public void HunkHeaderCountsMatchTheEmittedLines()
    {
        string before = Lines(40);
        string after = before.Replace("line 20\n", "line 20 CHANGED\n", StringComparison.Ordinal);

        string[] diff = WorkspaceHost.BuildDiffLines(before, after);
        string header = Assert.Single(diff, line => line.StartsWith("@@", StringComparison.Ordinal));

        int oldCount = int.Parse(header.Split(' ')[1].Split(',')[1], CultureInfo.InvariantCulture);
        int newCount = int.Parse(header.Split(' ')[2].Split(',')[1], CultureInfo.InvariantCulture);

        Assert.True(oldCount == diff.Count(line => line.StartsWith('-') || line.StartsWith(' ')));
        Assert.True(newCount == diff.Count(line => line.StartsWith('+') || line.StartsWith(' ')));
    }

    [Fact]
    public void ContextLinesSurroundEachChange()
    {
        string before = Lines(40);
        string after = before.Replace("line 20\n", "line 20 CHANGED\n", StringComparison.Ordinal);

        string[] diff = WorkspaceHost.BuildDiffLines(before, after);

        Assert.Contains(" line 18", diff);
        Assert.Contains(" line 19", diff);
        Assert.Contains(" line 21", diff);
        Assert.Contains(" line 22", diff);
        Assert.DoesNotContain(" line 17", diff);
    }

    [Fact]
    public void WholesaleReplacementIsReportedRatherThanSilentlyShrunk()
    {
        string before = string.Join("\n", Enumerable.Range(1, 5000).Select(index => $"a{index}"));
        string after = string.Join("\n", Enumerable.Range(1, 5000).Select(index => $"b{index}"));

        string[] diff = WorkspaceHost.BuildDiffLines(before, after);

        Assert.Contains(diff, line => line.Contains("edit distance exceeds", StringComparison.Ordinal));
    }

    [Fact]
    public void TruncationNamesHowMuchWasOmitted()
    {
        var before = new Dictionary<string, string?>();
        var after = new Dictionary<string, string>();
        for (int file = 0; file < 40; file++)
        {
            before[$"C:\\r\\F{file}.cs"] = Lines(20);
            after[$"C:\\r\\F{file}.cs"] = Lines(20)
                .Replace("line 10\n", $"line 10 CHANGED {file}\n", StringComparison.Ordinal);
        }

        var stored = new List<string>();
        string[] diff = WorkspaceHost.BuildDiffForTest(before, after, maxLines: 20,
            store: content => { stored.Add(content); return "artifact://1"; });

        Assert.Equal(21, diff.Length);
        Assert.Contains("of", diff[^1], StringComparison.Ordinal);
        Assert.Contains("artifact://1", diff[^1], StringComparison.Ordinal);
        Assert.Single(stored);
    }

    [Fact]
    public void AnUnchangedFileContributesNoHeader()
    {
        var before = new Dictionary<string, string?> { ["C:\\r\\A.cs"] = Lines(10), ["C:\\r\\B.cs"] = Lines(10) };
        var after = new Dictionary<string, string>
        {
            ["C:\\r\\A.cs"] = Lines(10).Replace("line 5\n", "line 5 CHANGED\n", StringComparison.Ordinal),
            ["C:\\r\\B.cs"] = Lines(10),
        };

        string[] diff = WorkspaceHost.BuildDiffForTest(before, after, maxLines: 500,
            store: _ => "artifact://unused");

        Assert.Contains(diff, line => line.Contains("A.cs", StringComparison.Ordinal));
        Assert.DoesNotContain(diff, line => line.Contains("B.cs", StringComparison.Ordinal));
    }
}

#pragma warning restore CS1591
