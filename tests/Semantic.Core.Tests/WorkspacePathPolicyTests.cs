#pragma warning disable CS1591
using Semantic.Core.Workspace;
using Xunit;

namespace Semantic.Core.Tests;

public sealed class WorkspacePathPolicyTests
{
    [Theory]
    [InlineData(".worktrees/qa-a1/Api/FooController.cs")]
    [InlineData(@".worktrees\qa-a1\Api\FooController.cs")]
    [InlineData(@"C:\repo\api\.worktrees\qa-a1\Api\FooController.cs")]
    [InlineData(".semantic/state.cs")]
    [InlineData(@"C:\repo\.semantic\graph\state.cs")]
    [InlineData("api/bin/Debug/Foo.cs")]
    [InlineData("cms/node_modules/typescript/lib/typescript.js")]
    [InlineData("api/obj/Debug/Foo.g.cs")]
    public void NoiseTreesAreNotCanonicalSourceOrWatchable(string path)
    {
        Assert.False(WorkspacePathPolicy.IsCanonicalSourcePath(path));
        Assert.False(WorkspaceFileFilter.ShouldObserve(path));
    }

    [Theory]
    [InlineData(".worktrees")]
    [InlineData(".semantic")]
    [InlineData("bin")]
    [InlineData("obj")]
    [InlineData("packages")]
    [InlineData("node_modules")]
    [InlineData("dist")]
    [InlineData(".angular")]
    [InlineData(".next")]
    [InlineData("coverage")]
    [InlineData("TestResults")]
    [InlineData("artifacts")]
    [InlineData(".artifacts")]
    [InlineData(".git")]
    [InlineData(".vs")]
    [InlineData(".idea")]
    [InlineData(".vscode")]
    [InlineData(".claude")]
    [InlineData(".gemini")]
    [InlineData(".superpowers")]
    [InlineData(".agents")]
    [InlineData(".serena")]
    [InlineData(".dev")]
    [InlineData(".qa")]
    [InlineData(".nuke")]
    [InlineData(".codex")]
    public void IgnoredSegmentsMatchByName(string name) =>
        Assert.True(WorkspacePathPolicy.IsIgnoredSegment(name));

    [Theory]
    [InlineData("BIN")]
    [InlineData("Obj")]
    [InlineData(".WORKTREES")]
    [InlineData(".Semantic")]
    public void IgnoredSegmentsMatchCaseInsensitively(string name) =>
        Assert.True(WorkspacePathPolicy.IsIgnoredSegment(name));

    [Theory]
    [InlineData("Controllers")]
    [InlineData("src")]
    [InlineData("build")]
    public void BusinessSegmentsAreNotIgnored(string name) =>
        Assert.False(WorkspacePathPolicy.IsIgnoredSegment(name));

    [Fact]
    public void BareBuildSegmentStaysCanonicalBecauseMsiBuildProjectsLiveThere()
    {
        // Deliberate deviation from spec §3: the calibration container keeps real MSBuild
        // projects under build/ (e.g. build/Build.csproj), so only frontend output folders
        // named dist/build are filtered in the TS branch.
        Assert.True(WorkspacePathPolicy.IsCanonicalSourcePath(@"C:\repo\build\Build.csproj"));
        Assert.True(WorkspacePathPolicy.IsCanonicalSourcePath("products/plugin/build/Build.csproj"));
        Assert.True(WorkspaceFileFilter.ShouldObserve(@"C:\repo\build\Build.csproj"));
    }

    [Fact]
    public void WorktreeProjectFilesAreNeverWatched()
    {
        Assert.False(WorkspaceFileFilter.ShouldObserve(
            Path.Combine(Path.GetTempPath(), "api", ".worktrees", "qa-a1", "Api", "Api.csproj")));
        Assert.True(WorkspaceFileFilter.ShouldObserve(@"C:\repo\api\Api.csproj"));
    }

    [Fact]
    public void NestedWorktreeSolutionAllowsOwnAndSiblingProjectsWhileBlockingOtherWorktrees()
    {
        string nestedSlnRoot = @"C:\repo\.worktrees\feat-1\src";

        Assert.True(WorkspacePathPolicy.IsCanonicalSourcePath(@"C:\repo\.worktrees\feat-1\src\App.sln", nestedSlnRoot));
        Assert.True(WorkspacePathPolicy.IsCanonicalSourcePath(@"C:\repo\.worktrees\feat-1\Shared\Foo.cs", nestedSlnRoot));
        Assert.True(WorkspaceFileFilter.ShouldObserve(@"C:\repo\.worktrees\feat-1\src\App.sln", nestedSlnRoot));
        Assert.True(WorkspaceFileFilter.ShouldObserve(@"C:\repo\.worktrees\feat-1\Shared\Foo.cs", nestedSlnRoot));
        Assert.True(WorkspaceFileFilter.ShouldObserve(@"..\Shared\Foo.cs", nestedSlnRoot));

        Assert.False(WorkspaceFileFilter.ShouldObserve(@"C:\repo\.worktrees\feat-1\.worktrees\nested\X.cs", nestedSlnRoot));
        Assert.False(WorkspaceFileFilter.ShouldObserve(@"C:\repo\.worktrees\other-wt\Shared\Foo.cs", nestedSlnRoot));
        Assert.False(WorkspaceFileFilter.ShouldObserve(@"C:\repo\.worktrees\feat-1\Shared\obj\Debug\Foo.g.cs", nestedSlnRoot));
        Assert.False(WorkspaceFileFilter.ShouldObserve(@"C:\repo\.worktrees\feat-1\src\App.sln", @"C:\repo"));
    }

    [Theory]
    [InlineData(@"C:\repo\App.slnx", true)]
    [InlineData(@"C:\repo\App.sln", true)]
    [InlineData(@"C:\repo\src\Foo.cs", true)]
    [InlineData(@"C:\repo\Directory.Build.props", true)]
    [InlineData(@"C:\repo\notes.txt", false)]
    public void SlnxIsAReloadableExtension(string path, bool expected) =>
        Assert.Equal(expected, WorkspaceFileFilter.ShouldObserve(path));

    [Theory]
    [InlineData(@"C:\repo\Data\Migrations\20260101_Init.cs")]
    [InlineData(@"C:\repo\Data\Migrations\20260101_Init.Designer.cs")]
    [InlineData(@"C:\repo\Data\AppDbContextModelSnapshot.cs")]
    [InlineData(@"C:\repo\Generated\Foo.g.cs")]
    [InlineData(@"C:\repo\obj\Debug\Foo.g.i.cs")]
    [InlineData(@"C:\repo\Views\MainWindow.Designer.cs")]
    [InlineData("Data/Migrations/20260101_Init.cs")]
    public void GeneratedCodeProjectionsAreClassifiedGenerated(string path) =>
        Assert.Equal(CodeOrigin.Generated, WorkspacePathPolicy.ClassifyOrigin(path));

    [Theory]
    [InlineData(@"C:\repo\src\Api\FooController.cs")]
    [InlineData(@"C:\repo\src\app\api.service.ts")]
    [InlineData(@"C:\repo\build\Build.csproj")]
    public void HandWrittenFilesAreClassifiedSource(string path) =>
        Assert.Equal(CodeOrigin.Source, WorkspacePathPolicy.ClassifyOrigin(path));

    [Fact]
    public void AutoGeneratedHeaderMarksGeneratedOrigin() =>
        Assert.Equal(CodeOrigin.Generated, WorkspacePathPolicy.ClassifyOrigin(
            @"C:\repo\src\Generated.cs",
            "// <auto-generated />\nnamespace Repo;\npublic sealed class Generated { }"));

    [Fact]
    public void GeneratedCodeAttributeMarksGeneratedOrigin() =>
        Assert.Equal(CodeOrigin.Generated, WorkspacePathPolicy.ClassifyOrigin(
            @"C:\repo\src\Observable.cs",
            "[GeneratedCode(\"CommunityToolkit.Mvvm\", \"8.0.0\")]\npublic sealed class Observable { }"));

    [Fact]
    public void PlainContentWithoutGeneratedHeadersStaysSource() =>
        Assert.Equal(CodeOrigin.Source, WorkspacePathPolicy.ClassifyOrigin(
            @"C:\repo\src\Foo.cs",
            "namespace Repo;\npublic sealed class Foo { }"));

    [Fact]
    public void EnumerateSourceFilesPrunesNoiseTreesWithoutWalkingThem()
    {
        var root = Directory.CreateDirectory(Path.Combine(
            Path.GetTempPath(), "mcp-path-policy-" + Guid.NewGuid().ToString("N"))).FullName;
        try
        {
            File.WriteAllText(Path.Combine(root, "Keep.cs"), "namespace Repo; public sealed class Keep { }");
            foreach (var noise in new[] { "bin/Debug", "obj/Debug", "node_modules/typescript", ".worktrees/wt/Api", ".semantic/graph" })
            {
                Directory.CreateDirectory(Path.Combine(root, noise.Replace('/', Path.DirectorySeparatorChar)));
                File.WriteAllText(Path.Combine(root, noise.Replace('/', Path.DirectorySeparatorChar), "Noise.cs"),
                    "namespace Noise; public sealed class Noise { }");
            }

            var warnings = new List<string>();
            var files = WorkspacePathPolicy.EnumerateSourceFiles(root, [".cs"], warnings);

            Assert.Equal([Path.Combine(root, "Keep.cs")], files);
            Assert.Empty(warnings);
        }
        finally
        {
            try { Directory.Delete(root, recursive: true); }
            catch (Exception ex) when (ex is IOException or UnauthorizedAccessException) { }
        }
    }

    [Fact]
    public void EnumerateSourceFilesNormalizesExtensionsAndReturnsEmptyForMissingRoot()
    {
        var root = Directory.CreateDirectory(Path.Combine(
            Path.GetTempPath(), "mcp-path-policy-" + Guid.NewGuid().ToString("N"))).FullName;
        try
        {
            File.WriteAllText(Path.Combine(root, "A.cs"), "class A;");
            File.WriteAllText(Path.Combine(root, "B.ts"), "export class B {}");

            Assert.Single(WorkspacePathPolicy.EnumerateSourceFiles(root, ["cs"]));
            Assert.Single(WorkspacePathPolicy.EnumerateSourceFiles(root, [".ts"]));
            Assert.Empty(WorkspacePathPolicy.EnumerateSourceFiles(Path.Combine(root, "missing"), [".cs"]));
        }
        finally
        {
            try { Directory.Delete(root, recursive: true); }
            catch (Exception ex) when (ex is IOException or UnauthorizedAccessException) { }
        }
    }
}
