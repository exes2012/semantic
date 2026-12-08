#pragma warning disable CS1591 // Test fixtures are executable contracts, not public library API.
using Semantic.Core.Workspace;
using Xunit;

namespace Semantic.Core.Tests;

public sealed class ClassicSolutionWriterTests
{
    [Fact]
    public void WritesRelativePathsAndUniqueNamesForProjectsSharingAName()
    {
        string root = Path.Combine(Path.GetTempPath(), "slnx-root");
        string[] projects =
        [
            Path.Combine(root, "a", "Build", "Build.csproj"),
            Path.Combine(root, "b", "Build", "Build.csproj"),
            Path.Combine(root, "c", "Tool.fsproj"),
        ];

        string text = ClassicSolutionWriter.Write(root, projects);

        Assert.StartsWith("\r\nMicrosoft Visual Studio Solution File, Format Version 12.00\r\n", text, StringComparison.Ordinal);
        Assert.Contains(@"= ""Build"", ""a\Build\Build.csproj""", text, StringComparison.Ordinal);
        Assert.Contains(@"= ""Build.2"", ""b\Build\Build.csproj""", text, StringComparison.Ordinal);
        Assert.Contains("Project(\"{F2A71F9B-5D33-465A-A702-920D77279786}\") = \"Tool\"", text, StringComparison.Ordinal);
        Assert.Equal(3, text.Split("EndProject").Length - 1);
        Assert.Equal(text, ClassicSolutionWriter.Write(root, projects));
    }
}
