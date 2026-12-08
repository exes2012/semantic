#pragma warning disable CS1591 // Test fixtures are executable contracts, not public library API.
using System.Collections.Concurrent;
using System.Diagnostics;
using System.IO.Pipes;
using System.Reflection;
using System.Text;
using System.Text.Json;
using Semantic.Core.Indexing;
using Semantic.Daemon;
using Microsoft.CodeAnalysis;
using Xunit;

namespace Semantic.Core.Tests;

public sealed class V2PerformanceAndPipeRpcTests : IDisposable
{
    private readonly string _root;
    private readonly string _slnPath;
    private readonly string _libFile;
    private readonly string _appFile;
    private readonly string _helperFile;

    public V2PerformanceAndPipeRpcTests()
    {
        _root = Path.Combine(Path.GetTempPath(), "semantic-v2-tests", Guid.NewGuid().ToString("N"));
        Directory.CreateDirectory(Path.Combine(_root, "Lib"));
        Directory.CreateDirectory(Path.Combine(_root, "App"));

        string coreLibPath = typeof(object).Assembly.Location;
        File.WriteAllText(Path.Combine(_root, "Lib", "Lib.csproj"), $"""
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

        File.WriteAllText(Path.Combine(_root, "App", "App.csproj"), $"""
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

        _libFile = Path.Combine(_root, "Lib", "Greeter.cs");
        File.WriteAllText(_libFile, """
            namespace Lib;
            public class Greeter
            {
                public string Format(string name) => "Hello " + name;
                public int UnusedHelper() => 42;
            }
            """);

        _appFile = Path.Combine(_root, "App", "Runner.cs");
        File.WriteAllText(_appFile, """
            using Lib;
            namespace App;
            public class Runner
            {
                private readonly Greeter _greeter = new Greeter();
                public string Run(string name) => _greeter.Format(name);
                public System.Collections.Generic.List<string> GenericList() => new System.Collections.Generic.List<string>();
            }
            """);

        _helperFile = Path.Combine(_root, "App", "Helper.cs");
        File.WriteAllText(_helperFile, """
            namespace App;
            public static class Helper
            {
                public static int Double(int x) => x * 2;
            }
            """);

        _slnPath = Path.Combine(_root, "V2Fixture.sln");
        File.WriteAllText(_slnPath, """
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
    public async Task IncrementalReindexUpdatesSingleDocumentAndPropagatesOnlyOnSignatureChange()
    {
        using WorkspaceHost host = await WorkspaceHost.LoadAsync(_slnPath, "Debug");
        Assert.False(host.Degraded, string.Join(" | ", host.LoadWarnings));
        await host.WarmIndexesAsync();

        // Verify O(1) DocId -> (ProjectId, DocumentId) index map is populated.
        Assert.True(host.IndexStore.TryGetLocation("M:Lib.Greeter.Format(System.String)", out ProjectId libProjId, out DocumentId libDocId));
        Assert.NotNull(libProjId);
        Assert.NotNull(libDocId);

        int incBefore = host.IndexStore.IncrementalReindexCount;
        int depBefore = host.IndexStore.DependentProjectReindexCount;

        // 1. Body-only edit in Helper.cs (private/body change, public signature unchanged) -> NO dependent project reindex!
        await File.WriteAllTextAsync(_helperFile, """
            namespace App;
            public static class Helper
            {
                public static int Double(int x) => x + x;
                private static int PrivateScratch() => 99;
            }
            """);
        var sw = Stopwatch.StartNew();
        host.ReloadFromDisk(_helperFile);

        AgentResult searchPrivate = await host.SearchAsync(new AgentRequest(Query: "PrivateScratch", Kind: "symbol"));
        sw.Stop();
        ResultPage<SymbolHit> privatePage = Assert.IsType<ResultPage<SymbolHit>>(searchPrivate.Data);
        Assert.Single(privatePage.Items);
        Assert.Equal("App.Helper.PrivateScratch()", privatePage.Items[0].Name);
        Assert.Equal(incBefore + 1, host.IndexStore.IncrementalReindexCount);
        Assert.Equal(depBefore, host.IndexStore.DependentProjectReindexCount);

        // 2. Add a new caller in Runner.cs and verify read(callers) reflects it immediately after single-file edit!
        await File.WriteAllTextAsync(_appFile, """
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
        host.ReloadFromDisk(_appFile);
        AgentResult callers = await host.ReadAsync(new AgentRequest(Target: "M:Lib.Greeter.Format(System.String)", View: "callers"));
        string callersJson = JsonSerializer.Serialize(callers.Data);
        Assert.Contains("FreshCaller", callersJson, StringComparison.Ordinal);

        // 3. Public signature change in Lib/Greeter.cs MUST schedule dependent project (App) re-index!
        await File.WriteAllTextAsync(_libFile, """
            namespace Lib;
            public class Greeter
            {
                public string Format(string name, string prefix = "Hi") => prefix + " " + name;
                public int UnusedHelper() => 42;
            }
            """);
        host.ReloadFromDisk(_libFile);

        // Wait briefly for the async dependent project reindex triggered by PublicSignatureHash change.
        var deadline = Stopwatch.StartNew();
        while (host.IndexStore.DependentProjectReindexCount <= depBefore && deadline.Elapsed < TimeSpan.FromSeconds(5))
            await Task.Delay(25);
        Assert.True(host.IndexStore.DependentProjectReindexCount > depBefore,
            "Public signature change in Lib should asynchronously re-index dependent project App.");
    }

    [Fact]
    public async Task DiskIndexCacheHitsOnRestartAndReindexesOnlyModifiedDocument()
    {
        string cachePath = DocumentIndexCache.CachePath(_slnPath);
        if (File.Exists(cachePath)) File.Delete(cachePath);

        int totalDocs;
        using (WorkspaceHost first = await WorkspaceHost.LoadAsync(_slnPath, "Debug"))
        {
            await first.WarmIndexesAsync();
            Assert.Equal(0, first.IndexStore.CacheHits);
            Assert.True(first.IndexStore.CacheMisses >= 3);
            totalDocs = first.IndexStore.CacheMisses;
            Assert.True(File.Exists(cachePath), $"Expected disk cache at '{cachePath}'.");
        }

        // Second host: identical files -> 100% cache hit, 0 semantic misses!
        using (WorkspaceHost second = await WorkspaceHost.LoadAsync(_slnPath, "Debug"))
        {
            await second.WarmIndexesAsync();
            Assert.Equal(totalDocs, second.IndexStore.CacheHits);
            Assert.Equal(0, second.IndexStore.CacheMisses);

            AgentResult search = await second.SearchAsync(new AgentRequest(Query: "Greeter", Kind: "symbol"));
            ResultPage<SymbolHit> page = Assert.IsType<ResultPage<SymbolHit>>(search.Data);
            Assert.Contains(page.Items, h => h.Name == "Lib.Greeter");

            AgentResult callers = await second.ReadAsync(new AgentRequest(Target: "M:Lib.Greeter.Format(System.String)", View: "callers"));
            Assert.Contains("Runner.Run", JsonSerializer.Serialize(callers.Data), StringComparison.Ordinal);
        }

        // Edit ONE file on disk while daemon is stopped -> third host hits cache for (N-1) docs, misses ONLY 1!
        await File.WriteAllTextAsync(_helperFile, """
            namespace App;
            public static class Helper
            {
                public static int Double(int x) => x * 2;
                public static int Triple(int x) => x * 3;
            }
            """);

        using (WorkspaceHost third = await WorkspaceHost.LoadAsync(_slnPath, "Debug"))
        {
            await third.WarmIndexesAsync();
            Assert.Equal(totalDocs - 1, third.IndexStore.CacheHits);
            Assert.Equal(1, third.IndexStore.CacheMisses);

            AgentResult search = await third.SearchAsync(new AgentRequest(Query: "Triple", Kind: "symbol"));
            Assert.Contains("Helper.Triple", JsonSerializer.Serialize(search.Data), StringComparison.Ordinal);
        }
    }

    [Fact]
    public void MetadataReferencePoolSharesInstancesAndInvalidatesOnTimestampChange()
    {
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
    public async Task LockFreePublishDocumentDoesNotBlockConcurrentReaders()
    {
        using WorkspaceHost host = await WorkspaceHost.LoadAsync(_slnPath, "Debug");
        await host.WarmIndexesAsync();

        using var cts = new CancellationTokenSource();
        int readCount = 0;
        Task readerTask = Task.Run(async () =>
        {
            while (!cts.IsCancellationRequested)
            {
                AgentResult status = await host.WorkspaceAsync(new AgentRequest(Action: "status"));
                Assert.Equal("ok", status.Status);
                Interlocked.Increment(ref readCount);
            }
        });

        long startEpoch = host.SolutionEpoch;
        var sw = Stopwatch.StartNew();
        for (int i = 0; i < 10; i++)
        {
            await File.WriteAllTextAsync(_helperFile, $$"""
                namespace App;
                public static class Helper
                {
                    public static int Double(int x) => x * {{i + 2}};
                }
                """);
            host.ReloadFromDisk(_helperFile);
        }
        sw.Stop();
        await cts.CancelAsync();
        await readerTask;

        Assert.Equal(startEpoch + 10, host.SolutionEpoch);
        Assert.True(readCount > 0, "Concurrent readers should execute freely during PublishDocument.");
        Assert.True(sw.Elapsed < TimeSpan.FromSeconds(5), $"10 lock-free publishes took {sw.Elapsed.TotalMilliseconds:F0}ms.");
    }

    [Fact]
    public async Task FastPerFileVerifyCatchesRealCompileErrorAndIsolatesOtherBrokenFiles()
    {
        using WorkspaceHost host = await WorkspaceHost.LoadAsync(_slnPath, "Debug");
        await host.WarmIndexesAsync();

        // Inject real compile errors in TWO separate files WITHOUT calling ReloadFromDisk first (tests mtime auto-sync too!).
        await File.WriteAllTextAsync(_helperFile, """
            namespace App;
            public static class Helper
            {
                public static int Double(int x) => UnknownVariableName + x;
            }
            """);
        await File.WriteAllTextAsync(_appFile, """
            using Lib;
            namespace App;
            public class Runner
            {
                public int BrokenTypeMismatch() => "not-an-int";
            }
            """);

        // File-scoped verify on Helper.cs catches CS0103 and does NOT report Runner.cs's CS0029!
        AgentResult fileVerify = await host.VerifyAsync(new AgentRequest(Target: _helperFile, Scope: "file", View: "semantic"));
        Assert.Equal("ok", fileVerify.Status);
        string fileJson = JsonSerializer.Serialize(fileVerify.Data);
        Assert.Contains("CS0103", fileJson, StringComparison.Ordinal);
        Assert.DoesNotContain("CS0029", fileJson, StringComparison.Ordinal);

        // Solution-scoped parallel verify catches BOTH CS0103 and CS0029!
        AgentResult slnVerify = await host.VerifyAsync(new AgentRequest(Scope: "solution", View: "semantic"));
        string slnJson = JsonSerializer.Serialize(slnVerify.Data);
        Assert.Contains("CS0103", slnJson, StringComparison.Ordinal);
        Assert.Contains("CS0029", slnJson, StringComparison.Ordinal);
    }

    [Fact]
    public async Task NamedPipeRpcServerRoundtripsPersistentOneShotConcurrentAndShutdown()
    {
        using WorkspaceHost host = await WorkspaceHost.LoadAsync(_slnPath, "Debug");
        await host.WarmIndexesAsync();

        string pipeName = "semantic-v2-test-" + Guid.NewGuid().ToString("N")[..16];
        using var serverCts = new CancellationTokenSource();
        int activityCount = 0;
        var shutdownSignal = new TaskCompletionSource(TaskCreationOptions.RunContinuationsAsynchronously);

        var dispatcher = new RpcDispatcher(host, () => Interlocked.Increment(ref activityCount));
        await using var server = new NamedPipeRpcServer(pipeName, dispatcher, () =>
        {
            shutdownSignal.TrySetResult();
            serverCts.Cancel();
        });
        server.Start(serverCts.Token);

        var utf8NoBom = new UTF8Encoding(false);

        // 1. Persistent multi-request connection.
        await using (var client = new NamedPipeClientStream(".", pipeName, PipeDirection.InOut, PipeOptions.Asynchronous))
        {
            await client.ConnectAsync(5000);
            using var reader = new StreamReader(client, utf8NoBom, leaveOpen: true);
            await using var writer = new StreamWriter(client, utf8NoBom, leaveOpen: true) { NewLine = "\n", AutoFlush = true };

            // health
            await writer.WriteLineAsync("""{"id":"h1","method":"health","params":{}}""");
            string? healthLine = await reader.ReadLineAsync();
            Assert.NotNull(healthLine);
            using (JsonDocument doc = JsonDocument.Parse(healthLine!))
            {
                Assert.Equal("h1", doc.RootElement.GetProperty("id").GetString());
                JsonElement result = doc.RootElement.GetProperty("result");
                Assert.Equal("ok", result.GetProperty("status").GetString());
                Assert.True(result.GetProperty("data").GetProperty("isWarm").GetBoolean());
                Assert.False(result.GetProperty("degraded").GetBoolean());
                Assert.False(result.TryGetProperty("artifact", out _), "Null properties must be omitted.");
            }

            // search(symbol) with relaxed JSON escaping check (List<string> must not become \u003Cstring\u003E)
            await writer.WriteLineAsync("""{"id":"s1","method":"search","params":{"query":"GenericList","kind":"symbol"}}""");
            string? searchLine = await reader.ReadLineAsync();
            Assert.NotNull(searchLine);
            Assert.Contains("GenericList", searchLine!, StringComparison.Ordinal);
            Assert.DoesNotContain("\\u003C", searchLine!, StringComparison.Ordinal);

            // read(outline)
            await writer.WriteLineAsync("""{"id":"r1","method":"read","params":{"target":"App/Runner.cs","view":"outline"}}""");
            string? outlineLine = await reader.ReadLineAsync();
            Assert.NotNull(outlineLine);
            Assert.Contains("List<string>", outlineLine!, StringComparison.Ordinal);

            // refactor(rename preview with flat top-level newName) + commit + undo
            await writer.WriteLineAsync("""{"id":"rf1","method":"refactor","params":{"operation":"rename","target":"M:App.Helper.Double(System.Int32)","newName":"DoubleVal"}}""");
            string? previewLine = await reader.ReadLineAsync();
            Assert.NotNull(previewLine);
            string tx;
            using (JsonDocument doc = JsonDocument.Parse(previewLine!))
            {
                tx = doc.RootElement.GetProperty("result").GetProperty("data").GetProperty("transaction").GetString()!;
            }
            Assert.StartsWith("tx:", tx, StringComparison.Ordinal);

            await writer.WriteLineAsync($$$"""{"id":"rf2","method":"refactor","params":{"operation":"commit","target":"{{{tx}}}"}}""");
            string? commitLine = await reader.ReadLineAsync();
            Assert.Contains("applied", commitLine!, StringComparison.Ordinal);
            Assert.Contains("DoubleVal", await File.ReadAllTextAsync(_helperFile), StringComparison.Ordinal);

            await writer.WriteLineAsync($$$"""{"id":"rf3","method":"refactor","params":{"operation":"undo","target":"{{{tx}}}"}}""");
            string? undoLine = await reader.ReadLineAsync();
            Assert.Contains("undone", undoLine!, StringComparison.Ordinal);
            Assert.Contains("Double(int x)", await File.ReadAllTextAsync(_helperFile), StringComparison.Ordinal);

            // malformed JSON -> -32700, unknown method -> -32601
            await writer.WriteLineAsync("{not valid json");
            string? badJsonLine = await reader.ReadLineAsync();
            Assert.Contains("-32700", badJsonLine!, StringComparison.Ordinal);

            await writer.WriteLineAsync("""{"id":"u1","method":"nonexistent_method","params":{}}""");
            string? unknownLine = await reader.ReadLineAsync();
            Assert.Contains("-32601", unknownLine!, StringComparison.Ordinal);

            // 2. Concurrent one-shot client while persistent client is still connected!
            await using var oneShot = new NamedPipeClientStream(".", pipeName, PipeDirection.InOut, PipeOptions.Asynchronous);
            await oneShot.ConnectAsync(5000);
            using var oneReader = new StreamReader(oneShot, utf8NoBom, leaveOpen: true);
            await using var oneWriter = new StreamWriter(oneShot, utf8NoBom, leaveOpen: true) { NewLine = "\n", AutoFlush = true };
            await oneWriter.WriteLineAsync("""{"id":99,"method":"workspace","params":{"action":"projects"}}""");
            string? projLine = await oneReader.ReadLineAsync();
            Assert.Contains("\"id\":99", projLine!, StringComparison.Ordinal);
            Assert.Contains("Lib", projLine!, StringComparison.Ordinal);

            // 3. Shutdown returns clean ack and fires callback.
            await writer.WriteLineAsync("""{"id":"bye","method":"shutdown","params":{}}""");
            string? byeLine = await reader.ReadLineAsync();
            Assert.Contains("shutting down", byeLine!, StringComparison.OrdinalIgnoreCase);
        }

        await shutdownSignal.Task.WaitAsync(TimeSpan.FromSeconds(5));
        Assert.True(activityCount >= 8);
    }

    [Fact]
    public async Task LeanSemanticMutationsChangeSignatureSafeDeleteAndAutoImportWork()
    {
        using WorkspaceHost host = await WorkspaceHost.LoadAsync(_slnPath, "Debug");
        await host.WarmIndexesAsync();

        // 1. safe_delete refuses a live-referenced method (Format) and deletes an unused method (UnusedHelper).
        AgentResult refused = await host.RefactorAsync(new AgentRequest(
            Operation: "safe_delete", Target: "M:Lib.Greeter.Format(System.String)"));
        Assert.Equal("error", refused.Status);
        Assert.Contains("reference", refused.Summary, StringComparison.OrdinalIgnoreCase);

        AgentResult deleteUnused = await host.RefactorAsync(new AgentRequest(
            Operation: "safe_delete", Target: "M:Lib.Greeter.UnusedHelper", Mode: "apply"));
        Assert.Equal("applied", deleteUnused.Status);
        Assert.DoesNotContain("UnusedHelper", await File.ReadAllTextAsync(_libFile), StringComparison.Ordinal);

        // 2. change_signature adds a parameter and rewrites call sites across projects.
        using JsonDocument sigArgs = JsonDocument.Parse(
            """{"declaration":"public string Format(string name, int count)","argumentDefaults":{"count":"1"}}""");
        AgentResult changed = await host.RefactorAsync(new AgentRequest(
            Operation: "change_signature",
            Target: "M:Lib.Greeter.Format(System.String)",
            Mode: "apply",
            Arguments: sigArgs.RootElement.Clone()));
        Assert.Equal("applied", changed.Status);
        Assert.Contains("_greeter.Format(name, 1)", await File.ReadAllTextAsync(_appFile), StringComparison.Ordinal);

        // 3. auto_import adds unambiguous missing using (System.Text for StringBuilder).
        await File.WriteAllTextAsync(_helperFile, """
            namespace App;
            public static class Helper
            {
                public static StringBuilder Make() => new StringBuilder();
            }
            """);
        host.ReloadFromDisk(_helperFile);
        AgentResult imported = await host.RefactorAsync(new AgentRequest(
            Operation: "auto_import", Target: _helperFile, Mode: "apply"));
        Assert.Equal("applied", imported.Status);
        Assert.Contains("using System.Text;", await File.ReadAllTextAsync(_helperFile), StringComparison.Ordinal);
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
    public async Task WorkspaceFileWatcherHandlesRapidDiskWritesWithoutErrorsAndReflectsFinalEdit()
    {
        using WorkspaceHost host = await WorkspaceHost.LoadAsync(_slnPath, "Debug");
        await host.WarmIndexesAsync();

        var logs = new ConcurrentBag<string>();
        using var watcher = new WorkspaceFileWatcher(_root, host, static () => { }, logs.Add, debounceMs: 50);

        for (int i = 0; i < 12; i++)
        {
            await File.WriteAllTextAsync(_helperFile, $$"""
                namespace App;
                public static class Helper
                {
                    public static int Double(int x) => x * 2;
                    public static int BurstProbe{{i}}() => {{i}};
                }
                """);
            await Task.Delay(5);
        }

        // Wait for debounced watcher reload + incremental reindex to pick up BurstProbe11.
        var deadline = Stopwatch.StartNew();
        bool foundFinal = false;
        while (deadline.Elapsed < TimeSpan.FromSeconds(5))
        {
            AgentResult search = await host.SearchAsync(new AgentRequest(Query: "BurstProbe11", Kind: "symbol"));
            if (search.Data is ResultPage<SymbolHit> page && page.Items.Count > 0)
            {
                foundFinal = true;
                break;
            }
            await Task.Delay(50);
        }

        Assert.True(foundFinal, "Watcher should observe final rapid disk edit.");
        Assert.DoesNotContain(logs, line => line.Contains("watcher reload failed", StringComparison.OrdinalIgnoreCase));
        Assert.DoesNotContain(logs, line => line.Contains("disposed", StringComparison.OrdinalIgnoreCase));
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

    public void Dispose()
    {
        string cachePath = DocumentIndexCache.CachePath(_slnPath);
        try { if (File.Exists(cachePath)) File.Delete(cachePath); }
        catch (IOException) { }
        catch (UnauthorizedAccessException) { }

        try { if (Directory.Exists(_root)) Directory.Delete(_root, recursive: true); }
        catch (IOException) { }
        catch (UnauthorizedAccessException) { }
    }
}
