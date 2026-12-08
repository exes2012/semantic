#pragma warning disable CS1591 // Test fixtures are executable contracts, not public library API.
using System.Text.Json;
using Semantic.Core.Text;
using Xunit;

namespace Semantic.Core.Tests;

public sealed class TextQueryTests
{
    [Theory]
    [InlineData("Application", "Application/Qa/LiveQa/QaAccessGate.cs", true)]   // a plain directory covers its tree
    [InlineData("Application/", "Application/Qa/X.cs", true)]
    [InlineData("./Application", "Application/Qa/X.cs", true)]
    [InlineData("Application", "ApplicationTests/X.cs", false)]
    [InlineData("Api/Controllers/QaController.cs", "Api/Controllers/QaController.cs", true)]  // a plain file names itself
    [InlineData(@"src\app", "src/app/app.routes.ts", true)]
    [InlineData("src/*.ts", "src/main.ts", true)]
    [InlineData("src/*.ts", "src/app/app.routes.ts", false)]
    [InlineData("src/**/*.ts", "src/app/app.routes.ts", true)]
    [InlineData("**/qa-*.ts", "src/app/core/services/qa-families.service.ts", true)]
    [InlineData("**/qa-*.ts", "qa-access.ts", true)]
    public void PathGlobTreatsAPlainPathAsAFileOrADirectory(string pattern, string path, bool expected) =>
        Assert.Equal(expected, TextQuery.PathGlob(pattern).IsMatch(path));

    [Theory]
    [InlineData("server/node_modules/zod/index.d.ts", true)]
    [InlineData("Api/bin/Debug/x.json", true)]
    [InlineData("cms/dist/main.js", true)]
    [InlineData("src/app/distribution/x.ts", false)]
    [InlineData("node_modules.md", false)]
    public void ExcludesBuildOutputAndPackages(string path, bool expected) =>
        Assert.Equal(expected, TextQuery.IsExcludedPath(path));

    [Fact]
    public void AcceptsAnySpellingOfThePath()
    {
        TextQuery query = TextQuery.Parse("x", false, JsonSerializer.SerializeToElement(new { path = "Application" }), out _)!;
        Assert.True(query.AcceptsPath("acme-api/Application/Qa/X.cs", "Application/Qa/X.cs"));
        Assert.False(query.AcceptsPath("acme-cms/src/app/x.ts", "src/app/x.ts"));
    }

    [Fact]
    public void EnumeratesTypeScriptAndSkipsPackages()
    {
        string root = Directory.CreateTempSubdirectory("semantic-text-").FullName;
        try
        {
            Directory.CreateDirectory(Path.Combine(root, "src", "app"));
            Directory.CreateDirectory(Path.Combine(root, "node_modules", "pkg"));
            File.WriteAllText(Path.Combine(root, "src", "app", "qa.helpers.ts"), "export function computeReportStatus() {}\n");
            File.WriteAllText(Path.Combine(root, "node_modules", "pkg", "index.ts"), "computeReportStatus\n");
            TextQuery query = TextQuery.Parse("computeReportStatus", false, null, out _)!;
            string[] files = [.. query.EnumerateFiles(root).Select(file => Path.GetRelativePath(root, file).Replace(Path.DirectorySeparatorChar, '/'))];
            Assert.Equal(["src/app/qa.helpers.ts"], files);
            Assert.Single(query.Scan("src/app/qa.helpers.ts", File.ReadAllText(Path.Combine(root, files[0]))));
        }
        finally
        {
            Directory.Delete(root, recursive: true);
        }
    }

    [Fact]
    public void RejectsAnUnknownFilterWithTheAllowedList()
    {
        Assert.Null(TextQuery.Parse("x", false, JsonSerializer.SerializeToElement(new { folder = "src" }), out string? error));
        Assert.Contains("Allowed:", error, StringComparison.Ordinal);
    }
}
