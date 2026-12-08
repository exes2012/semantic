#pragma warning disable CS1591 // Test fixtures are executable contracts, not public library API.
using System.Text.Json;
using Xunit;

namespace Semantic.Core.Tests;

public sealed partial class WorkspaceHostTests : IAsyncLifetime
{
    private static readonly int[] _expectedPageReturns = [50, 50, 20];

    private string _root = null!;
    private WorkspaceHost _host = null!;

    public async Task InitializeAsync()
    {
        _root = Path.Combine(Path.GetTempPath(), "semantic-tests", Guid.NewGuid().ToString("N"));
        Directory.CreateDirectory(_root);
        await File.WriteAllTextAsync(Path.Combine(_root, "Fixture.csproj"),
            "<Project Sdk=\"Microsoft.NET.Sdk\"><PropertyGroup><TargetFramework>net8.0</TargetFramework><RootNamespace>Fixture</RootNamespace></PropertyGroup></Project>");
        await File.WriteAllTextAsync(Path.Combine(_root, "Calculator.cs"),
            "namespace Fixture; public interface ICalculator { int Add(int a, int b); } " +
            "public class Calculator : ICalculator { public const int DefaultValue = 1; " +
            "public int Value { get; set; } public int ReadOnly => 5; public int Add(int a, int b) => a + b; } " +
            "public class AdvancedCalculator : Calculator { public int Twice(int value) => Add(value, value); " +
            "public int Quad(int value) => Twice(value) + Twice(value); }");
        await File.WriteAllTextAsync(Path.Combine(_root, "CalculatorTests.cs"),
            "namespace Fixture; public class FactAttribute : System.Attribute {} " +
             "public class CalculatorTests { [Fact] public void AddWorks() { _ = new Calculator().Add(1, 2); } }");
        await File.WriteAllTextAsync(Path.Combine(_root, "Other.cs"),
            "namespace Fixture; public class Other { public int Get() => 1; }");
        Directory.CreateDirectory(Path.Combine(_root, "Features"));
        await File.WriteAllTextAsync(Path.Combine(_root, "Features", "Feature.cs"),
            "namespace Wrong; public class Feature { }");
        await File.WriteAllTextAsync(Path.Combine(_root, "Fixture.sln"),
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
        _host = await WorkspaceHost.LoadAsync(Path.Combine(_root, "Fixture.sln"), "Debug");
    }

    public Task DisposeAsync()
    {
        _host.Dispose();
        string cachePath = Indexing.DocumentIndexCache.CachePath(Path.Combine(_root, "Fixture.sln"));
        try { if (File.Exists(cachePath)) File.Delete(cachePath); }
        catch (IOException) { }
        catch (UnauthorizedAccessException) { }
        try { Directory.Delete(_root, recursive: true); }
        catch (IOException) { }
        catch (UnauthorizedAccessException) { }
        return Task.CompletedTask;
    }

    private static JsonElement Arguments(string json)
    {
        using JsonDocument document = JsonDocument.Parse(json);
        return document.RootElement.Clone();
    }

    private async Task<SymbolHit> FindSymbol(string query, Func<SymbolHit, bool> predicate)
    {
        AgentResult result = await _host.SearchAsync(new AgentRequest(Query: query, Kind: "symbol", Limit: 100));
        IEnumerable<SymbolHit> hits = Assert.IsAssignableFrom<IEnumerable<SymbolHit>>(result.Data);
        return hits.Single(predicate);
    }

    private async Task<SymbolHit> AddManyReferencesFixture()
    {
        string path = Path.Combine(_root, "ManyReferences.cs");
        string calls = string.Join('\n', Enumerable.Range(0, 120).Select(i => $"    public int Call{i}() => Ping();"));
        await File.WriteAllTextAsync(path,
            $"namespace Fixture;\npublic class ManyReferences\n{{\n    public int Ping() => 1;\n{calls}\n}}\n");
        _host.ReloadFromDisk(path);
        return await FindSymbol("Ping", h => h.Name.StartsWith("Fixture.ManyReferences.Ping", StringComparison.Ordinal));
    }
}


#pragma warning restore CS1591
