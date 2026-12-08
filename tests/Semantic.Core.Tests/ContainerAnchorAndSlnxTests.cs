#pragma warning disable CS1591 // Test fixtures are executable contracts, not public library API.
using System.Text.Json;
using Xunit;

namespace Semantic.Core.Tests;

public sealed class ContainerAnchorAndSlnxTests : IDisposable
{
    private readonly string _root = Path.Combine(Path.GetTempPath(), "semantic-slnx-test", Guid.NewGuid().ToString("N"));

    [Fact]
    public async Task SlnxSolutionLoadsIntoWorkspaceHostWithCrossProjectSemanticResolution()
    {
        Directory.CreateDirectory(Path.Combine(_root, "Contracts"));
        Directory.CreateDirectory(Path.Combine(_root, "App"));

        await File.WriteAllTextAsync(Path.Combine(_root, "Contracts", "Contracts.csproj"), """
            <Project Sdk="Microsoft.NET.Sdk">
              <PropertyGroup><TargetFramework>net8.0</TargetFramework><Nullable>enable</Nullable></PropertyGroup>
            </Project>
            """);
        await File.WriteAllTextAsync(Path.Combine(_root, "Contracts", "SharedContract.cs"), """
            namespace Contracts;
            public sealed class SharedContract { public int Value { get; init; } }
            """);

        await File.WriteAllTextAsync(Path.Combine(_root, "App", "App.csproj"), """
            <Project Sdk="Microsoft.NET.Sdk">
              <PropertyGroup><TargetFramework>net8.0</TargetFramework><Nullable>enable</Nullable></PropertyGroup>
              <ItemGroup><ProjectReference Include="..\Contracts\Contracts.csproj" /></ItemGroup>
            </Project>
            """);
        await File.WriteAllTextAsync(Path.Combine(_root, "App", "AppService.cs"), """
            using Contracts;
            namespace App;
            public sealed class AppService
            {
                public SharedContract Create() => new SharedContract { Value = 42 };
            }
            """);

        string slnxPath = Path.Combine(_root, "Demo.slnx");
        await File.WriteAllTextAsync(slnxPath, """
            <Solution>
              <Project Path="Contracts/Contracts.csproj" />
              <Project Path="App/App.csproj" />
            </Solution>
            """);

        using WorkspaceHost host = await WorkspaceHost.LoadAsync(slnxPath, "Debug");

        Assert.False(host.Degraded, string.Join(" | ", host.LoadWarnings));
        Assert.Equal(slnxPath, host.SolutionPath);

        ResultPage<SymbolHit> contracts = await SearchAsync(host, "SharedContract");
        Assert.Contains(contracts.Items, hit => hit.Name == "Contracts.SharedContract");
        ResultPage<SymbolHit> appService = await SearchAsync(host, "AppService");
        Assert.Contains(appService.Items, hit => hit.Name == "App.AppService");

        AgentResult createSearch = await host.SearchAsync(new AgentRequest(Query: "Create", Kind: "symbol",
            Arguments: Arguments("{\"symbolKinds\":[\"Method\"],\"path\":\"App/**\"}")));
        ResultPage<SymbolHit> createPage = Assert.IsType<ResultPage<SymbolHit>>(createSearch.Data);
        SymbolHit create = createPage.Items.First(hit => hit.Name.Contains("AppService.Create", StringComparison.Ordinal));
        SymbolDetail? detail = await host.GetSymbolAsync(create.Id, includeBody: true);
        Assert.NotNull(detail);
        Assert.Contains("SharedContract", detail.Signature, StringComparison.Ordinal);
        Assert.Contains("Value = 42", detail.Body, StringComparison.Ordinal);
    }

    private static async Task<ResultPage<SymbolHit>> SearchAsync(WorkspaceHost host, string query)
    {
        AgentResult result = await host.SearchAsync(new AgentRequest(Query: query, Kind: "symbol"));
        return Assert.IsType<ResultPage<SymbolHit>>(result.Data);
    }

    private static JsonElement Arguments(string json)
    {
        using JsonDocument document = JsonDocument.Parse(json);
        return document.RootElement.Clone();
    }

    public void Dispose()
    {
        try { if (Directory.Exists(_root)) Directory.Delete(_root, recursive: true); }
        catch (IOException) { }
        catch (UnauthorizedAccessException) { }
    }
}
