#pragma warning disable CS1591 // Test fixtures are executable contracts, not public library API.
using System.Text.Json;
using Xunit;

namespace Semantic.Core.Tests;

internal static class ReadRangeFixtureContent
{
    internal const string RangeFixture = """
        namespace Fixture;
        public class Ranged
        {
            public int First() => 1;
            public int Second() => First();
            public int Third() => Second();
        }
        """;
}

public sealed class ReadRangesWorkspaceHostFixture : IAsyncLifetime
{
    internal string Root { get; private set; } = null!;
    internal WorkspaceHost Host { get; private set; } = null!;

    public async Task InitializeAsync()
    {
        (Root, Host) = await WorkspaceHostTestFixtureFactory.CreateBaseHostAsync(async root =>
        {
            await File.WriteAllTextAsync(Path.Combine(root, "Ranged.cs"), ReadRangeFixtureContent.RangeFixture);
            await File.WriteAllTextAsync(Path.Combine(root, "Sites.cs"), """
                namespace Fixture;
                public class Sites
                {
                    public int Target() => 1;
                    public int Twice()
                    {
                        int a = Target();
                        return a + Target();
                    }
                }
                """);
            await File.WriteAllTextAsync(Path.Combine(root, "Handlers.cs"),
                "namespace Fixture; public interface IHandler { } public class OneHandler : IHandler { }");
            await File.WriteAllTextAsync(Path.Combine(root, "Routes.cs"), """
                namespace Fixture;
                public sealed class RouteAttribute : System.Attribute { public RouteAttribute(string template) { } }
                public sealed class HttpGetAttribute : System.Attribute { public HttpGetAttribute(string template) { } }
                [Route("api/v1/[controller]")]
                public abstract class ApiBase { }
                public class QaController : ApiBase
                {
                    [HttpGet("families/{id}")]
                    public int Detail(int id) => Service.Load(id);
                }
                public static class Service { public static int Load(int id) => id; }
                """);
        });
    }

    public Task DisposeAsync()
    {
        WorkspaceHostTestFixtureFactory.DisposeHostAndTemp(Root, Host);
        return Task.CompletedTask;
    }
}

public sealed class WorkspaceHostReadRangesReadOnlyTests(ReadRangesWorkspaceHostFixture fixture)
    : IClassFixture<ReadRangesWorkspaceHostFixture>
{
    private static readonly JsonSerializerOptions _webJson = new(JsonSerializerDefaults.Web);

    [Theory]
    [InlineData("Ranged.cs:4-5", null, null)]
    [InlineData("Ranged.cs", "4-5", null)]
    [InlineData("Ranged.cs", null, """{"startLine":4,"endLine":5}""")]
    [InlineData("Ranged.cs", "outline", """{"startLine":"4","endLine":"5"}""")]
    [InlineData("Ranged.cs", "body", """{"startLine":4,"endLine":5}""")]
    public async Task EveryLineRangeShapeReturnsThoseLines(string target, string? view, string? arguments)
    {
        AgentResult result = await fixture.Host.ReadAsync(new AgentRequest(Target: target, View: view,
            Arguments: arguments is null ? null : JsonDocument.Parse(arguments).RootElement.Clone()));

        Assert.Equal("File range.", result.Summary);
        string content = JsonDocument.Parse(JsonSerializer.Serialize(result.Data, _webJson)).RootElement.GetProperty("content").GetString()!;
        Assert.Contains("First() => 1", content, StringComparison.Ordinal);
        Assert.Contains("Second() => First()", content, StringComparison.Ordinal);
        Assert.DoesNotContain("Third", content, StringComparison.Ordinal);
    }

    [Fact]
    public async Task ASymbolViewOfAFileLineReadsTheSymbolDeclaredThere()
    {
        AgentResult callers = await fixture.Host.ReadAsync(new AgentRequest(Target: "Ranged.cs:4", View: "callers"));

        Assert.NotEqual("error", callers.Status, StringComparer.OrdinalIgnoreCase);
        Assert.Contains("Second", JsonSerializer.Serialize(callers.Data), StringComparison.Ordinal);
    }

    [Fact]
    public async Task CallersListTheCallSiteLinesSoATwiceCallingMethodShowsTwice()
    {
        AgentResult callers = await fixture.Host.ReadAsync(new AgentRequest(Target: "Sites.cs:4", View: "callers"));

        string json = JsonSerializer.Serialize(callers.Data, _webJson);
        Assert.Contains("7: int a = Target();", json, StringComparison.Ordinal);
        Assert.Contains("8: return a \\u002B Target();", json, StringComparison.Ordinal);
    }

    [Fact]
    public async Task ANameFilterThatRepeatsTheInterfaceStillListsItsImplementers()
    {
        AgentResult result = await fixture.Host.SearchAsync(new AgentRequest(Query: "IHandler", Kind: "symbol",
            Arguments: JsonSerializer.SerializeToElement(new { name = "IHandler", implements = "Fixture.IHandler" })));

        Assert.Contains("OneHandler", JsonSerializer.Serialize(result.Data), StringComparison.Ordinal);
    }

    [Fact]
    public async Task CallersOfAControllerChainEndAtTheHttpRoute()
    {
        AgentResult ofService = await fixture.Host.ReadAsync(new AgentRequest(Target: "Routes.cs:11", View: "callers"));
        AgentResult ofAction = await fixture.Host.ReadAsync(new AgentRequest(Target: "Routes.cs:9", View: "callers"));

        string service = JsonSerializer.Serialize(ofService.Data);
        Assert.True(service.Contains("GET /api/v1/Qa/families/{id}", StringComparison.Ordinal), service);
        string action = JsonSerializer.Serialize(ofAction.Data);
        Assert.Contains("\"Endpoint\"", action, StringComparison.Ordinal);
        Assert.Contains("GET /api/v1/Qa/families/{id}", action, StringComparison.Ordinal);
    }
}

public sealed class WorkspaceHostReadRangesUnitTests
{
    [Fact]
    public void TopLevelLineParametersFoldIntoTheTarget()
    {
        Assert.Equal("A.cs:10-20", ReadRequest.WithLines("A.cs", 10, 20));
        Assert.Equal("A.cs:10-69", ReadRequest.WithLines("A.cs", 10, null));
        Assert.Equal("A.cs", ReadRequest.WithLines("A.cs", null, 20));
    }
}

public sealed class WorkspaceHostModeApplyTests : WorkspaceHostIsolatedBase
{
    [Fact]
    public async Task ModeApplyCommitsInOneCallInsteadOfASecondPreview()
    {
        string path = Path.Combine(_root, "Ranged.cs");
        await File.WriteAllTextAsync(path, ReadRangeFixtureContent.RangeFixture);
        _host.ReloadFromDisk(path);

        AgentResult result = await _host.RefactorAsync(new AgentRequest(Operation: "rename", Target: "Ranged.cs:6", Mode: "apply",
            Arguments: JsonSerializer.SerializeToElement(new { newName = "Last" })));

        Assert.NotEqual("error", result.Status, StringComparer.OrdinalIgnoreCase);
        Assert.Contains("public int Last()", await File.ReadAllTextAsync(path), StringComparison.Ordinal);
    }
}

#pragma warning restore CS1591
