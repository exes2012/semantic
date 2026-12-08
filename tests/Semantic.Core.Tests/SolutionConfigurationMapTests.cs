#pragma warning disable CS1591 // Test fixtures are executable contracts, not public library API.
using Semantic.Core.Workspace;
using Xunit;

namespace Semantic.Core.Tests;

public sealed class SolutionConfigurationMapTests
{
    private const string Solution = """
        Global
        	GlobalSection(ProjectConfigurationPlatforms) = postSolution
        		{AAAAAAAA-0000-0000-0000-000000000001}.Debug.R27|Any CPU.ActiveCfg = Debug R27|Any CPU
        		{AAAAAAAA-0000-0000-0000-000000000001}.Debug.R27|Any CPU.Build.0 = Debug R27|Any CPU
        		{AAAAAAAA-0000-0000-0000-000000000002}.Debug.R27|Any CPU.ActiveCfg = Debug R27|Any CPU
        		{AAAAAAAA-0000-0000-0000-000000000001}.Release|Any CPU.ActiveCfg = Release|Any CPU
        		{AAAAAAAA-0000-0000-0000-000000000001}.Mixed|Any CPU.ActiveCfg = Debug|Any CPU
        		{AAAAAAAA-0000-0000-0000-000000000002}.Mixed|Any CPU.ActiveCfg = Release|Any CPU
        		{AAAAAAAA-0000-0000-0000-000000000001}.Mostly|Any CPU.ActiveCfg = Debug R26|Any CPU
        		{AAAAAAAA-0000-0000-0000-000000000002}.Mostly|Any CPU.ActiveCfg = Debug R26|Any CPU
        		{AAAAAAAA-0000-0000-0000-000000000003}.Mostly|Any CPU.ActiveCfg = Debug|Any CPU
        	EndGlobalSection
        EndGlobal
        """;

    [Theory]
    [InlineData("Debug.R27", "Debug R27")]  // the mapping dotnet build/restore of the .sln applies
    [InlineData("Release", "Release")]
    [InlineData("Mixed", null)]             // an even split: no configuration serves most projects
    [InlineData("Mostly", "Debug R26")]     // tooling on plain Debug must not pull the product projects along
    [InlineData("Unknown", null)]
    public void MapsTheSolutionConfigurationToTheProjectConfigurationItSelects(string solutionConfiguration, string? expected) =>
        Assert.Equal(expected, SolutionConfigurationMap.ProjectConfiguration(Solution, solutionConfiguration));
}
