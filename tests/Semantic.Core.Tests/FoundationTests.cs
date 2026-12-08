#pragma warning disable CS1591 // Test fixtures are executable contracts, not public library API.
using Xunit;

namespace Semantic.Core.Tests;

public sealed class FoundationTests
{
    private static readonly string[] _expectedConfigurations = ["Debug", "Debug.R25", "Debug.R26", "Release.R26"];

    [Fact]
    public void StaleEpochCacheEntriesAreDroppedAndCurrentOnesSurvive()
    {
        var prune = typeof(WorkspaceHost).GetMethod("PruneStale",
            System.Reflection.BindingFlags.NonPublic | System.Reflection.BindingFlags.Static);
        Assert.NotNull(prune);

        var cache = new System.Collections.Concurrent.ConcurrentDictionary<string, (long Epoch, string Payload)>();
        cache["stale-1"] = (4L, "old");
        cache["stale-2"] = (6L, "older-still");
        cache["current"] = (7L, "live");

        Func<(long Epoch, string Payload), long> epochOf = entry => entry.Epoch;
        prune!.MakeGenericMethod(typeof((long, string))).Invoke(null, [cache, epochOf, 7L]);

        Assert.Equal(["current"], cache.Keys.OrderBy(key => key, StringComparer.Ordinal));
        Assert.Equal("live", cache["current"].Payload);
    }

    [Fact]
    public void PruningNeverDiscardsAnEntryRewrittenAtTheCurrentEpoch()
    {
        var prune = typeof(WorkspaceHost).GetMethod("PruneStale",
            System.Reflection.BindingFlags.NonPublic | System.Reflection.BindingFlags.Static)!;
        var cache = new System.Collections.Concurrent.ConcurrentDictionary<string, (long Epoch, string Payload)>();
        cache["contested"] = (1L, "stale");

        Func<(long Epoch, string Payload), long> epochOf = entry =>
        {
            cache["contested"] = (2L, "rewritten");
            return entry.Epoch;
        };
        prune.MakeGenericMethod(typeof((long, string))).Invoke(null, [cache, epochOf, 2L]);

        Assert.True(cache.ContainsKey("contested"));
        Assert.Equal("rewritten", cache["contested"].Payload);
    }

    [Fact]
    public void OnlyOneSupersededWorkspaceIsKeptResident()
    {
        var field = typeof(WorkspaceHost).GetField("RetainedWorkspaceCount",
            System.Reflection.BindingFlags.NonPublic | System.Reflection.BindingFlags.Static);
        Assert.NotNull(field);
        Assert.Equal(1, Assert.IsType<int>(field!.GetRawConstantValue()));
    }

    [Fact]
    public void ClipUsesUnicodeEllipsisWithoutMojibake()
    {
        var method = typeof(WorkspaceHost).GetMethod("Clip",
            System.Reflection.BindingFlags.NonPublic | System.Reflection.BindingFlags.Static);
        Assert.NotNull(method);
        string clipped = Assert.IsType<string>(method!.Invoke(null, ["abcdef", 3]));
        Assert.Equal("abc…", clipped);
    }

    [Fact]
    public void WorkspaceHostUsesUtf8WithoutBomForGeneratedSources()
    {
        var field = typeof(WorkspaceHost).GetField("_utf8NoBom",
            System.Reflection.BindingFlags.NonPublic | System.Reflection.BindingFlags.Static);
        Assert.NotNull(field);
        var encoding = Assert.IsAssignableFrom<System.Text.Encoding>(field!.GetValue(null));
        Assert.Empty(encoding.GetPreamble());
    }

    [Fact]
    public void SolutionConfigurationsSupportDottedVersionNamesAndPlatforms()
    {
        string solution = """
            GlobalSection(SolutionConfigurationPlatforms) = preSolution
                Debug.R25|Any CPU = Debug.R25|Any CPU
                Debug.R26|x64 = Debug.R26|x64
                Debug.R26|Any CPU = Debug.R26|Any CPU
                Release.R26|Any CPU = Release.R26|Any CPU
                Debug|Any CPU = Debug|Any CPU
            EndGlobalSection
            """;

        IReadOnlyList<string> configurations = SolutionConfigurationDiscovery.Parse(solution);

        Assert.Equal(_expectedConfigurations, configurations);
        Assert.Equal("Debug.R26", SolutionConfigurationDiscovery.SelectDefault(configurations));
    }

    [Fact]
    public void RecentGenericDebugDoesNotOverrideVersionedConfiguration()
    {
        string[] configurations = ["Debug", "Debug.R25", "Debug.R26"];
        var timestamps = new Dictionary<string, DateTime>(StringComparer.OrdinalIgnoreCase)
        {
            ["Debug"] = new DateTime(2026, 8, 11),
            ["Debug.R25"] = new DateTime(2026, 8, 9),
            ["Debug.R26"] = new DateTime(2026, 8, 10),
        };

        Assert.Equal("Debug.R26", SolutionConfigurationDiscovery.SelectDefault(configurations,
            configuration => timestamps[configuration]));
    }

    [Fact]
    public void SolutionConfigurationsSupportSpacedNames()
    {
        IReadOnlyList<string> configurations = ["Release 2026", "Debug 2023", "Debug 2026"];
        Assert.Equal("Debug 2026", SolutionConfigurationDiscovery.SelectDefault(configurations));
    }

    [Theory]
    [InlineData("a\nb\nc", "x\na\nb\nc", 1)]
    [InlineData("a\nb\nc", "a\nx\nb\nc", 1)]
    [InlineData("a\nb\nc", "a\nc", 1)]
    [InlineData("a\nb\nc", "a\nx\nc", 2)]
    public void ChangedLinesUsesRealInsertDeleteDistance(string before, string after, int expected) =>
        Assert.Equal(expected, WorkspaceHost.CountChangedLines(before, after));

    [Theory]
    [InlineData("IDE0005", "trusted", true)]
    [InlineData("CS0618", "review", false)]
    [InlineData("CUSTOM001", "experimental", false)]
    public void CodeActionTrustRequiresExplicitApprovalOutsideWhitelist(string id, string trust, bool autoApply)
    {
        Assert.Equal(trust, CodeActionTrust.Classify(id));
        Assert.Equal(autoApply, CodeActionTrust.CanAutoApply(id));
    }

    [Theory]
    [InlineData(@"C:\repo\src\Command.cs", true)]
    [InlineData(@"C:\repo\obj\Debug\Generated.cs", false)]
    [InlineData(@"C:\repo\bin\Debug\Generated.cs", false)]
    [InlineData(@"C:\repo\.git\hooks\Sample.cs", false)]
    [InlineData(@"C:\repo\src\notes.txt", false)]
    public void WorkspaceFileFilterRejectsGeneratedTrees(string path, bool expected) =>
        Assert.Equal(expected, WorkspaceFileFilter.ShouldObserve(path));

    [Fact]
    public void LeaseManagerSupportsParallelClientsExpiryAndIdleShutdown()
    {
        var time = new ManualTimeProvider(DateTimeOffset.UtcNow);
        var leases = new DaemonLeaseManager(TimeSpan.FromSeconds(10), TimeSpan.FromMinutes(1), time);
        string first = leases.Acquire();
        string second = leases.Acquire();
        Assert.Equal(2, leases.ActiveCount);

        time.Advance(TimeSpan.FromSeconds(8));
        Assert.True(leases.Renew(first));
        leases.Release(second);
        Assert.False(leases.SweepAndShouldStop());

        time.Advance(TimeSpan.FromSeconds(11));
        Assert.False(leases.Renew(first));
        Assert.Equal(0, leases.ActiveCount);
        Assert.False(leases.SweepAndShouldStop());

        time.Advance(TimeSpan.FromMinutes(1));
        Assert.True(leases.SweepAndShouldStop());
    }

    [Fact]
    public void V2RegistryRegistersLooksUpAndUnregistersPerSolutionPipe()
    {
        string root = Path.Combine(Path.GetTempPath(), "semantic-registry-tests", Guid.NewGuid().ToString("N"));
        Directory.CreateDirectory(root);
        string solution = Path.Combine(root, "Fixture.sln");
        File.WriteAllText(solution, "fixture");
        try
        {
            string hash = DaemonRegistry.HashSolution(solution);
            Assert.Equal(16, hash.Length);
            Assert.Equal(hash, DaemonRegistry.HashSolution(solution.Replace('\\', '/').ToUpperInvariant()));
            string pipe = DaemonRegistry.PipeName(solution);
            Assert.Equal($"semantic-v2-{hash}", pipe);

            DaemonRegistry.Register(solution, "Debug", pipe, "build-abc123");
            DaemonRegistry.Entry? entry = DaemonRegistry.Lookup(solution);
            Assert.NotNull(entry);
            Assert.Equal(Environment.ProcessId, entry!.Pid);
            Assert.Equal(pipe, entry.PipeName);
            Assert.Equal("Debug", entry.Configuration);
            Assert.Equal("build-abc123", entry.BuildId);

            DaemonRegistry.Unregister(solution);
            Assert.Null(DaemonRegistry.Lookup(solution));
        }
        finally
        {
            DaemonRegistry.Unregister(solution, onlyIfCurrentProcess: false);
            Directory.Delete(root, true);
        }
    }

    private sealed class ManualTimeProvider(DateTimeOffset current) : TimeProvider
    {
        public override DateTimeOffset GetUtcNow() => current;
        public void Advance(TimeSpan duration) => current += duration;
    }
}

#pragma warning restore CS1591
