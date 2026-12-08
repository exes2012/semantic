#pragma warning disable CS1591 // Test fixtures are executable contracts, not public library API.
using System.Text.Json;
using Xunit;

namespace Semantic.Core.Tests;

public sealed partial class WorkspaceHostTests
{
    /// <summary>Haiku bench e2: the commit and the file watcher both reloaded a created file, the solution held
    /// it twice, and every call into the renamed type became CS0121 "ambiguous".</summary>
    [Fact]
    public async Task ConcurrentReloadsOfACreatedFileAddItOnce()
    {
        string path = Path.Combine(_root, "Created.cs");
        await File.WriteAllTextAsync(path, "namespace Fixture; public class CreatedOnce { }");

        Parallel.For(0, 16, _ => _host.ReloadFromDisk(path));

        AgentResult result = await _host.SearchAsync(new AgentRequest(Query: "CreatedOnce", Kind: "symbol"));
        Assert.Single(Assert.IsAssignableFrom<IEnumerable<SymbolHit>>(result.Data));
    }

    [Fact]
    public async Task ACommitSaysWhetherTheChangedFilesCompile()
    {
        string path = Path.Combine(_root, "Ranged.cs");
        await File.WriteAllTextAsync(path, RangeFixture);
        _host.ReloadFromDisk(path);

        AgentResult result = await _host.RefactorAsync(new AgentRequest(Operation: "rename", Target: "Ranged.cs:6", Mode: "apply",
            Arguments: JsonSerializer.SerializeToElement(new { newName = "Last" })));

        Assert.Contains("compile", result.Summary, StringComparison.OrdinalIgnoreCase);
    }

    [Fact]
    public async Task ACommitFindsItsTransactionInTheArguments()
    {
        string path = Path.Combine(_root, "Ranged.cs");
        await File.WriteAllTextAsync(path, RangeFixture);
        _host.ReloadFromDisk(path);
        RefactorPreview preview = Assert.IsType<RefactorPreview>((await _host.RefactorAsync(new AgentRequest(
            Operation: "rename", Target: "Ranged.cs:6", Arguments: JsonSerializer.SerializeToElement(new { newName = "Last" })))).Data);

        AgentResult commit = await _host.RefactorAsync(new AgentRequest(Operation: "commit",
            Arguments: JsonSerializer.SerializeToElement(new { transaction = preview.Transaction })));

        Assert.NotEqual("error", commit.Status, StringComparer.OrdinalIgnoreCase);
        Assert.Contains("public int Last()", await File.ReadAllTextAsync(path), StringComparison.Ordinal);
    }

    [Fact]
    public async Task AnInheritsFilterAcceptsATrailingPartOfTheFullName()
    {
        string path = Path.Combine(_root, "Commands.cs");
        await File.WriteAllTextAsync(path,
            "namespace Fixture.Plugins { public abstract class BaseCommand { } public class OpenCommand : BaseCommand { } }");
        _host.ReloadFromDisk(path);

        AgentResult result = await _host.SearchAsync(new AgentRequest(Query: "*", Kind: "symbol",
            Arguments: JsonSerializer.SerializeToElement(new { inherits = "Plugins.BaseCommand" })));

        Assert.Contains("OpenCommand", JsonSerializer.Serialize(result.Data), StringComparison.Ordinal);
    }

    [Fact]
    public async Task ACallerWithManyCallSitesSaysHowManyWereLeftOut()
    {
        string path = Path.Combine(_root, "Many.cs");
        string calls = string.Concat(Enumerable.Range(0, 14).Select(_ => "        Target();\n"));
        await File.WriteAllTextAsync(path,
            "namespace Fixture;\npublic class Many\n{\n    public void Target() { }\n    public void Caller()\n    {\n" + calls + "    }\n}\n");
        _host.ReloadFromDisk(path);

        AgentResult result = await _host.ReadAsync(new AgentRequest(Target: "Many.cs:4", View: "callers"));

        // The default encoder writes '+' as +.
        Assert.Contains("2 more call sites", JsonSerializer.Serialize(result.Data), StringComparison.Ordinal);
    }

    /// <summary>Haiku bench h6 q1: a regex hit in a fixture excluded by Compile Remove was counted as a class.</summary>
    [Fact]
    public async Task ATextHitInAFileNoProjectCompilesIsMarked()
    {
        string compiled = Path.Combine(_root, "Compiled.cs");
        await File.WriteAllTextAsync(compiled, "namespace Fixture; public class Compiled { } // StrayMarker");
        _host.ReloadFromDisk(compiled);
        await File.WriteAllTextAsync(Path.Combine(_root, "Stray.cs"), "// StrayMarker in a file the workspace never loaded");

        AgentResult result = await _host.SearchAsync(new AgentRequest(Query: "StrayMarker", Kind: "text",
            Arguments: JsonDocument.Parse("""{"extensions":[".cs"]}""").RootElement.Clone()));

        using JsonDocument json = JsonDocument.Parse(JsonSerializer.Serialize(result.Data));
        JsonElement items = json.RootElement.TryGetProperty("Items", out JsonElement pascal) ? pascal : json.RootElement.GetProperty("items");
        JsonElement[] files = [.. items.EnumerateArray()];
        Assert.Contains(files, file => file.GetProperty("file").GetString() == "Stray.cs" && file.TryGetProperty("notCompiled", out _));
        Assert.Contains(files, file => file.GetProperty("file").GetString() == "Compiled.cs" && !file.TryGetProperty("notCompiled", out _));
    }

    /// <summary>Haiku bench h7w q5: a caller with [InlineData(...)] made callers fail with "TypedConstant is an array".</summary>
    [Fact]
    public async Task CallersFromAMethodWithAnArrayAttributeArgumentStillAnswer()
    {
        string path = Path.Combine(_root, "Gate.cs");
        await File.WriteAllTextAsync(path, """
            namespace Fixture;
            public sealed class InlineDataAttribute : System.Attribute { public InlineDataAttribute(params object[] data) { } }
            public static class Gate { public static void Ensure(bool allowed) { } }
            public class GateTests
            {
                [InlineData(true, false)]
                public void Matrix(bool allowed) => Gate.Ensure(allowed);
            }
            """);
        _host.ReloadFromDisk(path);

        AgentResult result = await _host.ReadAsync(new AgentRequest(Target: "Gate.cs:3", View: "callers"));

        Assert.NotEqual("error", result.Status, StringComparer.OrdinalIgnoreCase);
        Assert.Contains("Matrix", JsonSerializer.Serialize(result.Data), StringComparison.Ordinal);
    }

    [Fact]
    public async Task AWildcardQueryWithoutArgumentsListsSymbols()
    {
        string path = Path.Combine(_root, "Wild.cs");
        await File.WriteAllTextAsync(path, "namespace Fixture; public class WildOne { }");
        _host.ReloadFromDisk(path);

        AgentResult result = await _host.SearchAsync(new AgentRequest(Query: "Wild*", Kind: "symbol"));

        Assert.Contains("WildOne", JsonSerializer.Serialize(result.Data), StringComparison.Ordinal);
    }

    /// <summary>Sweep1: every view on a namespace handle failed with "Path escapes the solution root".</summary>
    [Fact]
    public async Task ANamespaceTargetListsItsTypes()
    {
        string path = Path.Combine(_root, "Spaced.cs");
        await File.WriteAllTextAsync(path, "namespace Fixture.Spaced; public class Alpha { } public interface IBeta { }");
        _host.ReloadFromDisk(path);

        foreach (string view in new[] { "auto", "callers", "references" })
        {
            AgentResult result = await _host.ReadAsync(new AgentRequest(Target: "N:Fixture.Spaced", View: view));

            Assert.NotEqual("error", result.Status, StringComparer.OrdinalIgnoreCase);
            string data = JsonSerializer.Serialize(result.Data);
            Assert.Contains("Alpha", data, StringComparison.Ordinal);
            Assert.Contains("IBeta", data, StringComparison.Ordinal);
        }
    }

    [Fact]
    public async Task ANamespaceWithOnlyNestedNamespacesListsTheirTypes()
    {
        string path = Path.Combine(_root, "Nested.cs");
        await File.WriteAllTextAsync(path, "namespace Outer.Inner; public class Deep { }");
        _host.ReloadFromDisk(path);

        AgentResult result = await _host.ReadAsync(new AgentRequest(Target: "N:Outer"));

        Assert.NotEqual("error", result.Status, StringComparer.OrdinalIgnoreCase);
        Assert.Contains("Deep", JsonSerializer.Serialize(result.Data), StringComparison.Ordinal);
    }

    /// <summary>Sweep3: the call graph keyed "x.Ext()" by the reduced extension method's id, which no
    /// declaration has, so callers of an extension method were an exact-looking zero.</summary>
    [Fact]
    public async Task CallersOfAnExtensionMethodIncludeInstanceSyntaxCalls()
    {
        string path = Path.Combine(_root, "Ext.cs");
        await File.WriteAllTextAsync(path, """
            namespace Fixture;
            public static class TextExtensions { public static int Twice(this string value) => value.Length * 2; }
            public class ExtUser { public int Use() => "ab".Twice(); }
            """);
        _host.ReloadFromDisk(path);

        AgentResult result = await _host.ReadAsync(new AgentRequest(Target: "Ext.cs:2", View: "callers"));

        Assert.Contains("ExtUser.Use", JsonSerializer.Serialize(result.Data), StringComparison.Ordinal);
    }

    /// <summary>Sweep3: a method calling only EF's CountAsync answered "No callees": referenced-assembly callees
    /// were dropped.</summary>
    [Fact]
    public async Task CalleesIncludeReferencedAssemblyMethods()
    {
        using WorkspaceHost host = await LoadCoreLibProjectAsync("Outward", """
            namespace Outward;
            public class Shouter { public string Shout(string value) => value.ToUpperInvariant(); }
            """);

        AgentResult result = await host.ReadAsync(new AgentRequest(Target: "Outward.cs:2", View: "callees"));

        string data = JsonSerializer.Serialize(result.Data);
        Assert.Contains("ToUpperInvariant", data, StringComparison.Ordinal);
        Assert.Contains("\"external\":true", data, StringComparison.Ordinal);
    }

    /// <summary>Sweep4: "new Dto { ... }" on a class without a constructor resolved to no syntax, dropped out of
    /// callees and sent every such call into a full document scan.</summary>
    [Fact]
    public async Task CalleesIncludeAnImplicitConstructor()
    {
        using WorkspaceHost host = await LoadCoreLibProjectAsync("Implicit", """
            namespace Implicit;
            public class PlainDto { public int Id { get; set; } }
            public class DtoFactory
            {
                public PlainDto Make() => new PlainDto { Id = 1 };
            }
            """);

        AgentResult result = await host.ReadAsync(new AgentRequest(Target: "Implicit.cs:5", View: "callees"));

        Assert.Contains("PlainDto.PlainDto()", JsonSerializer.Serialize(result.Data), StringComparison.Ordinal);
    }

    /// <summary>A one-file project bound to the running CoreLib. The shared fixture is never restored and binds
    /// no BCL, so external calls and object construction do not bind there.</summary>
    private async Task<WorkspaceHost> LoadCoreLibProjectAsync(string name, string source)
    {
        string root = Path.Combine(_root, name.ToLowerInvariant());
        Directory.CreateDirectory(root);
        await File.WriteAllTextAsync(Path.Combine(root, name + ".csproj"), $"""
            <Project Sdk="Microsoft.NET.Sdk">
              <PropertyGroup><TargetFramework>net8.0</TargetFramework><DisableImplicitFrameworkReferences>true</DisableImplicitFrameworkReferences></PropertyGroup>
              <ItemGroup><Reference Include="System.Private.CoreLib"><HintPath>{typeof(object).Assembly.Location}</HintPath></Reference></ItemGroup>
            </Project>
            """);
        await File.WriteAllTextAsync(Path.Combine(root, name + ".cs"), source);
        await File.WriteAllTextAsync(Path.Combine(root, name + ".sln"),
            (await File.ReadAllTextAsync(Path.Combine(_root, "Fixture.sln"))).Replace("Fixture", name, StringComparison.Ordinal));
        return await WorkspaceHost.LoadAsync(Path.Combine(root, name + ".sln"), "Debug");
    }

    [Fact]
    public async Task ALineDeclaringALocalResolvesToItsMethod()
    {
        string path = Path.Combine(_root, "Local.cs");
        await File.WriteAllTextAsync(path, """
            namespace Fixture;
            public class LocalHolder
            {
                public int Compute()
                {
                    var total = Twice(2);
                    return total;
                }
                public int Twice(int value) => value * 2;
                public int Caller() => Compute();
            }
            """);
        _host.ReloadFromDisk(path);

        AgentResult result = await _host.ReadAsync(new AgentRequest(Target: "Local.cs:6", View: "callers"));

        Assert.NotEqual("error", result.Status, StringComparer.OrdinalIgnoreCase);
        Assert.Contains("Caller", JsonSerializer.Serialize(result.Data), StringComparison.Ordinal);
    }

    [Theory]
    [InlineData("inherits")]
    [InlineData("implements")]
    public async Task InheritsAndImplementsAcceptAnInterfaceOrABaseClass(string filter)
    {
        string path = Path.Combine(_root, "Handlers.cs");
        await File.WriteAllTextAsync(path, """
            namespace Fixture;
            public interface IEventHandler { }
            public abstract class HandlerBase { }
            public class ByInterface : IEventHandler { }
            public class ByBase : HandlerBase { }
            """);
        _host.ReloadFromDisk(path);

        string byInterface = JsonSerializer.Serialize((await _host.SearchAsync(new AgentRequest(Query: "*", Kind: "symbol",
            Arguments: JsonDocument.Parse($$"""{"{{filter}}":"IEventHandler"}""").RootElement.Clone()))).Data);
        string byBase = JsonSerializer.Serialize((await _host.SearchAsync(new AgentRequest(Query: "*", Kind: "symbol",
            Arguments: JsonDocument.Parse($$"""{"{{filter}}":"HandlerBase"}""").RootElement.Clone()))).Data);

        Assert.Contains("ByInterface", byInterface, StringComparison.Ordinal);
        Assert.Contains("ByBase", byBase, StringComparison.Ordinal);
    }

    [Fact]
    public async Task APhraseQueryWithFiltersIsNotANameFilter()
    {
        string path = Path.Combine(_root, "Notifier.cs");
        await File.WriteAllTextAsync(path, """
            namespace Fixture;
            public interface INotifier { }
            public class HubNotifier : INotifier { }
            """);
        _host.ReloadFromDisk(path);

        AgentResult result = await _host.SearchAsync(new AgentRequest(Query: "implementers of the notifier", Kind: "symbol",
            Arguments: JsonDocument.Parse("""{"implements":"INotifier","symbolKinds":["class"]}""").RootElement.Clone()));

        Assert.Contains("HubNotifier", JsonSerializer.Serialize(result.Data), StringComparison.Ordinal);
    }

    [Fact]
    public async Task AnOffsetOnAFileWithoutAViewReadsThoseLines()
    {
        string path = Path.Combine(_root, "Lines.cs");
        await File.WriteAllTextAsync(path, string.Join('\n', Enumerable.Range(1, 30).Select(line => $"// line {line}")));
        _host.ReloadFromDisk(path);

        AgentResult result = await _host.ReadAsync(new AgentRequest(Target: "Lines.cs", Offset: 20, Limit: 3));

        string data = JsonSerializer.Serialize(result.Data);
        Assert.Contains("line 20", data, StringComparison.Ordinal);
        Assert.Contains("line 22", data, StringComparison.Ordinal);
        Assert.DoesNotContain("line 23", data, StringComparison.Ordinal);
    }

    [Fact]
    public async Task AnEmptyCallersViewSaysTheZeroIsExact()
    {
        string path = Path.Combine(_root, "Lonely.cs");
        await File.WriteAllTextAsync(path, "namespace Fixture; public class Lonely { public int Unused() => 1; }");
        _host.ReloadFromDisk(path);

        AgentResult result = await _host.ReadAsync(new AgentRequest(Target: "Lonely.cs:1", View: "callers"));

        Assert.StartsWith("No callers", result.Summary, StringComparison.Ordinal);
    }
}
