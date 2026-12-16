#pragma warning disable CS1591 // Test fixtures are executable contracts, not public library API.
using System.Collections.Concurrent;
using System.Diagnostics;
using System.IO.Pipes;
using System.Text;
using System.Text.Json;
using Semantic.Core.Indexing;
using Semantic.Daemon;
using Xunit;

namespace Semantic.Core.Tests;

public sealed class V2DiskIndexCacheTests : IDisposable
{
    private readonly V2PerfSolutionContext _ctx = new();

    [Fact]
    public async Task DiskIndexCacheHitsOnRestartAndReindexesOnlyModifiedDocument()
    {
        string cachePath = DocumentIndexCache.CachePath(_ctx.SlnPath);
        if (File.Exists(cachePath)) File.Delete(cachePath);

        int totalDocs;
        using (WorkspaceHost first = await WorkspaceHost.LoadAsync(_ctx.SlnPath, "Debug"))
        {
            await first.WarmIndexesAsync();
            Assert.Equal(0, first.IndexStore.CacheHits);
            Assert.True(first.IndexStore.CacheMisses >= 3);
            totalDocs = first.IndexStore.CacheMisses;
            Assert.True(File.Exists(cachePath), $"Expected disk cache at '{cachePath}'.");
        }

        // Second host: identical files -> 100% cache hit, 0 semantic misses!
        using (WorkspaceHost second = await WorkspaceHost.LoadAsync(_ctx.SlnPath, "Debug"))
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
        await File.WriteAllTextAsync(_ctx.HelperFile, """
            namespace App;
            public static class Helper
            {
                public static int Double(int x) => x * 2;
                public static int Triple(int x) => x * 3;
            }
            """);

        using (WorkspaceHost third = await WorkspaceHost.LoadAsync(_ctx.SlnPath, "Debug"))
        {
            await third.WarmIndexesAsync();
            Assert.Equal(totalDocs - 1, third.IndexStore.CacheHits);
            Assert.Equal(1, third.IndexStore.CacheMisses);

            AgentResult search = await third.SearchAsync(new AgentRequest(Query: "Triple", Kind: "symbol"));
            Assert.Contains("Helper.Triple", JsonSerializer.Serialize(search.Data), StringComparison.Ordinal);
        }
    }

    public void Dispose() => _ctx.Dispose();
}

public sealed class V2LockFreePublishTests : IDisposable
{
    private readonly V2PerfSolutionContext _ctx = new();

    [Fact]
    public async Task LockFreePublishDocumentDoesNotBlockConcurrentReaders()
    {
        using WorkspaceHost host = await WorkspaceHost.LoadAsync(_ctx.SlnPath, "Debug");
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
            await File.WriteAllTextAsync(_ctx.HelperFile, $$"""
                namespace App;
                public static class Helper
                {
                    public static int Double(int x) => x * {{i + 2}};
                }
                """);
            host.ReloadFromDisk(_ctx.HelperFile);
        }
        sw.Stop();
        await cts.CancelAsync();
        await readerTask;

        Assert.Equal(startEpoch + 10, host.SolutionEpoch);
        Assert.True(readCount > 0, "Concurrent readers should execute freely during PublishDocument.");
        Assert.True(sw.Elapsed < TimeSpan.FromSeconds(5), $"10 lock-free publishes took {sw.Elapsed.TotalMilliseconds:F0}ms.");
    }

    public void Dispose() => _ctx.Dispose();
}

public sealed class V2FastPerFileVerifyTests : IDisposable
{
    private readonly V2PerfSolutionContext _ctx = new();

    [Fact]
    public async Task FastPerFileVerifyCatchesRealCompileErrorAndIsolatesOtherBrokenFiles()
    {
        using WorkspaceHost host = await WorkspaceHost.LoadAsync(_ctx.SlnPath, "Debug");
        await host.WarmIndexesAsync();

        // Inject real compile errors in TWO separate files WITHOUT calling ReloadFromDisk first (tests mtime auto-sync too!).
        await File.WriteAllTextAsync(_ctx.HelperFile, """
            namespace App;
            public static class Helper
            {
                public static int Double(int x) => UnknownVariableName + x;
            }
            """);
        await File.WriteAllTextAsync(_ctx.AppFile, """
            using Lib;
            namespace App;
            public class Runner
            {
                public int BrokenTypeMismatch() => "not-an-int";
            }
            """);

        // File-scoped verify on Helper.cs catches CS0103 and does NOT report Runner.cs's CS0029!
        AgentResult fileVerify = await host.VerifyAsync(new AgentRequest(Target: _ctx.HelperFile, Scope: "file", View: "semantic"));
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

    public void Dispose() => _ctx.Dispose();
}

public sealed class V2NamedPipeRpcServerTests : IDisposable
{
    private readonly V2PerfSolutionContext _ctx = new();

    [Fact]
    public async Task NamedPipeRpcServerRoundtripsPersistentOneShotConcurrentAndShutdown()
    {
        using WorkspaceHost host = await WorkspaceHost.LoadAsync(_ctx.SlnPath, "Debug");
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
            Assert.Contains("DoubleVal", await File.ReadAllTextAsync(_ctx.HelperFile), StringComparison.Ordinal);

            await writer.WriteLineAsync($$$"""{"id":"rf3","method":"refactor","params":{"operation":"undo","target":"{{{tx}}}"}}""");
            string? undoLine = await reader.ReadLineAsync();
            Assert.Contains("undone", undoLine!, StringComparison.Ordinal);
            Assert.Contains("Double(int x)", await File.ReadAllTextAsync(_ctx.HelperFile), StringComparison.Ordinal);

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

    public void Dispose() => _ctx.Dispose();
}

public sealed class V2LeanSemanticMutationsTests : IDisposable
{
    private readonly V2PerfSolutionContext _ctx = new();

    [Fact]
    public async Task LeanSemanticMutationsChangeSignatureSafeDeleteAndAutoImportWork()
    {
        using WorkspaceHost host = await WorkspaceHost.LoadAsync(_ctx.SlnPath, "Debug");
        await host.WarmIndexesAsync();

        // 1. safe_delete refuses a live-referenced method (Format) and deletes an unused method (UnusedHelper).
        AgentResult refused = await host.RefactorAsync(new AgentRequest(
            Operation: "safe_delete", Target: "M:Lib.Greeter.Format(System.String)"));
        Assert.Equal("error", refused.Status);
        Assert.Contains("reference", refused.Summary, StringComparison.OrdinalIgnoreCase);

        AgentResult deleteUnused = await host.RefactorAsync(new AgentRequest(
            Operation: "safe_delete", Target: "M:Lib.Greeter.UnusedHelper", Mode: "apply"));
        Assert.Equal("applied", deleteUnused.Status);
        Assert.DoesNotContain("UnusedHelper", await File.ReadAllTextAsync(_ctx.LibFile), StringComparison.Ordinal);

        // 2. change_signature adds a parameter and rewrites call sites across projects.
        using JsonDocument sigArgs = JsonDocument.Parse(
            """{"declaration":"public string Format(string name, int count)","argumentDefaults":{"count":"1"}}""");
        AgentResult changed = await host.RefactorAsync(new AgentRequest(
            Operation: "change_signature",
            Target: "M:Lib.Greeter.Format(System.String)",
            Mode: "apply",
            Arguments: sigArgs.RootElement.Clone()));
        Assert.Equal("applied", changed.Status);
        Assert.Contains("_greeter.Format(name, 1)", await File.ReadAllTextAsync(_ctx.AppFile), StringComparison.Ordinal);

        // 3. auto_import adds unambiguous missing using (System.Text for StringBuilder).
        await File.WriteAllTextAsync(_ctx.HelperFile, """
            namespace App;
            public static class Helper
            {
                public static StringBuilder Make() => new StringBuilder();
            }
            """);
        host.ReloadFromDisk(_ctx.HelperFile);
        AgentResult imported = await host.RefactorAsync(new AgentRequest(
            Operation: "auto_import", Target: _ctx.HelperFile, Mode: "apply"));
        Assert.Equal("applied", imported.Status);
        Assert.Contains("using System.Text;", await File.ReadAllTextAsync(_ctx.HelperFile), StringComparison.Ordinal);
    }

    public void Dispose() => _ctx.Dispose();
}

public sealed class V2FileWatcherBurstTests : IDisposable
{
    private readonly V2PerfSolutionContext _ctx = new();

    [Fact]
    public async Task WorkspaceFileWatcherHandlesRapidDiskWritesWithoutErrorsAndReflectsFinalEdit()
    {
        using WorkspaceHost host = await WorkspaceHost.LoadAsync(_ctx.SlnPath, "Debug");
        await host.WarmIndexesAsync();

        var logs = new ConcurrentBag<string>();
        using var watcher = new WorkspaceFileWatcher(_ctx.Root, host, static () => { }, logs.Add, debounceMs: 50);

        for (int i = 0; i < 12; i++)
        {
            await File.WriteAllTextAsync(_ctx.HelperFile, $$"""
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

    public void Dispose() => _ctx.Dispose();
}

#pragma warning restore CS1591
