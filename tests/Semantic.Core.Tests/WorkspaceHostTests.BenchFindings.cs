#pragma warning disable CS1591 // Test fixtures are executable contracts, not public library API.
using System.Text.Json;
using Xunit;

namespace Semantic.Core.Tests;

public sealed class CoreLibWorkspaceHostFixture : IAsyncLifetime
{
    private string _root = null!;
    internal WorkspaceHost Host { get; private set; } = null!;

    public async Task InitializeAsync()
    {
        _root = Path.Combine(Path.GetTempPath(), "semantic-corelib", Guid.NewGuid().ToString("N"));
        Directory.CreateDirectory(_root);
        await TestSolutionHelpers.WriteOfflineClearNuGetConfigAsync(_root);
        await File.WriteAllTextAsync(Path.Combine(_root, "CoreLibSample.csproj"), $"""
            <Project Sdk="Microsoft.NET.Sdk">
              <PropertyGroup><TargetFramework>net8.0</TargetFramework><DisableImplicitFrameworkReferences>true</DisableImplicitFrameworkReferences></PropertyGroup>
              <ItemGroup><Reference Include="System.Private.CoreLib"><HintPath>{typeof(object).Assembly.Location}</HintPath></Reference></ItemGroup>
            </Project>
            """);
        await File.WriteAllTextAsync(Path.Combine(_root, "Outward.cs"), """
            namespace Outward;
            public class Shouter { public string Shout(string value) => value.ToUpperInvariant(); }
            """);
        await File.WriteAllTextAsync(Path.Combine(_root, "Implicit.cs"), """
            namespace Implicit;
            public class PlainDto { public int Id { get; set; } }
            public class DtoFactory
            {
                public PlainDto Make() => new PlainDto { Id = 1 };
            }
            """);
        await File.WriteAllTextAsync(Path.Combine(_root, "CoreLibSample.sln"), """
            Microsoft Visual Studio Solution File, Format Version 12.00
            # Visual Studio Version 17
            Project("{FAE04EC0-301F-11D3-BF4B-00C04F79EFBC}") = "CoreLibSample", "CoreLibSample.csproj", "{11111111-1111-1111-1111-111111111111}"
            EndProject
            Global
            GlobalSection(SolutionConfigurationPlatforms) = preSolution
            Debug|Any CPU = Debug|Any CPU
            EndGlobalSection
            GlobalSection(ProjectConfigurationPlatforms) = postSolution
            {11111111-1111-1111-1111-111111111111}.Debug|Any CPU.ActiveCfg = Debug|Any CPU
            {11111111-1111-1111-1111-111111111111}.Debug|Any CPU.Build.0 = Debug|Any CPU
            EndGlobalSection
            EndGlobal
            """);
        Host = await WorkspaceHost.LoadAsync(Path.Combine(_root, "CoreLibSample.sln"), "Debug", allowAutoRestore: false);
    }

    public Task DisposeAsync()
    {
        Host.Dispose();
        TestSolutionHelpers.TryDeleteFile(Indexing.DocumentIndexCache.CachePath(Path.Combine(_root, "CoreLibSample.sln")));
        TestSolutionHelpers.TryDeleteDirectory(_root);
        return Task.CompletedTask;
    }
}

public sealed class WorkspaceHostCoreLibReadOnlyTests(CoreLibWorkspaceHostFixture fixture)
    : IClassFixture<CoreLibWorkspaceHostFixture>
{
    /// <summary>Sweep3: a method calling only EF's CountAsync answered "No callees": referenced-assembly callees
    /// were dropped.</summary>
    [Fact]
    public async Task CalleesIncludeReferencedAssemblyMethods()
    {
        AgentResult result = await fixture.Host.ReadAsync(new AgentRequest(Target: "Outward.cs:2", View: "callees"));

        string data = JsonSerializer.Serialize(result.Data);
        Assert.Contains("ToUpperInvariant", data, StringComparison.Ordinal);
        Assert.Contains("\"external\":true", data, StringComparison.Ordinal);
    }

    /// <summary>Sweep4: "new Dto { ... }" on a class without a constructor resolved to no syntax, dropped out of
    /// callees and sent every such call into a full document scan.</summary>
    [Fact]
    public async Task CalleesIncludeAnImplicitConstructor()
    {
        AgentResult result = await fixture.Host.ReadAsync(new AgentRequest(Target: "Implicit.cs:5", View: "callees"));

        Assert.Contains("PlainDto.PlainDto()", JsonSerializer.Serialize(result.Data), StringComparison.Ordinal);
    }
}

public sealed partial class WorkspaceHostExtendedReadOnlyTests
{
    [Fact]
    public async Task AnInheritsFilterAcceptsATrailingPartOfTheFullName()
    {
        AgentResult result = await _host.SearchAsync(new AgentRequest(Query: "*", Kind: "symbol",
            Arguments: JsonSerializer.SerializeToElement(new { inherits = "Plugins.BaseCommand" })));

        Assert.Contains("OpenCommand", JsonSerializer.Serialize(result.Data), StringComparison.Ordinal);
    }

    [Fact]
    public async Task ACallerWithManyCallSitesSaysHowManyWereLeftOut()
    {
        AgentResult result = await _host.ReadAsync(new AgentRequest(Target: "Many.cs:4", View: "callers"));

        // The default encoder writes '+' as +.
        Assert.Contains("2 more call sites", JsonSerializer.Serialize(result.Data), StringComparison.Ordinal);
    }

    /// <summary>Haiku bench h7w q5: a caller with [InlineData(...)] made callers fail with "TypedConstant is an array".</summary>
    [Fact]
    public async Task CallersFromAMethodWithAnArrayAttributeArgumentStillAnswer()
    {
        AgentResult result = await _host.ReadAsync(new AgentRequest(Target: "Gate.cs:3", View: "callers"));

        Assert.NotEqual("error", result.Status, StringComparer.OrdinalIgnoreCase);
        Assert.Contains("Matrix", JsonSerializer.Serialize(result.Data), StringComparison.Ordinal);
    }

    [Fact]
    public async Task AWildcardQueryWithoutArgumentsListsSymbols()
    {
        AgentResult result = await _host.SearchAsync(new AgentRequest(Query: "Wild*", Kind: "symbol"));

        Assert.Contains("WildOne", JsonSerializer.Serialize(result.Data), StringComparison.Ordinal);
    }

    /// <summary>Sweep1: every view on a namespace handle failed with "Path escapes the solution root".</summary>
    [Fact]
    public async Task ANamespaceTargetListsItsTypes()
    {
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
        AgentResult result = await _host.ReadAsync(new AgentRequest(Target: "N:Outer"));

        Assert.NotEqual("error", result.Status, StringComparer.OrdinalIgnoreCase);
        Assert.Contains("Deep", JsonSerializer.Serialize(result.Data), StringComparison.Ordinal);
    }

    /// <summary>Sweep3: the call graph keyed "x.Ext()" by the reduced extension method's id, which no
    /// declaration has, so callers of an extension method were an exact-looking zero.</summary>
    [Fact]
    public async Task CallersOfAnExtensionMethodIncludeInstanceSyntaxCalls()
    {
        AgentResult result = await _host.ReadAsync(new AgentRequest(Target: "Ext.cs:2", View: "callers"));

        Assert.Contains("ExtUser.Use", JsonSerializer.Serialize(result.Data), StringComparison.Ordinal);
    }

    [Fact]
    public async Task ALineDeclaringALocalResolvesToItsMethod()
    {
        AgentResult result = await _host.ReadAsync(new AgentRequest(Target: "Local.cs:6", View: "callers"));

        Assert.NotEqual("error", result.Status, StringComparer.OrdinalIgnoreCase);
        Assert.Contains("Caller", JsonSerializer.Serialize(result.Data), StringComparison.Ordinal);
    }

    [Theory]
    [InlineData("inherits")]
    [InlineData("implements")]
    public async Task InheritsAndImplementsAcceptAnInterfaceOrABaseClass(string filter)
    {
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
        AgentResult result = await _host.SearchAsync(new AgentRequest(Query: "implementers of the notifier", Kind: "symbol",
            Arguments: JsonDocument.Parse("""{"implements":"INotifier","symbolKinds":["class"]}""").RootElement.Clone()));

        Assert.Contains("HubNotifier", JsonSerializer.Serialize(result.Data), StringComparison.Ordinal);
    }

    [Fact]
    public async Task AnOffsetOnAFileWithoutAViewReadsThoseLines()
    {
        AgentResult result = await _host.ReadAsync(new AgentRequest(Target: "Lines.cs", Offset: 20, Limit: 3));

        string data = JsonSerializer.Serialize(result.Data);
        Assert.Contains("line 20", data, StringComparison.Ordinal);
        Assert.Contains("line 22", data, StringComparison.Ordinal);
        Assert.DoesNotContain("line 23", data, StringComparison.Ordinal);
    }

    [Fact]
    public async Task AnEmptyCallersViewSaysTheZeroIsExact()
    {
        AgentResult result = await _host.ReadAsync(new AgentRequest(Target: "Lonely.cs:1", View: "callers"));

        Assert.StartsWith("No callers", result.Summary, StringComparison.Ordinal);
    }
}

public sealed class WorkspaceHostConcurrentReloadTests : WorkspaceHostIsolatedBase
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
}

public sealed class WorkspaceHostCommitCompileSummaryTests : WorkspaceHostIsolatedBase
{
    [Fact]
    public async Task ACommitSaysWhetherTheChangedFilesCompile()
    {
        string path = Path.Combine(_root, "Ranged.cs");
        await File.WriteAllTextAsync(path, ReadRangeFixtureContent.RangeFixture);
        _host.ReloadFromDisk(path);

        AgentResult result = await _host.RefactorAsync(new AgentRequest(Operation: "rename", Target: "Ranged.cs:6", Mode: "apply",
            Arguments: JsonSerializer.SerializeToElement(new { newName = "Last" })));

        Assert.Contains("compile", result.Summary, StringComparison.OrdinalIgnoreCase);
    }
}

public sealed class WorkspaceHostCommitArgsTxTests : WorkspaceHostIsolatedBase
{
    [Fact]
    public async Task ACommitFindsItsTransactionInTheArguments()
    {
        string path = Path.Combine(_root, "Ranged.cs");
        await File.WriteAllTextAsync(path, ReadRangeFixtureContent.RangeFixture);
        _host.ReloadFromDisk(path);
        RefactorPreview preview = Assert.IsType<RefactorPreview>((await _host.RefactorAsync(new AgentRequest(
            Operation: "rename", Target: "Ranged.cs:6", Arguments: JsonSerializer.SerializeToElement(new { newName = "Last" })))).Data);

        AgentResult commit = await _host.RefactorAsync(new AgentRequest(Operation: "commit",
            Arguments: JsonSerializer.SerializeToElement(new { transaction = preview.Transaction })));

        Assert.NotEqual("error", commit.Status, StringComparer.OrdinalIgnoreCase);
        Assert.Contains("public int Last()", await File.ReadAllTextAsync(path), StringComparison.Ordinal);
    }
}

public sealed class WorkspaceHostStrayTextTests : WorkspaceHostIsolatedBase
{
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
}

#pragma warning restore CS1591
