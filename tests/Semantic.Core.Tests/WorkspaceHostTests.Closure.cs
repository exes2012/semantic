#pragma warning disable CS1591 // Test fixtures are executable contracts, not public library API.
using System.Text.Json;
using Xunit;

namespace Semantic.Core.Tests;

public sealed class ClosureWorkspaceHostFixture : IAsyncLifetime
{
    internal string Root { get; private set; } = null!;
    internal WorkspaceHost Host { get; private set; } = null!;

    public async Task InitializeAsync()
    {
        (Root, Host) = await WorkspaceHostTestFixtureFactory.CreateBaseHostAsync(async root =>
        {
            string manyCallers = string.Join(" ", Enumerable.Range(0, 25).Select(i => $"public void M{i}() => Shared.Log();"));
            var files = new Dictionary<string, string>
            {
                ["FeatureEntry.cs"] = "namespace Fixture; public class FeatureEntry { private readonly IGreeter _g; public FeatureEntry(IGreeter g) { _g = g; } public GreetingDto Run() => _g.Hello(); }",
                ["IGreeter.cs"] = "namespace Fixture; public interface IGreeter { GreetingDto Hello(); }",
                ["Greeter.cs"] = "namespace Fixture; public class Greeter : IGreeter { public GreetingDto Hello() => new GreetingDto(TextFormat.Format(\"hi\")); }",
                ["TextFormat.cs"] = "namespace Fixture; public static class TextFormat { public static string Format(string s) => s.Trim(); }",
                ["GreetingDto.cs"] = "namespace Fixture; public sealed record GreetingDto(string Text);",
                ["Unrelated.cs"] = "namespace Fixture; public class Unrelated { public int Nothing() => 0; }",
                ["HubEntry.cs"] = "namespace HubFixture; public class HubEntry { public void Run() => Shared.Log(); }",
                ["Shared.cs"] = "namespace HubFixture; public static class Shared { public static void Log() => Beyond.Go(); }",
                ["Beyond.cs"] = "namespace HubFixture; public static class Beyond { public static void Go() { } }",
                ["Many.cs"] = $"namespace HubFixture; public class Many {{ {manyCallers} }}",
                ["FileViews.cs"] = "namespace Fixture; public class FileViews { public int One() => 1; }",
                ["LineTargets.cs"] = """
                    namespace Fixture;
                    public class LineTargets
                    {
                        public int First() => 1;
                        public int Second() => First();
                    }
                    """,
            };
            foreach (var (name, text) in files)
                await File.WriteAllTextAsync(Path.Combine(root, name), text);
        });
    }

    public Task DisposeAsync()
    {
        WorkspaceHostTestFixtureFactory.DisposeHostAndTemp(Root, Host);
        return Task.CompletedTask;
    }
}

public sealed class WorkspaceHostClosureReadOnlyTests(ClosureWorkspaceHostFixture fixture)
    : IClassFixture<ClosureWorkspaceHostFixture>
{
    private static readonly JsonSerializerOptions _webJson = new(JsonSerializerDefaults.Web);

    [Fact]
    public async Task ClosureFollowsCallsThroughInterfacesToImplementationsAndSignatureTypes()
    {
        AgentResult result = await fixture.Host.ReadAsync(new AgentRequest(Target: "T:Fixture.FeatureEntry", View: "closure"));

        Assert.Equal("ok", result.Status);
        using JsonDocument json = JsonDocument.Parse(JsonSerializer.Serialize(result.Data, _webJson));
        var reached = json.RootElement.GetProperty("items").EnumerateArray()
            .ToDictionary(item => Path.GetFileName(item.GetProperty("file").GetString()!), item => item.GetProperty("via").GetString());
        Assert.Equal("call", reached["FeatureEntry.cs"]);
        Assert.Equal("call", reached["Greeter.cs"]);
        Assert.Equal("call", reached["TextFormat.cs"]);
        Assert.Equal("call", reached["IGreeter.cs"]);
        Assert.Equal("type", reached["GreetingDto.cs"]);
        Assert.False(reached.ContainsKey("Unrelated.cs"));
        string[] byDepth = json.RootElement.GetProperty("items").EnumerateArray()
            .Where(item => item.GetProperty("via").GetString() == "call")
            .Select(item => $"{Path.GetFileName(item.GetProperty("file").GetString())}:{item.GetProperty("depth").GetInt32()}")
            .ToArray();
        Assert.Equal(["FeatureEntry.cs:0", "IGreeter.cs:1", "Greeter.cs:2", "TextFormat.cs:3"], byDepth);
    }

    [Fact]
    public async Task ClosureStopsAtHubMethodsSoSharedInfrastructureDoesNotGlueFeatures()
    {
        AgentResult result = await fixture.Host.ReadAsync(new AgentRequest(Target: "T:HubFixture.HubEntry", View: "closure"));

        Assert.Equal("ok", result.Status);
        using JsonDocument json = JsonDocument.Parse(JsonSerializer.Serialize(result.Data, _webJson));
        var reached = json.RootElement.GetProperty("items").EnumerateArray()
            .ToDictionary(item => Path.GetFileName(item.GetProperty("file").GetString()!), item => item.GetProperty("via").GetString());
        Assert.Equal("call", reached["HubEntry.cs"]);
        Assert.Equal("hub", reached["Shared.cs"]);
        Assert.False(reached.ContainsKey("Beyond.cs"));
    }

    [Fact]
    public async Task ReadingAFileBodyReturnsItsTextAndASymbolViewOfAFileIsAnError()
    {
        AgentResult body = await fixture.Host.ReadAsync(new AgentRequest(Target: "FileViews.cs", View: "body"));
        Assert.Equal("File content.", body.Summary);
        Assert.Contains("public int One()", JsonSerializer.Serialize(body.Data), StringComparison.Ordinal);

        AgentResult callers = await fixture.Host.ReadAsync(new AgentRequest(Target: "FileViews.cs", View: "callers"));
        Assert.Equal("Error", callers.Status, ignoreCase: true);
        Assert.Contains("is a file", callers.Summary, StringComparison.Ordinal);
    }

    [Fact]
    public async Task AFileLineTargetResolvesTheMemberDeclaredOnThatLine()
    {
        AgentResult preview = await fixture.Host.RefactorAsync(new AgentRequest(Operation: "rename", Target: "LineTargets.cs:4",
            Arguments: JsonSerializer.SerializeToElement(new { newName = "Primary" })));
        RefactorPreview prepared = Assert.IsType<RefactorPreview>(preview.Data);
        string diff = string.Join(Environment.NewLine, prepared.Diff);
        Assert.Contains("=> Primary();", diff, StringComparison.Ordinal);
        Assert.Single(prepared.Files);
    }
}

public sealed class WorkspaceHostImplementsWildcardTests : WorkspaceHostIsolatedBase
{
    [Fact]
    public async Task AWildcardQueryWithImplementsListsTheImplementingTypesOnly()
    {
        string path = Path.Combine(_root, "Implementers.cs");
        await File.WriteAllTextAsync(path, "namespace Fixture; public interface IStep { void Run(); } " +
            "public class FirstStep : IStep { public void Run() {} } public class SecondStep : IStep { public void Run() {} } public class Other {}");
        _host.ReloadFromDisk(path);

        AgentResult result = await _host.SearchAsync(new AgentRequest(Query: "*", Kind: "symbol",
            Arguments: JsonSerializer.SerializeToElement(new { implements = "IStep" })));
        string json = JsonSerializer.Serialize(result.Data);
        Assert.Contains("FirstStep", json, StringComparison.Ordinal);
        Assert.Contains("SecondStep", json, StringComparison.Ordinal);
        Assert.DoesNotContain("Run()", json, StringComparison.Ordinal);
        Assert.DoesNotContain("Other", json, StringComparison.Ordinal);

        foreach (string query in new[] { "", "IStep" })
        {
            AgentResult same = await _host.SearchAsync(new AgentRequest(Query: query, Kind: "symbol",
                Arguments: JsonSerializer.SerializeToElement(new { implements = "IStep" })));
            Assert.Contains("SecondStep", JsonSerializer.Serialize(same.Data), StringComparison.Ordinal);
        }
    }
}

public sealed class WorkspaceHostRenameTypeFileTests : WorkspaceHostIsolatedBase
{
    [Fact]
    public async Task RenamingATypeByFileLineAlsoRenamesItsFileAndApplyCommits()
    {
        string path = Path.Combine(_root, "OldGate.cs");
        await File.WriteAllTextAsync(path, """
            namespace Fixture;
            public class OldGate
            {
                public int Check() => 1;
            }
            """);
        await File.WriteAllTextAsync(Path.Combine(_root, "GateUser.cs"),
            "namespace Fixture; public class GateUser { public int Use(OldGate gate) => gate.Check(); }");
        _host.Dispose();
        _host = await WorkspaceHost.LoadAsync(Path.Combine(_root, "Fixture.sln"), "Debug", allowAutoRestore: false);

        AgentResult preview = await _host.RefactorAsync(new AgentRequest(Operation: "rename", Target: "OldGate.cs:2",
            Arguments: JsonSerializer.SerializeToElement(new { newName = "NewGate" })));
        RefactorPreview prepared = Assert.IsType<RefactorPreview>(preview.Data);
        Assert.Contains(prepared.Files, file => file.EndsWith("NewGate.cs", StringComparison.Ordinal));
        Assert.True(File.Exists(path));

        AgentResult apply = await _host.RefactorAsync(new AgentRequest(Operation: "apply", Target: prepared.Transaction));
        Assert.NotEqual("error", apply.Status, StringComparer.OrdinalIgnoreCase);
        Assert.Contains("created NewGate.cs; deleted OldGate.cs", apply.Summary, StringComparison.Ordinal);
        Assert.False(File.Exists(path));
        string renamed = await File.ReadAllTextAsync(Path.Combine(_root, "NewGate.cs"));
        Assert.Contains("class NewGate", renamed, StringComparison.Ordinal);
        Assert.Contains("Use(NewGate gate)", await File.ReadAllTextAsync(Path.Combine(_root, "GateUser.cs")), StringComparison.Ordinal);
    }
}

#pragma warning restore CS1591
