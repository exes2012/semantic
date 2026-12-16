#pragma warning disable CS1591 // Test fixtures are executable contracts, not public library API.
using System.Text.Json;
using Semantic.Core.Process;
using Xunit;

namespace Semantic.Core.Tests;

public sealed class BuildCompileFailureAndFmtTests
{
    [Fact]
    public void DotnetTestSummaryFormatsCompileErrorsWithZeroTestsRanAndCapsAtThree()
    {
        string raw = string.Join('\n',
            @"C:\repo\App\One.cs(12,5): error CS0029: Cannot implicitly convert type 'string' to 'int' [C:\repo\App\App.csproj]",
            @"C:\repo\App\Two.cs(18,9): error CS0246: The type or namespace name 'MissingType' could not be found (are you missing a using directive or an assembly reference?) [C:\repo\App\App.csproj]",
            @"C:\repo\App\Three.cs(22,1): error CS1002: ; expected [C:\repo\App\App.csproj]",
            @"C:\repo\App\Four.cs(30,4): error CS0103: The name 'nope' does not exist in the current context [C:\repo\App\App.csproj]");

        var outcome = new DotnetRunOutcome(1, DotnetRunner.ExtractImportantLines(raw), raw, TimedOut: false, PipeForceClosed: false);
        string summary = DotnetTestSummary.FormatVerbSummary("test", "dotnet test App.sln", outcome, @"C:\repo");

        Assert.StartsWith("COMPILE FAILED — 0 tests ran: 4 error(s); first: ", summary, StringComparison.Ordinal);
        Assert.Contains("CS0029 App/One.cs(12):", summary, StringComparison.Ordinal);
        Assert.Contains("CS0246 App/Two.cs(18):", summary, StringComparison.Ordinal);
        Assert.Contains("CS1002 App/Three.cs(22):", summary, StringComparison.Ordinal);
        Assert.DoesNotContain("CS0103", summary, StringComparison.Ordinal);

        string testRanOutput = string.Join('\n',
            @"C:\repo\App\One.cs(1,1): error CS0103: spurious",
            "Failed!  - Failed:     1, Passed:     2, Skipped:     0, Total:     3, Duration: 10 ms");
        var testRanOutcome = new DotnetRunOutcome(1, DotnetRunner.ExtractImportantLines(testRanOutput), testRanOutput, TimedOut: false, PipeForceClosed: false);
        string normalSummary = DotnetTestSummary.FormatVerbSummary("test", "dotnet test App.sln", testRanOutcome, @"C:\repo");
        Assert.Equal("dotnet test App.sln exited with code 1.", normalSummary);
    }

    [Fact]
    public async Task OfflineTestProjectWithCompileErrorReportsCompileFailedZeroTestsRanAndFmtNote()
    {
        string root = Path.Combine(Path.GetTempPath(), "semantic-b2a-cs", Guid.NewGuid().ToString("N"));
        Directory.CreateDirectory(root);
        try
        {
            await File.WriteAllTextAsync(Path.Combine(root, "nuget.config"),
                "<?xml version=\"1.0\" encoding=\"utf-8\"?>\r\n<configuration><packageSources><clear /></packageSources></configuration>\r\n");
            await File.WriteAllTextAsync(Path.Combine(root, "BrokenTests.csproj"),
                "<Project Sdk=\"Microsoft.NET.Sdk\"><PropertyGroup><TargetFramework>net8.0</TargetFramework><IsPackable>false</IsPackable><IsTestProject>true</IsTestProject></PropertyGroup></Project>\r\n");
            await File.WriteAllTextAsync(Path.Combine(root, "Broken.cs"),
                "namespace BrokenTests;\r\npublic sealed class BrokenSample\r\n{\r\n    public int Bad()\r\n    {\r\n        int x = \"not_an_int\";\r\n        MissingType y = default!;\r\n        return x;\r\n    }\r\n}\r\n");
            string slnPath = Path.Combine(root, "BrokenTests.sln");
            await File.WriteAllTextAsync(slnPath,
                "Microsoft Visual Studio Solution File, Format Version 12.00\r\n" +
                "Project(\"{FAE04EC0-301F-11D3-BF4B-00C04F79EFBC}\") = \"BrokenTests\", \"BrokenTests.csproj\", \"{22222222-2222-2222-2222-222222222222}\"\r\n" +
                "EndProject\r\nGlobal\r\nGlobalSection(SolutionConfigurationPlatforms) = preSolution\r\n" +
                "Debug|Any CPU = Debug|Any CPU\r\nEndGlobalSection\r\nGlobalSection(ProjectConfigurationPlatforms) = postSolution\r\n" +
                "{22222222-2222-2222-2222-222222222222}.Debug|Any CPU.ActiveCfg = Debug|Any CPU\r\n" +
                "{22222222-2222-2222-2222-222222222222}.Debug|Any CPU.Build.0 = Debug|Any CPU\r\n" +
                "EndGlobalSection\r\nEndGlobal\r\n");

            using WorkspaceHost host = await WorkspaceHost.LoadAsync(slnPath, "Debug", allowAutoRestore: false);

            AgentResult testRes = await host.BuildAsync(new AgentRequest(Action: "test"));
            Assert.Equal("error", testRes.Status);
            Assert.StartsWith("COMPILE FAILED — 0 tests ran:", testRes.Summary, StringComparison.Ordinal);
            Assert.Contains("error(s); first: CS", testRes.Summary, StringComparison.Ordinal);
            Assert.Contains("Broken.cs(", testRes.Summary, StringComparison.Ordinal);

            using JsonDocument fmtDoc = JsonDocument.Parse("{\"fmt\":true}");
            AgentResult fmtRes = await host.BuildAsync(new AgentRequest(
                Action: "test", Arguments: fmtDoc.RootElement.Clone()));
            Assert.Contains("fmt not supported for .NET here", fmtRes.Summary, StringComparison.Ordinal);
        }
        finally
        {
            try { Directory.Delete(root, recursive: true); }
            catch (IOException) { }
            catch (UnauthorizedAccessException) { }
        }
    }
}
#pragma warning restore CS1591
