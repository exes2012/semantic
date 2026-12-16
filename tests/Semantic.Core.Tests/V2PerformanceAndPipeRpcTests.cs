#pragma warning disable CS1591 // Test fixtures are executable contracts, not public library API.
using System.Collections.Concurrent;
using System.Diagnostics;
using System.Reflection;
using System.Text.Json;
using Semantic.Core.Indexing;
using Microsoft.CodeAnalysis;
using Xunit;

namespace Semantic.Core.Tests;

internal sealed class V2PerfSolutionContext : IDisposable
{
    internal string Root { get; }
    internal string SlnPath { get; }
    internal string LibFile { get; }
    internal string AppFile { get; }
    internal string HelperFile { get; }

    internal V2PerfSolutionContext()
    {
        Root = Path.Combine(Path.GetTempPath(), "semantic-v2-tests", Guid.NewGuid().ToString("N"));
        Directory.CreateDirectory(Path.Combine(Root, "Lib"));
        Directory.CreateDirectory(Path.Combine(Root, "App"));
        TestSolutionHelpers.WriteOfflineClearNuGetConfig(Root);

        string coreLibPath = typeof(object).Assembly.Location;
        File.WriteAllText(Path.Combine(Root, "Lib", "Lib.csproj"), $"""
            <Project Sdk="Microsoft.NET.Sdk">
              <PropertyGroup>
                <TargetFramework>net8.0</TargetFramework>
                <DisableImplicitFrameworkReferences>true</DisableImplicitFrameworkReferences>
              </PropertyGroup>
              <ItemGroup>
                <Reference Include="System.Private.CoreLib"><HintPath>{coreLibPath}</HintPath></Reference>
              </ItemGroup>
            </Project>
            """);

        File.WriteAllText(Path.Combine(Root, "App", "App.csproj"), $"""
            <Project Sdk="Microsoft.NET.Sdk">
              <PropertyGroup>
                <TargetFramework>net8.0</TargetFramework>
                <DisableImplicitFrameworkReferences>true</DisableImplicitFrameworkReferences>
              </PropertyGroup>
              <ItemGroup>
                <Reference Include="System.Private.CoreLib"><HintPath>{coreLibPath}</HintPath></Reference>
                <ProjectReference Include="..\Lib\Lib.csproj" />
              </ItemGroup>
            </Project>
            """);

        LibFile = Path.Combine(Root, "Lib", "Greeter.cs");
        File.WriteAllText(LibFile, """
            namespace Lib;
            public class Greeter
            {
                public string Format(string name) => "Hello " + name;
                public int UnusedHelper() => 42;
            }
            """);

        AppFile = Path.Combine(Root, "App", "Runner.cs");
        File.WriteAllText(AppFile, """
            using Lib;
            namespace App;
            public class Runner
            {
                private readonly Greeter _greeter = new Greeter();
                public string Run(string name) => _greeter.Format(name);
                public System.Collections.Generic.List<string> GenericList() => new System.Collections.Generic.List<string>();
            }
            """);

        HelperFile = Path.Combine(Root, "App", "Helper.cs");
        File.WriteAllText(HelperFile, """
            namespace App;
            public static class Helper
            {
                public static int Double(int x) => x * 2;
            }
            """);

        SlnPath = Path.Combine(Root, "V2Fixture.sln");
        File.WriteAllText(SlnPath, """
            Microsoft Visual Studio Solution File, Format Version 12.00
            # Visual Studio Version 17
            Project("{FAE04EC0-301F-11D3-BF4B-00C04F79EFBC}") = "Lib", "Lib\Lib.csproj", "{A1111111-1111-1111-1111-111111111111}"
            EndProject
            Project("{FAE04EC0-301F-11D3-BF4B-00C04F79EFBC}") = "App", "App\App.csproj", "{B2222222-2222-2222-2222-222222222222}"
            EndProject
            Global
            GlobalSection(SolutionConfigurationPlatforms) = preSolution
            Debug|Any CPU = Debug|Any CPU
            EndGlobalSection
            GlobalSection(ProjectConfigurationPlatforms) = postSolution
            {A1111111-1111-1111-1111-111111111111}.Debug|Any CPU.ActiveCfg = Debug|Any CPU
            {A1111111-1111-1111-1111-111111111111}.Debug|Any CPU.Build.0 = Debug|Any CPU
            {B2222222-2222-2222-2222-222222222222}.Debug|Any CPU.ActiveCfg = Debug|Any CPU
            {B2222222-2222-2222-2222-222222222222}.Debug|Any CPU.Build.0 = Debug|Any CPU
            EndGlobalSection
            EndGlobal
            """);
    }

    public void Dispose()
    {
        TestSolutionHelpers.TryDeleteFile(DocumentIndexCache.CachePath(SlnPath));
        TestSolutionHelpers.TryDeleteDirectory(Root);
    }
}

public sealed class V2PerformanceAndPipeRpcTests : IDisposable
{
    private readonly string _root = Path.Combine(Path.GetTempPath(), "semantic-v2-unit", Guid.NewGuid().ToString("N"));

    [Fact]
    public void FlatIndexModelsRetainZeroRoslynSymbolsOrSyntaxNodes()
    {
        Type[] indexTypes = [typeof(SymbolRecord), typeof(CallEdge), typeof(DocumentIndexEntry), typeof(IndexSnapshot)];
        foreach (Type type in indexTypes)
        {
            foreach (PropertyInfo prop in type.GetProperties(BindingFlags.Public | BindingFlags.NonPublic | BindingFlags.Instance))
            {
                Assert.False(typeof(ISymbol).IsAssignableFrom(prop.PropertyType), $"{type.Name}.{prop.Name} must not hold ISymbol");
                Assert.False(typeof(SyntaxNode).IsAssignableFrom(prop.PropertyType), $"{type.Name}.{prop.Name} must not hold SyntaxNode");
                Assert.False(prop.PropertyType.IsGenericType && prop.PropertyType.GetGenericArguments()
                    .Any(arg => typeof(ISymbol).IsAssignableFrom(arg) || typeof(SyntaxNode).IsAssignableFrom(arg)),
                    $"{type.Name}.{prop.Name} must not hold collections of ISymbol/SyntaxNode");
            }
        }
    }

    [Fact]
    public void MetadataReferencePoolSharesInstancesAndInvalidatesOnTimestampChange()
    {
        Directory.CreateDirectory(_root);
        string tempDll = Path.Combine(_root, "PoolProbe.dll");
        File.Copy(typeof(object).Assembly.Location, tempDll, overwrite: true);

        PortableExecutableReference first = MetadataReferencePool.GetOrAdd(tempDll, MetadataReferenceProperties.Assembly);
        PortableExecutableReference second = MetadataReferencePool.GetOrAdd(tempDll, MetadataReferenceProperties.Assembly);
        Assert.Same(first, second);

        // Advance file timestamp -> pool must treat it as a fresh reference, not stale.
        File.SetLastWriteTimeUtc(tempDll, File.GetLastWriteTimeUtc(tempDll).AddSeconds(5));
        PortableExecutableReference third = MetadataReferencePool.GetOrAdd(tempDll, MetadataReferenceProperties.Assembly);
        Assert.NotSame(first, third);
    }

    [Fact]
    public async Task DebounceTokenHandlesRapidOverlappingBurstsWithoutObjectDisposedException()
    {
        var pending = new ConcurrentDictionary<string, DebounceToken>(StringComparer.OrdinalIgnoreCase);
        var tasks = new List<Task>(200);
        int completedCount = 0;

        // Reproduce back-to-back FileSystemWatcher.Changed bursts (<1ms apart) on the same path.
        for (int i = 0; i < 200; i++)
        {
            var next = new DebounceToken();
            CancellationToken token = next.Token;
            pending.AddOrUpdate("RapidFile.cs", next, (_, old) =>
            {
                old.Cancel();
                return next;
            });
            tasks.Add(Task.Run(async () =>
            {
                try
                {
                    await Task.Delay(25, token);
                    Interlocked.Increment(ref completedCount);
                }
                catch (OperationCanceledException) { }
                finally
                {
                    pending.TryRemove(new KeyValuePair<string, DebounceToken>("RapidFile.cs", next));
                    next.Dispose();
                }
            }));
        }

        await Task.WhenAll(tasks);
        Assert.True(completedCount >= 1, "At least the final debounced task must complete.");
        Assert.Empty(pending);
    }

    [Fact]
    public void AllSourceFilesRespectAgentsMdLineLimit()
    {
        DirectoryInfo? current = new(AppContext.BaseDirectory);
        while (current is not null && !File.Exists(Path.Combine(current.FullName, "Semantic.sln")))
            current = current.Parent;
        Assert.NotNull(current);

        foreach (string projectDir in new[] { "src/Semantic.Core", "src/Semantic.Daemon" })
        {
            string fullDir = Path.Combine(current!.FullName, projectDir);
            foreach (string csFile in Directory.EnumerateFiles(fullDir, "*.cs", SearchOption.AllDirectories))
            {
                if (csFile.Contains(@"\obj\", StringComparison.OrdinalIgnoreCase) ||
                    csFile.Contains(@"\bin\", StringComparison.OrdinalIgnoreCase)) continue;
                int lines = File.ReadAllLines(csFile).Length;
                Assert.True(lines <= 800, $"{Path.GetFileName(csFile)} has {lines} lines (limit is 800).");
            }
        }
    }

    public void Dispose() => TestSolutionHelpers.TryDeleteDirectory(_root);
}

public sealed class V2IncrementalReindexTests : IDisposable
{
    private readonly V2PerfSolutionContext _ctx = new();

    [Fact]
    public async Task IncrementalReindexUpdatesSingleDocumentAndPropagatesOnlyOnSignatureChange()
    {
        using WorkspaceHost host = await WorkspaceHost.LoadAsync(_ctx.SlnPath, "Debug");
        Assert.False(host.Degraded, string.Join(" | ", host.LoadWarnings));
        await host.WarmIndexesAsync();

        // Verify O(1) DocId -> (ProjectId, DocumentId) index map is populated.
        Assert.True(host.IndexStore.TryGetLocation("M:Lib.Greeter.Format(System.String)", out ProjectId libProjId, out DocumentId libDocId));
        Assert.NotNull(libProjId);
        Assert.NotNull(libDocId);

        int incBefore = host.IndexStore.IncrementalReindexCount;
        int depBefore = host.IndexStore.DependentProjectReindexCount;

        // 1. Body-only edit in Helper.cs (private/body change, public signature unchanged) -> NO dependent project reindex!
        await File.WriteAllTextAsync(_ctx.HelperFile, """
            namespace App;
            public static class Helper
            {
                public static int Double(int x) => x + x;
                private static int PrivateScratch() => 99;
            }
            """);
        var sw = Stopwatch.StartNew();
        host.ReloadFromDisk(_ctx.HelperFile);

        AgentResult searchPrivate = await host.SearchAsync(new AgentRequest(Query: "PrivateScratch", Kind: "symbol"));
        sw.Stop();
        ResultPage<SymbolHit> privatePage = Assert.IsType<ResultPage<SymbolHit>>(searchPrivate.Data);
        Assert.Single(privatePage.Items);
        Assert.Equal("App.Helper.PrivateScratch()", privatePage.Items[0].Name);
        Assert.Equal(incBefore + 1, host.IndexStore.IncrementalReindexCount);
        Assert.Equal(depBefore, host.IndexStore.DependentProjectReindexCount);

        // 2. Add a new caller in Runner.cs and verify read(callers) reflects it immediately after single-file edit!
        await File.WriteAllTextAsync(_ctx.AppFile, """
            using Lib;
            namespace App;
            public class Runner
            {
                private readonly Greeter _greeter = new Greeter();
                public string Run(string name) => _greeter.Format(name);
                public string FreshCaller(string name) => _greeter.Format(name);
                public System.Collections.Generic.List<string> GenericList() => new System.Collections.Generic.List<string>();
            }
            """);
        host.ReloadFromDisk(_ctx.AppFile);
        AgentResult callers = await host.ReadAsync(new AgentRequest(Target: "M:Lib.Greeter.Format(System.String)", View: "callers"));
        string callersJson = JsonSerializer.Serialize(callers.Data);
        Assert.Contains("FreshCaller", callersJson, StringComparison.Ordinal);

        // 3. Public signature change in Lib/Greeter.cs MUST schedule dependent project (App) re-index!
        await File.WriteAllTextAsync(_ctx.LibFile, """
            namespace Lib;
            public class Greeter
            {
                public string Format(string name, string prefix = "Hi") => prefix + " " + name;
                public int UnusedHelper() => 42;
            }
            """);
        host.ReloadFromDisk(_ctx.LibFile);

        // Wait briefly for the async dependent project reindex triggered by PublicSignatureHash change.
        var deadline = Stopwatch.StartNew();
        while (host.IndexStore.DependentProjectReindexCount <= depBefore && deadline.Elapsed < TimeSpan.FromSeconds(5))
            await Task.Delay(25);
        Assert.True(host.IndexStore.DependentProjectReindexCount > depBefore,
            "Public signature change in Lib should asynchronously re-index dependent project App.");
    }

    public void Dispose() => _ctx.Dispose();
}

#pragma warning restore CS1591
