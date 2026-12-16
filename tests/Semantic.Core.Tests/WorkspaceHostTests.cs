#pragma warning disable CS1591 // Test fixtures are executable contracts, not public library API.
using System.Text.Json;
using Xunit;

namespace Semantic.Core.Tests;

internal static class WorkspaceHostTestFixtureFactory
{
    internal static async Task<(string Root, WorkspaceHost Host)> CreateBaseHostAsync(
        Func<string, Task>? seedFilesAsync = null)
    {
        string root = Path.Combine(Path.GetTempPath(), "semantic-tests", Guid.NewGuid().ToString("N"));
        Directory.CreateDirectory(root);
        await TestSolutionHelpers.WriteOfflineClearNuGetConfigAsync(root);
        await File.WriteAllTextAsync(Path.Combine(root, "Fixture.csproj"),
            "<Project Sdk=\"Microsoft.NET.Sdk\"><PropertyGroup><TargetFramework>net8.0</TargetFramework><RootNamespace>Fixture</RootNamespace></PropertyGroup></Project>");
        await File.WriteAllTextAsync(Path.Combine(root, "Calculator.cs"),
            "namespace Fixture; public interface ICalculator { int Add(int a, int b); } " +
            "public class Calculator : ICalculator { public const int DefaultValue = 1; " +
            "public int Value { get; set; } public int ReadOnly => 5; public int Add(int a, int b) => a + b; } " +
            "public class AdvancedCalculator : Calculator { public int Twice(int value) => Add(value, value); " +
            "public int Quad(int value) => Twice(value) + Twice(value); }");
        await File.WriteAllTextAsync(Path.Combine(root, "CalculatorTests.cs"),
            "namespace Fixture; public class FactAttribute : System.Attribute {} " +
            "public class CalculatorTests { [Fact] public void AddWorks() { _ = new Calculator().Add(1, 2); } }");
        await File.WriteAllTextAsync(Path.Combine(root, "Other.cs"),
            "namespace Fixture; public class Other { public int Get() => 1; }");
        Directory.CreateDirectory(Path.Combine(root, "Features"));
        await File.WriteAllTextAsync(Path.Combine(root, "Features", "Feature.cs"),
            "namespace Wrong; public class Feature { }");
        if (seedFilesAsync is not null)
            await seedFilesAsync(root);
        await File.WriteAllTextAsync(Path.Combine(root, "Fixture.sln"),
            "Microsoft Visual Studio Solution File, Format Version 12.00\r\n" +
            "# Visual Studio Version 17\r\n" +
            "Project(\"{FAE04EC0-301F-11D3-BF4B-00C04F79EFBC}\") = \"Fixture\", \"Fixture.csproj\", \"{11111111-1111-1111-1111-111111111111}\"\r\n" +
            "EndProject\r\nGlobal\r\n" +
            "GlobalSection(SolutionConfigurationPlatforms) = preSolution\r\n" +
            "Debug|Any CPU = Debug|Any CPU\r\nEndGlobalSection\r\n" +
            "GlobalSection(ProjectConfigurationPlatforms) = postSolution\r\n" +
            "{11111111-1111-1111-1111-111111111111}.Debug|Any CPU.ActiveCfg = Debug|Any CPU\r\n" +
            "{11111111-1111-1111-1111-111111111111}.Debug|Any CPU.Build.0 = Debug|Any CPU\r\n" +
            "EndGlobalSection\r\nEndGlobal\r\n");
        WorkspaceHost host = await WorkspaceHost.LoadAsync(Path.Combine(root, "Fixture.sln"), "Debug", allowAutoRestore: false);
        return (root, host);
    }

    internal static void DisposeHostAndTemp(string root, WorkspaceHost host)
    {
        host.Dispose();
        TestSolutionHelpers.TryDeleteFile(Indexing.DocumentIndexCache.CachePath(Path.Combine(root, "Fixture.sln")));
        TestSolutionHelpers.TryDeleteDirectory(root);
    }

    internal static JsonElement Arguments(string json)
    {
        using JsonDocument document = JsonDocument.Parse(json);
        return document.RootElement.Clone();
    }

    internal static async Task<SymbolHit> FindSymbolAsync(WorkspaceHost host, string query, Func<SymbolHit, bool> predicate)
    {
        AgentResult result = await host.SearchAsync(new AgentRequest(Query: query, Kind: "symbol", Limit: 100));
        IEnumerable<SymbolHit> hits = Assert.IsAssignableFrom<IEnumerable<SymbolHit>>(result.Data);
        return hits.Single(predicate);
    }
}

public abstract class WorkspaceHostIsolatedBase : IAsyncLifetime
{
    private protected string _root = null!;
    private protected WorkspaceHost _host = null!;

    public async Task InitializeAsync() =>
        (_root, _host) = await WorkspaceHostTestFixtureFactory.CreateBaseHostAsync();

    public Task DisposeAsync()
    {
        WorkspaceHostTestFixtureFactory.DisposeHostAndTemp(_root, _host);
        return Task.CompletedTask;
    }

    private protected static JsonElement Arguments(string json) =>
        WorkspaceHostTestFixtureFactory.Arguments(json);

    private protected Task<SymbolHit> FindSymbol(string query, Func<SymbolHit, bool> predicate) =>
        WorkspaceHostTestFixtureFactory.FindSymbolAsync(_host, query, predicate);
}

public sealed class BaseWorkspaceHostFixture : IAsyncLifetime
{
    internal string Root { get; private set; } = null!;
    internal WorkspaceHost Host { get; private set; } = null!;

    public async Task InitializeAsync() =>
        (Root, Host) = await WorkspaceHostTestFixtureFactory.CreateBaseHostAsync();

    public Task DisposeAsync()
    {
        WorkspaceHostTestFixtureFactory.DisposeHostAndTemp(Root, Host);
        return Task.CompletedTask;
    }
}

public sealed partial class WorkspaceHostTests(BaseWorkspaceHostFixture fixture)
    : IClassFixture<BaseWorkspaceHostFixture>
{
    private readonly WorkspaceHost _host = fixture.Host;

    private static JsonElement Arguments(string json) =>
        WorkspaceHostTestFixtureFactory.Arguments(json);

    private Task<SymbolHit> FindSymbol(string query, Func<SymbolHit, bool> predicate) =>
        WorkspaceHostTestFixtureFactory.FindSymbolAsync(_host, query, predicate);
}

#pragma warning restore CS1591
