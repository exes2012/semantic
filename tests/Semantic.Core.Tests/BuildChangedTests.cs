#pragma warning disable CS1591 // Test fixtures are executable contracts, not public library API.
using System.Text.Json;
using Xunit;

namespace Semantic.Core.Tests;

public sealed class BuildChangedTests
{
    [Fact]
    public async Task SelectChangedBuildPlanHandlesNonGitCleanTransitiveAndEscalation()
    {
        string nonGitRoot = await BuildChangedTestSolutions.CreateThreeProjectSolutionAsync(initGit: false, breakOtherTests: false);
        try
        {
            using WorkspaceHost nonGitHost = await WorkspaceHost.LoadAsync(
                Path.Combine(nonGitRoot, "Sample.sln"), "Debug", allowAutoRestore: false);

            ChangedBuildPlan ngPlan = await nonGitHost.SelectChangedBuildPlanAsync(CancellationToken.None);
            Assert.True(ngPlan.NoChanges);
            Assert.True(ngPlan.NotGitRepo);

            AgentResult ngRes = await nonGitHost.BuildAsync(new AgentRequest(Action: "test", Target: "changed"));
            Assert.Equal("ok", ngRes.Status);
            Assert.Contains("no changes", ngRes.Summary, StringComparison.Ordinal);
            Assert.Contains("not a git repository", ngRes.Summary, StringComparison.Ordinal);
        }
        finally
        {
            TestSolutionHelpers.TryDeleteDirectory(nonGitRoot);
        }

        string root = await BuildChangedTestSolutions.CreateThreeProjectSolutionAsync(initGit: true, breakOtherTests: false);
        try
        {
            using WorkspaceHost host = await WorkspaceHost.LoadAsync(
                Path.Combine(root, "Sample.sln"), "Debug", allowAutoRestore: false);

            // Clean git working tree -> no changes
            ChangedBuildPlan cleanPlan = await host.SelectChangedBuildPlanAsync(CancellationToken.None);
            Assert.True(cleanPlan.NoChanges);
            Assert.False(cleanPlan.NotGitRepo);

            // Untracked build output under bin/, obj/, dist/ must be ignored
            Directory.CreateDirectory(Path.Combine(root, "Lib", "obj", "Debug"));
            Directory.CreateDirectory(Path.Combine(root, "Lib", "bin", "Debug"));
            Directory.CreateDirectory(Path.Combine(root, "Lib", "dist"));
            await File.WriteAllTextAsync(Path.Combine(root, "Lib", "obj", "Debug", "Gen.cs"), "// gen");
            await File.WriteAllTextAsync(Path.Combine(root, "Lib", "bin", "Debug", "Gen2.cs"), "// gen");
            await File.WriteAllTextAsync(Path.Combine(root, "Lib", "dist", "Gen3.cs"), "// gen");
            ChangedBuildPlan ignoredOutPlan = await host.SelectChangedBuildPlanAsync(CancellationToken.None);
            Assert.True(ignoredOutPlan.NoChanges);

            // Untracked source in a brand-new folder still counts
            Directory.CreateDirectory(Path.Combine(root, "Lib", "SubDir"));
            await File.WriteAllTextAsync(Path.Combine(root, "Lib", "SubDir", "Helper.cs"), "namespace Lib;\npublic static class Helper {}\n");
            ChangedBuildPlan untrackedSrcPlan = await host.SelectChangedBuildPlanAsync(CancellationToken.None);
            Assert.False(untrackedSrcPlan.NoChanges);
            Assert.Equal(["Lib", "Lib.Tests"], untrackedSrcPlan.AffectedProjects.Select(p => p.Name).ToArray());
            Assert.Equal(["Lib/SubDir/Helper.cs"], untrackedSrcPlan.ChangedFiles.ToArray());
            Directory.Delete(Path.Combine(root, "Lib", "SubDir"), recursive: true);

            // Edit Lib/Calculator.cs -> affects Lib and Lib.Tests (not Other.Tests)
            string calcPath = Path.Combine(root, "Lib", "Calculator.cs");
            await File.WriteAllTextAsync(calcPath, "namespace Lib;\npublic static class Calculator { public static int Add(int a, int b) => a + b + 1; }\n");
            ChangedBuildPlan libPlan = await host.SelectChangedBuildPlanAsync(CancellationToken.None);
            Assert.False(libPlan.NoChanges);
            Assert.False(libPlan.Escalated);
            Assert.Equal(["Lib", "Lib.Tests"], libPlan.AffectedProjects.Select(p => p.Name).ToArray());
            Assert.Equal(["Lib.Tests"], libPlan.AffectedTestProjects.Select(p => p.Name).ToArray());
            Assert.Equal(2, libPlan.TotalTestProjects);

            // Commit Lib edit, then edit Lib.Tests only -> affects Lib.Tests only
            BuildChangedTestSolutions.RunGit(root, "add .");
            BuildChangedTestSolutions.RunGit(root, "commit -m \"lib update\"");
            await File.WriteAllTextAsync(
                Path.Combine(root, "Lib.Tests", "CalcTests.cs"),
                "namespace Lib.Tests;\npublic static class CalcTests { public static int Check() => Lib.Calculator.Add(2, 3); }\n");
            ChangedBuildPlan testOnlyPlan = await host.SelectChangedBuildPlanAsync(CancellationToken.None);
            Assert.False(testOnlyPlan.NoChanges);
            Assert.False(testOnlyPlan.Escalated);
            Assert.Equal(["Lib.Tests"], testOnlyPlan.AffectedTestProjects.Select(p => p.Name).ToArray());

            // Commit Lib.Tests edit, then modify Sample.sln -> escalated full solution
            BuildChangedTestSolutions.RunGit(root, "add .");
            BuildChangedTestSolutions.RunGit(root, "commit -m \"test update\"");
            string slnPath = Path.Combine(root, "Sample.sln");
            await File.AppendAllTextAsync(slnPath, "\r\n");
            ChangedBuildPlan slnPlan = await host.SelectChangedBuildPlanAsync(CancellationToken.None);
            Assert.False(slnPlan.NoChanges);
            Assert.True(slnPlan.Escalated);
            Assert.Contains("Sample.sln", slnPlan.Reason, StringComparison.OrdinalIgnoreCase);

            // Commit sln edit, then modify Directory.Build.props -> escalated full solution
            BuildChangedTestSolutions.RunGit(root, "add .");
            BuildChangedTestSolutions.RunGit(root, "commit -m \"sln update\"");
            await File.WriteAllTextAsync(
                Path.Combine(root, "Directory.Build.props"),
                "<Project><PropertyGroup><Deterministic>true</Deterministic></PropertyGroup></Project>\n");
            ChangedBuildPlan propsPlan = await host.SelectChangedBuildPlanAsync(CancellationToken.None);
            Assert.False(propsPlan.NoChanges);
            Assert.True(propsPlan.Escalated);
            Assert.Contains("Directory.Build.props", propsPlan.Reason, StringComparison.OrdinalIgnoreCase);
        }
        finally
        {
            TestSolutionHelpers.TryDeleteDirectory(root);
        }
    }
}

public sealed class BuildChangedOfflineExecutionTests
{
    [Fact]
    public async Task BuildAsyncChangedOfflineScopesBuildToAffectedProjectsAndEscalatesOnProps()
    {
        // Offline two-project solution (Lib + Other) without NuGet: verifies build_test skips broken Other unless escalated.
        string root = await BuildChangedTestSolutions.CreateTwoNonTestProjectsSolutionAsync();
        try
        {
            using WorkspaceHost host = await WorkspaceHost.LoadAsync(
                Path.Combine(root, "TwoProj.sln"), "Debug", allowAutoRestore: false);

            await File.WriteAllTextAsync(
                Path.Combine(root, "Lib", "Calculator.cs"),
                "namespace Lib;\npublic static class Calculator { public static int Add(int a, int b) => a + b + 2; }\n");

            AgentResult partialRes = await host.BuildAsync(new AgentRequest(Action: "build_test", Target: "changed"));
            Assert.True(partialRes.Status == "ok", $"Expected ok, got {partialRes.Status}: {partialRes.Summary}");
            string firstLine = partialRes.Summary.Split('\n')[0];
            Assert.StartsWith("PARTIAL CHECK (target=changed): ran Lib", firstLine, StringComparison.Ordinal);
            Assert.Contains("for 1 changed file(s);", firstLine, StringComparison.Ordinal);

            using (JsonDocument doc = JsonDocument.Parse(JsonSerializer.Serialize(partialRes.Data)))
            {
                JsonElement aff = doc.RootElement.GetProperty("affected");
                Assert.False(aff.GetProperty("escalated").GetBoolean());
                Assert.Equal(["Lib/Calculator.cs"], aff.GetProperty("changedFiles").EnumerateArray().Select(e => e.GetString()!).ToArray());
                Assert.Equal(["Lib"], aff.GetProperty("packages").EnumerateArray().Select(e => e.GetString()!).ToArray());
            }

            // Escalate via Directory.Build.props -> hits broken Other.csproj in FULL RUN
            await File.WriteAllTextAsync(
                Path.Combine(root, "Directory.Build.props"),
                "<Project><PropertyGroup><Deterministic>true</Deterministic></PropertyGroup></Project>\n");

            AgentResult escalatedRes = await host.BuildAsync(new AgentRequest(Action: "build_test", Target: "changed"));
            Assert.Equal("error", escalatedRes.Status);
            string escLine1 = escalatedRes.Summary.Split('\n')[0];
            Assert.StartsWith("FULL RUN (target=changed escalated:", escLine1, StringComparison.Ordinal);
            using (JsonDocument escDoc = JsonDocument.Parse(JsonSerializer.Serialize(escalatedRes.Data)))
            {
                Assert.True(escDoc.RootElement.GetProperty("affected").GetProperty("escalated").GetBoolean());
            }
        }
        finally
        {
            TestSolutionHelpers.TryDeleteDirectory(root);
        }
    }
}

internal static class BuildChangedTestSolutions
{
    internal static async Task<string> CreateThreeProjectSolutionAsync(bool initGit, bool breakOtherTests)
    {
        string root = Path.Combine(Path.GetTempPath(), "semantic-b2b-cs", Guid.NewGuid().ToString("N"));
        Directory.CreateDirectory(Path.Combine(root, "Lib"));
        Directory.CreateDirectory(Path.Combine(root, "Lib.Tests"));
        Directory.CreateDirectory(Path.Combine(root, "Other.Tests"));

        await File.WriteAllTextAsync(Path.Combine(root, "nuget.config"),
            "<?xml version=\"1.0\" encoding=\"utf-8\"?>\r\n<configuration><packageSources><clear /></packageSources></configuration>\r\n");
        await File.WriteAllTextAsync(Path.Combine(root, ".gitignore"), "bin/\r\nobj/\r\n");
        await File.WriteAllTextAsync(Path.Combine(root, "Directory.Build.props"), "<Project />\r\n");

        await File.WriteAllTextAsync(Path.Combine(root, "Lib", "Lib.csproj"),
            "<Project Sdk=\"Microsoft.NET.Sdk\"><PropertyGroup><TargetFramework>net8.0</TargetFramework></PropertyGroup></Project>\r\n");
        await File.WriteAllTextAsync(Path.Combine(root, "Lib", "Calculator.cs"),
            "namespace Lib;\npublic static class Calculator { public static int Add(int a, int b) => a + b; }\n");

        string xunitHint = Path.Combine(AppContext.BaseDirectory, "xunit.core.dll");
        await File.WriteAllTextAsync(Path.Combine(root, "Lib.Tests", "Lib.Tests.csproj"),
            $"<Project Sdk=\"Microsoft.NET.Sdk\"><PropertyGroup><TargetFramework>net8.0</TargetFramework><IsPackable>false</IsPackable><IsTestProject>true</IsTestProject></PropertyGroup>" +
            $"<ItemGroup><ProjectReference Include=\"..\\Lib\\Lib.csproj\" /><Reference Include=\"xunit.core\"><HintPath>{xunitHint}</HintPath></Reference></ItemGroup></Project>\r\n");
        await File.WriteAllTextAsync(Path.Combine(root, "Lib.Tests", "CalcTests.cs"),
            "namespace Lib.Tests;\npublic static class CalcTests { public static int Run() => Lib.Calculator.Add(1, 2); }\n");

        await File.WriteAllTextAsync(Path.Combine(root, "Other.Tests", "Other.Tests.csproj"),
            $"<Project Sdk=\"Microsoft.NET.Sdk\"><PropertyGroup><TargetFramework>net8.0</TargetFramework><IsPackable>false</IsPackable><IsTestProject>true</IsTestProject></PropertyGroup>" +
            $"<ItemGroup><Reference Include=\"xunit.core\"><HintPath>{xunitHint}</HintPath></Reference></ItemGroup></Project>\r\n");
        string otherCode = breakOtherTests
            ? "namespace Other.Tests;\npublic static class Other { public static int Bad() { int x = \"broken\"; return x; } }\n"
            : "namespace Other.Tests;\npublic static class Other { public static int Ok() => 1; }\n";
        await File.WriteAllTextAsync(Path.Combine(root, "Other.Tests", "Other.cs"), otherCode);

        string slnPath = Path.Combine(root, "Sample.sln");
        await File.WriteAllTextAsync(slnPath,
            "Microsoft Visual Studio Solution File, Format Version 12.00\r\n" +
            "Project(\"{FAE04EC0-301F-11D3-BF4B-00C04F79EFBC}\") = \"Lib\", \"Lib\\Lib.csproj\", \"{11111111-1111-1111-1111-111111111111}\"\r\nEndProject\r\n" +
            "Project(\"{FAE04EC0-301F-11D3-BF4B-00C04F79EFBC}\") = \"Lib.Tests\", \"Lib.Tests\\Lib.Tests.csproj\", \"{22222222-2222-2222-2222-222222222222}\"\r\nEndProject\r\n" +
            "Project(\"{FAE04EC0-301F-11D3-BF4B-00C04F79EFBC}\") = \"Other.Tests\", \"Other.Tests\\Other.Tests.csproj\", \"{33333333-3333-3333-3333-333333333333}\"\r\nEndProject\r\n" +
            "Global\r\nGlobalSection(SolutionConfigurationPlatforms) = preSolution\r\nDebug|Any CPU = Debug|Any CPU\r\nEndGlobalSection\r\n" +
            "GlobalSection(ProjectConfigurationPlatforms) = postSolution\r\n" +
            "{11111111-1111-1111-1111-111111111111}.Debug|Any CPU.ActiveCfg = Debug|Any CPU\r\n" +
            "{11111111-1111-1111-1111-111111111111}.Debug|Any CPU.Build.0 = Debug|Any CPU\r\n" +
            "{22222222-2222-2222-2222-222222222222}.Debug|Any CPU.ActiveCfg = Debug|Any CPU\r\n" +
            "{22222222-2222-2222-2222-222222222222}.Debug|Any CPU.Build.0 = Debug|Any CPU\r\n" +
            "{33333333-3333-3333-3333-333333333333}.Debug|Any CPU.ActiveCfg = Debug|Any CPU\r\n" +
            "{33333333-3333-3333-3333-333333333333}.Debug|Any CPU.Build.0 = Debug|Any CPU\r\n" +
            "EndGlobalSection\r\nEndGlobal\r\n");

        if (initGit)
        {
            RunGit(root, "init");
            RunGit(root, "config user.email test@example.com");
            RunGit(root, "config user.name TestUser");
            RunGit(root, "add .");
            RunGit(root, "commit -m init");
        }
        return root;
    }

    internal static async Task<string> CreateTwoNonTestProjectsSolutionAsync()
    {
        string root = Path.Combine(Path.GetTempPath(), "semantic-b2b-cs-2p", Guid.NewGuid().ToString("N"));
        Directory.CreateDirectory(Path.Combine(root, "Lib"));
        Directory.CreateDirectory(Path.Combine(root, "Other"));

        await File.WriteAllTextAsync(Path.Combine(root, "nuget.config"),
            "<?xml version=\"1.0\" encoding=\"utf-8\"?>\r\n<configuration><packageSources><clear /></packageSources></configuration>\r\n");
        await File.WriteAllTextAsync(Path.Combine(root, ".gitignore"), "bin/\r\nobj/\r\n");
        await File.WriteAllTextAsync(Path.Combine(root, "Directory.Build.props"), "<Project />\r\n");

        await File.WriteAllTextAsync(Path.Combine(root, "Lib", "Lib.csproj"),
            "<Project Sdk=\"Microsoft.NET.Sdk\"><PropertyGroup><TargetFramework>net8.0</TargetFramework></PropertyGroup></Project>\r\n");
        await File.WriteAllTextAsync(Path.Combine(root, "Lib", "Calculator.cs"),
            "namespace Lib;\npublic static class Calculator { public static int Add(int a, int b) => a + b; }\n");

        await File.WriteAllTextAsync(Path.Combine(root, "Other", "Other.csproj"),
            "<Project Sdk=\"Microsoft.NET.Sdk\"><PropertyGroup><TargetFramework>net8.0</TargetFramework></PropertyGroup></Project>\r\n");
        await File.WriteAllTextAsync(Path.Combine(root, "Other", "Other.cs"),
            "namespace Other;\npublic static class Broken { public static int Bad() { int x = \"broken\"; return x; } }\n");

        await File.WriteAllTextAsync(Path.Combine(root, "TwoProj.sln"),
            "Microsoft Visual Studio Solution File, Format Version 12.00\r\n" +
            "Project(\"{FAE04EC0-301F-11D3-BF4B-00C04F79EFBC}\") = \"Lib\", \"Lib\\Lib.csproj\", \"{11111111-1111-1111-1111-111111111111}\"\r\nEndProject\r\n" +
            "Project(\"{FAE04EC0-301F-11D3-BF4B-00C04F79EFBC}\") = \"Other\", \"Other\\Other.csproj\", \"{33333333-3333-3333-3333-333333333333}\"\r\nEndProject\r\n" +
            "Global\r\nGlobalSection(SolutionConfigurationPlatforms) = preSolution\r\nDebug|Any CPU = Debug|Any CPU\r\nEndGlobalSection\r\n" +
            "GlobalSection(ProjectConfigurationPlatforms) = postSolution\r\n" +
            "{11111111-1111-1111-1111-111111111111}.Debug|Any CPU.ActiveCfg = Debug|Any CPU\r\n" +
            "{11111111-1111-1111-1111-111111111111}.Debug|Any CPU.Build.0 = Debug|Any CPU\r\n" +
            "{33333333-3333-3333-3333-333333333333}.Debug|Any CPU.ActiveCfg = Debug|Any CPU\r\n" +
            "{33333333-3333-3333-3333-333333333333}.Debug|Any CPU.Build.0 = Debug|Any CPU\r\n" +
            "EndGlobalSection\r\nEndGlobal\r\n");

        RunGit(root, "init");
        RunGit(root, "config user.email test@example.com");
        RunGit(root, "config user.name TestUser");
        RunGit(root, "add .");
        RunGit(root, "commit -m init");
        return root;
    }

    internal static void RunGit(string dir, string args)
    {
        var psi = new System.Diagnostics.ProcessStartInfo("git", args)
        {
            WorkingDirectory = dir,
            RedirectStandardOutput = true,
            RedirectStandardError = true,
            UseShellExecute = false,
            CreateNoWindow = true,
        };
        using System.Diagnostics.Process proc = System.Diagnostics.Process.Start(psi)
            ?? throw new InvalidOperationException("git failed to start");
        string stdout = proc.StandardOutput.ReadToEnd();
        string stderr = proc.StandardError.ReadToEnd();
        proc.WaitForExit();
        if (proc.ExitCode != 0)
        {
            throw new InvalidOperationException($"git {args} failed ({proc.ExitCode}): {stdout}\n{stderr}");
        }
    }
}
#pragma warning restore CS1591
