#pragma warning disable CA1502, CA1506 // Verification and build adapters compose diagnostics, baselines, affected test selection, and dotnet execution.
namespace Semantic.Core;

public sealed partial class WorkspaceHost
{
    private readonly ConcurrentDictionary<string, HashSet<string>> _diagnosticBaselines = new(StringComparer.OrdinalIgnoreCase);
    private readonly ConcurrentDictionary<string, DiagnosticDeltaSnapshot> _diagnosticDeltaSnapshots = new(StringComparer.OrdinalIgnoreCase);
    private readonly ConcurrentDictionary<string, (System.Diagnostics.Process Process, string LogPath, DateTimeOffset Started)> _builds = new();
    private readonly Semantic.Core.Process.BackgroundBuildTracker _bgBuilds = new();
    private readonly object _diagnosticDeltaGate = new();

    /// <summary>Gets the number of soft-timeout background builds currently still executing.</summary>
    public int ActiveBackgroundBuildCount => _bgBuilds.InFlightCount;

    internal bool HasActiveBuilds
    {
        get
        {
            if (_bgBuilds.InFlightCount > 0) return true;
            foreach (var tracked in _builds.Values)
            {
                try
                {
                    if (!tracked.Process.HasExited) return true;
                }
                catch (Exception ex) when (ex is InvalidOperationException or System.ComponentModel.Win32Exception or ObjectDisposedException)
                {
                    Console.Error.WriteLine($"[build] build liveness check skipped: {ex.Message}");
                }
            }
            return false;
        }
    }

    private void StopAndDisposeBuilds()
    {
        _bgBuilds.Dispose();
        foreach (string handle in _builds.Keys.ToArray())
        {
            if (!_builds.TryRemove(handle, out var tracked))
                continue;
            Semantic.Core.Process.BoundedProcessRunner.TryKillProcessTree(tracked.Process);
            try
            {
                if (!tracked.Process.HasExited)
                    tracked.Process.WaitForExit(500);
            }
            catch (Exception ex) when (ex is InvalidOperationException or System.ComponentModel.Win32Exception or ObjectDisposedException)
            {
                Console.Error.WriteLine($"[dispose] build process wait skipped for '{handle}': {ex.Message}");
            }
            try
            {
                tracked.Process.Dispose();
            }
            catch (Exception ex) when (ex is InvalidOperationException or ObjectDisposedException)
            {
                Console.Error.WriteLine($"[dispose] build process dispose skipped for '{handle}': {ex.Message}");
            }
        }
    }

    /// <summary>Drains one-shot completion reports of background builds that surpassed the soft timeout.</summary>
    public IReadOnlyList<Semantic.Core.Process.BackgroundBuildReport> DrainCompletedBackgroundBuilds() =>
        _bgBuilds.DrainCompleted();

    internal Task<bool> WaitBackgroundBuildsAsync(TimeSpan timeout, CancellationToken ct = default) =>
        _bgBuilds.WaitAllAsync(timeout, ct);

    private sealed record DiagnosticDeltaSnapshot(long Epoch, IReadOnlyList<string> Added,
        IReadOnlyList<string> Removed, bool BaselineCreated);

    private sealed record VerificationPage(string Collection, int? NextOffset, int Limit, bool Empty);

    private static readonly string[] _verificationCollections =
    [
        "diagnostics", "diagnosticDelta.added", "diagnosticDelta.removed",
    ];
    private static readonly string[] _buildTimeoutReasons = ["dotnet build timed out (process tree terminated)"];
    private static readonly string[] _buildTimeoutSkipped = ["dotnet build", "dotnet test"];
    private static readonly string[] _testTimeoutReasons = ["dotnet test timed out (process tree terminated)"];
    private static readonly string[] _testTimeoutSkipped = ["dotnet test (incomplete)"];

    /// <summary>Runs fast syntax, semantic, analyzer, or affected verification.</summary>
    /// <param name="request">Agent request.</param>
    /// <param name="ct">Cancellation token.</param>
    public async Task<AgentResult> VerifyAsync(AgentRequest request, CancellationToken ct = default)
    {
        FlushPendingDiskChanges();
        string? collection = NormalizeVerificationCollection(request.Collection);
        if (!string.IsNullOrWhiteSpace(request.Collection) && collection is null)
        {
            return AgentResult.Error($"Unknown verification collection '{request.Collection}'. Valid collections: " +
                string.Join(", ", _verificationCollections));
        }

        string level = (request.View ?? request.Action ?? "semantic").ToLowerInvariant();
        if (Degraded && level is "semantic" or "analyzers")
            return DegradedVerificationResult();

        string? expandedTarget = string.IsNullOrWhiteSpace(request.Target) ? null : ExpandHandle(request.Target);
        bool symbolTarget = expandedTarget is not null && IsSymbolDocId(expandedTarget);
        string[]? batchTargets = ResolveBatchVerifyTargets(request);
        string scope = batchTargets is not null
            ? "files"
            : ResolveVerifyScope(request.Scope, request.Target, symbolTarget);
        string? diagnosticTarget = scope is "file" or "project" ? request.Target : null;
        string? severity = Arg(request.Arguments ?? default, "severity");
        string? code = Arg(request.Arguments ?? default, "code");

        string diagLevel = level is "syntax" or "analyzers" ? level : "semantic";
        DiagnosticReport diagnosticReport;
        int? checkedFiles = null;
        if (batchTargets is not null)
        {
            checkedFiles = batchTargets.Length;
            diagnosticReport = await ComputeFilesDiagnosticsReportAsync(
                batchTargets, severity, code, diagLevel, ct).ConfigureAwait(false);
        }
        else if (scope == "changed")
        {
            IReadOnlyList<string> changedFiles = await CollectChangedSourceFilesAsync(ct).ConfigureAwait(false);
            checkedFiles = changedFiles.Count;
            diagnosticReport = await ComputeFilesDiagnosticsReportAsync(
                changedFiles, severity, code, diagLevel, ct).ConfigureAwait(false);
        }
        else
        {
            diagnosticReport = await GetDiagnosticsReportAsync(
                scope, diagnosticTarget, severity, code, diagLevel, ct).ConfigureAwait(false);
        }
        IReadOnlyList<string> raw = diagnosticReport.Items;
        if (raw.Count == 1 && raw[0].StartsWith("Invalid diagnostic severity", StringComparison.Ordinal))
            return new AgentResult("error", raw[0], Degraded: Degraded);

        IReadOnlyList<string> hints = await EnrichDiagnosticsAsync(raw, ct).ConfigureAwait(false);

        int offset = Math.Max(0, request.Offset ?? 0);
        int limit = Math.Clamp(request.Limit ?? 100, 1, 2000);
        int diagnosticOffset = IsSelected(collection, "diagnostics") || collection is null ? offset : 0;
        int diagnosticLimit = IsSelected(collection, "diagnostics") || collection is null ? limit : 100;
        ResultPage<string> diagnosticPage = ResultPage<string>.Create(raw, diagnosticOffset, diagnosticLimit);

        DiagnosticDeltaSnapshot stableDelta = UpdateDiagnosticDelta(scope, diagnosticTarget, collection, raw);
        int addedLimit = IsSelected(collection, "diagnosticDelta.added") ? Math.Clamp(request.Limit ?? 50, 1, 2000) : 50;
        int removedLimit = IsSelected(collection, "diagnosticDelta.removed") ? Math.Clamp(request.Limit ?? 50, 1, 2000) : 50;
        ResultPage<string> addedPage = ResultPage<string>.Create(stableDelta.Added,
            IsSelected(collection, "diagnosticDelta.added") ? offset : 0, addedLimit);
        ResultPage<string> removedPage = ResultPage<string>.Create(stableDelta.Removed,
            IsSelected(collection, "diagnosticDelta.removed") ? offset : 0, removedLimit);
        var delta = new
        {
            added = addedPage,
            removed = removedPage,
            baselineCreated = stableDelta.BaselineCreated,
        };

        VerificationPage[] pages =
        [
            DescribePage("diagnostics", diagnosticPage, diagnosticLimit),
            DescribePage("diagnosticDelta.added", addedPage, addedLimit),
            DescribePage("diagnosticDelta.removed", removedPage, removedLimit),
        ];

        if (level == "affected")
        {
            AffectedSelection affected = await AffectedSelectionAsync(request.Target, ct).ConfigureAwait(false);
            return VerificationPageResult(Ok($"{raw.Count} diagnostics; {affected.Tests.Count} affected test(s).", new
            {
                diagnostics = diagnosticPage,
                suppressed = diagnosticReport.Suppressed,
                hints = hints.Count == 0 ? null : hints,
                diagnosticDelta = delta,
                affected.Projects,
                affected.Tests,
                configuration = Configuration,
            }), request.Target, scope, collection, pages);
        }

        string verifySummary = checkedFiles is int cf
            ? $"Verified {cf} file(s) ({Configuration})."
            : "Verification completed against the warm active configuration.";
        return VerificationPageResult(Ok(verifySummary, new
        {
            level,
            scope,
            checkedFiles,
            configuration = Configuration,
            diagnostics = diagnosticPage,
            suppressed = diagnosticReport.Suppressed,
            hints = hints.Count == 0 ? null : hints,
            diagnosticDelta = delta,
            validated = level == "analyzers"
                ? new[] { "parse", "semantic", "analyzers", Configuration }
                : level == "syntax"
                    ? new[] { "parse", Configuration }
                    : new[] { "parse", "semantic", Configuration },
        }), request.Target, scope, collection, pages);
    }

    private string ResolveVerifyScope(string? requestedScope, string? target, bool symbolTarget)
    {
        if (!string.IsNullOrWhiteSpace(requestedScope))
            return requestedScope.ToLowerInvariant();
        if (string.IsNullOrWhiteSpace(target) || symbolTarget ||
            string.Equals(target, "solution", StringComparison.OrdinalIgnoreCase) ||
            string.Equals(target, "all", StringComparison.OrdinalIgnoreCase))
        {
            return "solution";
        }
        if (FindDocument(target) is not null) return "file";
        if (CurrentSolution.Projects.Any(p => p.Name.Equals(target, StringComparison.OrdinalIgnoreCase)))
            return "project";
        return "file";
    }

    private DiagnosticDeltaSnapshot UpdateDiagnosticDelta(string scope, string? diagnosticTarget,
        string? collection, IReadOnlyList<string> raw)
    {
        string baselineKey = $"{scope}:{diagnosticTarget ?? "*"}:{Configuration}";
        HashSet<string> currentSet = raw.ToHashSet(StringComparer.Ordinal);
        lock (_diagnosticDeltaGate)
        {
            long epoch = SolutionEpoch;
            foreach (KeyValuePair<string, DiagnosticDeltaSnapshot> entry in _diagnosticDeltaSnapshots)
                if (entry.Value.Epoch != epoch) _diagnosticDeltaSnapshots.TryRemove(entry.Key, out _);
            if (collection is null || !_diagnosticDeltaSnapshots.TryGetValue(baselineKey, out DiagnosticDeltaSnapshot? deltaSnapshot) ||
                deltaSnapshot.Epoch != epoch)
            {
                _diagnosticBaselines.TryGetValue(baselineKey, out HashSet<string>? previousSet);
                string[] added = previousSet is null
                    ? Array.Empty<string>()
                    : currentSet.Except(previousSet).Order(StringComparer.Ordinal).ToArray();
                string[] removed = previousSet is null
                    ? Array.Empty<string>()
                    : previousSet.Except(currentSet).Order(StringComparer.Ordinal).ToArray();
                deltaSnapshot = new DiagnosticDeltaSnapshot(epoch, added, removed, previousSet is null);
                _diagnosticDeltaSnapshots[baselineKey] = deltaSnapshot;
                _diagnosticBaselines[baselineKey] = currentSet;
            }
            return deltaSnapshot;
        }
    }

    private static AgentResult VerificationPageResult(AgentResult result, string? target, string scope,
        string? selectedCollection, IReadOnlyList<VerificationPage> pages)
    {
        IEnumerable<VerificationPage> continuationPages = selectedCollection is null
            ? pages.Where(page => page.Collection == "diagnostics")
            : pages.Where(page => page.Collection == selectedCollection);
        string[] next = continuationPages.Where(page => page.NextOffset is not null)
            .Select(page => BuildVerificationNext(page.Collection, target, scope, page.NextOffset!.Value, page.Limit))
            .Distinct(StringComparer.Ordinal)
            .ToArray();
        if (next.Length > 0) return result.WithNext(next);

        VerificationPage? emptyPage = selectedCollection is not null
            ? continuationPages.FirstOrDefault(page => page.Empty)
            : null;
        if (emptyPage is not null)
            return result.WithNext(BuildVerificationBroader(target, scope));
        return result;
    }

    private static VerificationPage DescribePage<T>(string collection, ResultPage<T> page, int limit) =>
        new(collection, page.NextOffset, limit,
            page.Returned == 0 || (page.Total == 1 && page.Items.Count == 1 && page.Items[0] is string text &&
            text == "No errors or warnings."));

    private static bool IsSelected(string? collection, string expected) =>
        string.Equals(collection, expected, StringComparison.Ordinal);

    private static string? NormalizeVerificationCollection(string? value) => value?.Trim().ToLowerInvariant() switch
    {
        null or "" => null,
        "diagnostics" => "diagnostics",
        "diagnosticdelta.added" => "diagnosticDelta.added",
        "diagnosticdelta.removed" => "diagnosticDelta.removed",
        _ => null,
    };

    private static string BuildVerificationNext(string collection, string? target, string scope,
        int offset, int limit)
    {
        string targetArgument = !string.Equals(scope, "solution", StringComparison.OrdinalIgnoreCase) &&
            !string.IsNullOrWhiteSpace(target) ? $" {QuoteCliArgument(target)}" : "";
        string scopeArgument = string.Equals(scope, "solution", StringComparison.OrdinalIgnoreCase)
            ? "" : $" --scope {scope}";
        return $"verify diagnostics{targetArgument}{scopeArgument} --collection {collection} --offset {offset} --limit {limit}";
    }

    private static string BuildVerificationBroader(string? target, string scope)
    {
        string targetArgument = !string.IsNullOrWhiteSpace(target) ? $" {QuoteCliArgument(target)}" : "";
        string scopeArgument = string.Equals(scope, "solution", StringComparison.OrdinalIgnoreCase)
            ? "" : $" --scope {scope}";
        return $"verify diagnostics{targetArgument}{scopeArgument}";
    }

    private static string QuoteCliArgument(string value) =>
        value.Any(char.IsWhiteSpace) || value.Contains('"')
            ? $"\"{value.Replace("\"", "\\\"", StringComparison.Ordinal)}\""
            : value;

    private AgentResult DegradedVerificationResult()
    {
        string[] unresolved = UnresolvedProjects.Select(ExtractProjectName)
            .Where(name => !string.IsNullOrWhiteSpace(name))
            .Distinct(StringComparer.OrdinalIgnoreCase)
            .ToArray();
        string restore = unresolved.Length == 0
            ? "build restore"
            : $"build restore --project {string.Join(',', unresolved)}";
        return new AgentResult("error",
            DegradedMessage(),
            Data: AutoRestore is { Attempted: true, Succeeded: false }
                ? new { autoRestore = AutoRestore, degradedReasons = DegradedReasons() }
                : null,
            Degraded: true).WithNext(restore);
    }

    private static string ExtractProjectName(string value)
    {
        Match match = Regex.Match(value, @"^Project '([^']+)'", RegexOptions.CultureInvariant);
        return match.Success ? match.Groups[1].Value : value;
    }

    /// <summary>Runs a bounded restore, build, rebuild, test, or async build-handle action.</summary>
    /// <param name="request">Agent request.</param>
    /// <param name="ct">Cancellation token.</param>
    public async Task<AgentResult> BuildAsync(AgentRequest request, CancellationToken ct = default)
    {
        string action = request.Action?.ToLowerInvariant() ?? "build";
        if (string.Equals(request.Target?.Trim(), "changed", StringComparison.OrdinalIgnoreCase) &&
            action is "test" or "build_test" or "build+test" or "verify" or "check_test")
        {
            return await BuildChangedAsync(request, action, ct).ConfigureAwait(false);
        }
        string target = string.IsNullOrWhiteSpace(request.Target)
            ? SolutionPath
            : Path.IsPathRooted(request.Target)
                ? Path.GetFullPath(request.Target)
                : Path.GetFullPath(Path.Combine(SolutionDirectory, request.Target));
        if (action == "status")
        {
            if (request.Target is null || !_builds.TryGetValue(request.Target, out var tracked))
                return AgentResult.Error("Unknown build handle.");
            return Ok(tracked.Process.HasExited ? "Build process finished." : "Build process is running.", new
            {
                handle = request.Target,
                running = !tracked.Process.HasExited,
                exitCode = tracked.Process.HasExited ? tracked.Process.ExitCode : (int?)null,
                started = tracked.Started,
                artifact = $"artifact://build/{Path.GetFileNameWithoutExtension(tracked.LogPath)}",
            });
        }
        if (action == "cancel")
        {
            if (request.Target is null || !_builds.TryGetValue(request.Target, out var tracked))
                return AgentResult.Error("Unknown build handle.");
            if (!tracked.Process.HasExited) tracked.Process.Kill(entireProcessTree: true);
            return Ok("Build cancellation requested.", new { handle = request.Target });
        }
        if (action == "affected")
        {
            List<Project> projects = AffectedProjects(request.Target).ToList();
            AffectedSelection selection = await AffectedSelectionAsync(request.Target, ct).ConfigureAwait(false);
            return Ok("Affected projects and test projects.", new
            {
                projects = projects.Select(p => p.Name),
                tests = projects.Where(IsTestProject).Select(p => p.Name),
                testMethods = selection.Tests,
            });
        }
        if (action == "start")
        {
            string handle = "build:" + Guid.NewGuid().ToString("N")[..12];
            string logId = Guid.NewGuid().ToString("N");
            string logDir = Path.Combine(Environment.GetFolderPath(Environment.SpecialFolder.LocalApplicationData), "semantic", "artifacts");
            Directory.CreateDirectory(logDir);
            PruneArtifacts(logDir, 200, TimeSpan.FromDays(14));
            string logPath = Path.Combine(logDir, logId + ".log");
            ProcessStartInfo psi = CreateDotnetStartInfo("build", target, request.Configuration ?? Configuration, false);
            psi.UseShellExecute = false;
            psi.RedirectStandardOutput = true;
            psi.RedirectStandardError = true;
            System.Diagnostics.Process process = System.Diagnostics.Process.Start(psi)
                ?? throw new InvalidOperationException("Could not start dotnet.");
            _builds[handle] = (process, logPath, DateTimeOffset.UtcNow);
            _ = CaptureBuildLogAsync(process, logPath);
            return Ok("Build started.", new { handle, artifact = $"artifact://build/{logId}" });
        }

        JsonElement buildArgs = request.Arguments ?? default;
        bool noRestore = string.Equals(Arg(buildArgs, "noRestore"), "true", StringComparison.OrdinalIgnoreCase);
        bool noBuild = string.Equals(Arg(buildArgs, "noBuild"), "true", StringComparison.OrdinalIgnoreCase);
        bool runFmt = string.Equals(Arg(buildArgs, "fmt"), "true", StringComparison.OrdinalIgnoreCase);
        string? fmtNote = runFmt ? "fmt not supported for .NET here" : null;
        int? timeoutSeconds = int.TryParse(Arg(buildArgs, "timeoutSec"), out int parsedTimeout) ? parsedTimeout : null;
        string cfg = request.Configuration ?? Configuration;

        if (action is "build_test" or "build+test" or "verify")
        {
            var comboStarted = Stopwatch.StartNew();
            TimeSpan softTotal = Semantic.Core.Process.BoundedProcessRunner.ResolveSoftTimeout();
            bool effectiveNoRestore = !string.Equals(Arg(buildArgs, "noRestore"), "false", StringComparison.OrdinalIgnoreCase) &&
                CurrentSolution.Projects.Any(p => p.FilePath is not null &&
                    File.Exists(Path.Combine(Path.GetDirectoryName(p.FilePath)!, "obj", "project.assets.json")));
            Semantic.Core.Process.DotnetSoftRunOutcome buildSoft = await RunDotnetSoftBoundedAsync(
                "build", SolutionPath, cfg, false, null, ct,
                noRestore: effectiveNoRestore, timeoutSeconds: timeoutSeconds, softTimeoutOverride: softTotal).ConfigureAwait(false);
            if (buildSoft.StillRunning)
            {
                return AppendFmtNote(
                    HandoffDotnetToBackground($"dotnet build {Path.GetFileName(SolutionPath)}", cfg, buildSoft, null),
                    fmtNote);
            }

            Semantic.Core.Process.DotnetRunOutcome buildRun = buildSoft.Completed!.Value;
            if (buildRun.ExitCode != 0 || buildRun.TimedOut)
            {
                string failArtifact = StoreArtifact("build", buildRun.Output);
                string summary = buildRun.TimedOut
                    ? $"dotnet build {Path.GetFileName(SolutionPath)} TIMED OUT (tests skipped)."
                    : $"dotnet build {Path.GetFileName(SolutionPath)} failed with exit code {buildRun.ExitCode} (tests skipped).";
                return AppendFmtNote(new AgentResult("error",
                    summary,
                    new
                    {
                        exitCode = buildRun.ExitCode,
                        buildExitCode = buildRun.ExitCode,
                        lines = buildRun.Important,
                        timedOut = buildRun.TimedOut ? (bool?)true : null,
                        pipeForceClosed = buildRun.PipeForceClosed ? (bool?)true : null,
                        degradedReasons = buildRun.TimedOut ? _buildTimeoutReasons : null,
                        checksSkipped = buildRun.TimedOut ? _buildTimeoutSkipped : null,
                    },
                    Artifact: failArtifact,
                    Degraded: buildRun.TimedOut), fmtNote);
            }

            await TryRecoverDegradedAfterBuildAsync(cfg, ct).ConfigureAwait(false);

            (string testTarget, string? testFilter) = ResolveDotnetTarget(request, "test", target);
            TimeSpan remainingSoft = softTotal - comboStarted.Elapsed;
            if (remainingSoft < TimeSpan.FromMilliseconds(500))
            {
                remainingSoft = TimeSpan.FromMilliseconds(500);
            }
            Semantic.Core.Process.DotnetSoftRunOutcome testSoft = await RunDotnetSoftBoundedAsync(
                "test", testTarget, cfg, false, testFilter, ct,
                noRestore: true, noBuild: true, timeoutSeconds: timeoutSeconds, softTimeoutOverride: remainingSoft).ConfigureAwait(false);
            if (testSoft.StillRunning)
            {
                string testLabel = $"dotnet test {Path.GetFileName(testTarget)}{(testFilter is null ? "" : $" --filter {testFilter}")}";
                return AppendFmtNote(HandoffDotnetToBackground(testLabel, cfg, testSoft, buildRun.Output), fmtNote);
            }

            Semantic.Core.Process.DotnetRunOutcome testRun = testSoft.Completed!.Value;
            var combined = new List<string>(buildRun.Important.Count + testRun.Important.Count + 2) { "--- build ---" };
            combined.AddRange(buildRun.Important);
            combined.Add("--- test ---");
            combined.AddRange(testRun.Important);
            string comboArtifact = StoreArtifact("build", buildRun.Output + Environment.NewLine + testRun.Output);
            bool anyPipeClosed = buildRun.PipeForceClosed || testRun.PipeForceClosed;
            string comboSummary = testRun.TimedOut
                ? $"dotnet build + test {Path.GetFileName(testTarget)}{(testFilter is null ? "" : $" --filter {testFilter}")} TIMED OUT."
                : $"dotnet build + test {Path.GetFileName(testTarget)}{(testFilter is null ? "" : $" --filter {testFilter}")} exited with code {testRun.ExitCode}.";
            return AppendFmtNote(new AgentResult(testRun.ExitCode == 0 && !testRun.TimedOut ? "ok" : "error",
                comboSummary,
                new
                {
                    exitCode = testRun.ExitCode,
                    buildExitCode = buildRun.ExitCode,
                    testExitCode = testRun.ExitCode,
                    lines = combined,
                    timedOut = testRun.TimedOut ? (bool?)true : null,
                    pipeForceClosed = anyPipeClosed ? (bool?)true : null,
                    degradedReasons = testRun.TimedOut ? _testTimeoutReasons : null,
                    checksSkipped = testRun.TimedOut ? _testTimeoutSkipped : null,
                },
                Artifact: comboArtifact,
                Degraded: testRun.TimedOut), fmtNote);
        }

        string verb = action switch { "restore" => "restore", "test" => "test", _ => "build" };
        (target, string? filter) = ResolveDotnetTarget(request, verb, target);
        Semantic.Core.Process.DotnetSoftRunOutcome softRun = await RunDotnetSoftBoundedAsync(
            verb, target, cfg, action == "rebuild", filter, ct,
            noRestore: noRestore, noBuild: noBuild, timeoutSeconds: timeoutSeconds).ConfigureAwait(false);
        string label = $"dotnet {verb} {Path.GetFileName(target)}{(filter is null ? "" : $" --filter {filter}")}";
        if (softRun.StillRunning)
        {
            return AppendFmtNote(HandoffDotnetToBackground(label, cfg, softRun, null), fmtNote);
        }

        Semantic.Core.Process.DotnetRunOutcome run = softRun.Completed!.Value;
        if (run.ExitCode == 0 && !run.TimedOut)
        {
            await TryRecoverDegradedAfterBuildAsync(cfg, ct).ConfigureAwait(false);
        }
        string artifact = StoreArtifact("build", run.Output);
        string verbSummary = Semantic.Core.Process.DotnetTestSummary.FormatVerbSummary(verb, label, run, SolutionDirectory);
        return AppendFmtNote(new AgentResult(run.ExitCode == 0 && !run.TimedOut ? "ok" : "error",
            verbSummary,
            new
            {
                exitCode = run.ExitCode,
                lines = run.Important,
                timedOut = run.TimedOut ? (bool?)true : null,
                pipeForceClosed = run.PipeForceClosed ? (bool?)true : null,
                degradedReasons = run.TimedOut ? new[] { $"dotnet {verb} timed out (process tree terminated)" } : null,
                checksSkipped = run.TimedOut ? new[] { $"dotnet {verb}" } : null,
            },
            Artifact: artifact,
            Degraded: run.TimedOut), fmtNote);
    }

    private static AgentResult AppendFmtNote(AgentResult result, string? fmtNote) =>
        fmtNote is null ? result : result with { Summary = $"{result.Summary} [{fmtNote}]" };

    private AgentResult HandoffDotnetToBackground(
        string label,
        string configuration,
        Semantic.Core.Process.DotnetSoftRunOutcome soft,
        string? priorOutput)
    {
        string partialBody = string.IsNullOrEmpty(priorOutput)
            ? (soft.PartialOutput ?? string.Empty)
            : priorOutput + Environment.NewLine + (soft.PartialOutput ?? string.Empty);
        string partialLog = Semantic.Core.Process.BackgroundBuildTracker.FormatPartialLog(
            partialBody, label, soft.ElapsedSeconds, soft.HardTimeout.TotalSeconds);
        (string artifactId, string artifactHandle) = Semantic.Core.Process.BackgroundBuildTracker.CreateBuildArtifact(partialLog);

        string[] partialTailLines = partialBody
            .Split('\n')
            .Select(l => l.TrimEnd('\r'))
            .Where(l => !string.IsNullOrWhiteSpace(l))
            .TakeLast(25)
            .ToArray();
        string partialTail = string.Join('\n', partialTailLines);

        if (soft.BackgroundHandle is { } bgHandle)
        {
            Semantic.Core.Process.BackgroundBuildTracker.ActiveBuildRegistration reg = _bgBuilds.RegisterActive(bgHandle);
            string? trxPath = soft.TrxPath;
            Task bgTask = Task.Run(async () =>
            {
                using (reg)
                {
                    (Semantic.Core.Process.BoundedProcessResult procRes, double dur) =
                        await bgHandle.WaitToCompletionAsync().ConfigureAwait(false);
                    Semantic.Core.Process.DotnetRunOutcome finalRun =
                        Semantic.Core.Process.DotnetRunner.FinalizeRunOutcome(procRes, trxPath);
                    string fullBody = string.IsNullOrEmpty(priorOutput)
                        ? finalRun.Output
                        : priorOutput + Environment.NewLine + finalRun.Output;
                    string finalSummary = finalRun.TimedOut
                        ? FormattableString.Invariant($"{label} TIMED OUT after {soft.HardTimeout.TotalSeconds:F0}s (hard limit reached).")
                        : label.StartsWith("dotnet test ", StringComparison.Ordinal)
                            ? Semantic.Core.Process.DotnetTestSummary.FormatVerbSummary("test", label, finalRun, SolutionDirectory)
                            : FormattableString.Invariant($"{label} exited with code {finalRun.ExitCode} in {dur:F1}s.");
                    string fullLog = Semantic.Core.Process.BackgroundBuildTracker.FormatCompletedLog(fullBody, finalSummary);
                    Semantic.Core.Process.BackgroundBuildTracker.UpdateBuildArtifactAtomic(artifactId, fullLog);

                    if (finalRun.ExitCode == 0 && !finalRun.TimedOut && !_bgBuilds.IsDisposed)
                    {
                        await TryRecoverDegradedAfterBuildAsync(configuration, CancellationToken.None).ConfigureAwait(false);
                    }

                    _bgBuilds.RecordCompleted(new Semantic.Core.Process.BackgroundBuildReport(
                        label, artifactHandle, finalRun.ExitCode, finalRun.TimedOut, dur, finalSummary));
                }
            });
            reg.AttachTask(bgTask);
        }

        string handoffSummary = FormattableString.Invariant(
            $"{label} still running after {soft.ElapsedSeconds:F1}s; continuing in background (hard limit {soft.HardTimeout.TotalSeconds:F0}s). Read {artifactHandle} or wait for next tool call for final result.");
        return new AgentResult(
            "ok",
            handoffSummary,
            new
            {
                stillRunning = true,
                partial = true,
                durationSeconds = soft.ElapsedSeconds,
                hardTimeoutSeconds = (int)soft.HardTimeout.TotalSeconds,
                lines = soft.PartialImportant,
                output = partialTail,
            },
            Artifact: artifactHandle).WithNext($"read(\"{artifactHandle}\")");
    }

    private async Task TryRecoverDegradedAfterBuildAsync(string configuration, CancellationToken ct)
    {
        if (!Degraded)
        {
            return;
        }
        try
        {
            await ReloadSolutionAsync(configuration, allowAutoRestore: false, ct).ConfigureAwait(false);
        }
        catch (Exception ex) when (ex is IOException or InvalidOperationException or UnauthorizedAccessException or OperationCanceledException)
        {
            await Console.Error.WriteLineAsync($"[reload] post-build degraded recovery skipped: {ex.Message}").ConfigureAwait(false);
        }
    }

    private IEnumerable<Project> AffectedProjects(string? target)
    {
        Project? seed = string.IsNullOrWhiteSpace(target) ? null : FindDocument(target)?.Project ??
            CurrentSolution.Projects.FirstOrDefault(p => p.Name.Equals(target, StringComparison.OrdinalIgnoreCase));
        if (seed is null) return CurrentSolution.Projects;
        ProjectDependencyGraph graph = CurrentSolution.GetProjectDependencyGraph();
        HashSet<ProjectId> ids = graph.GetProjectsThatTransitivelyDependOnThisProject(seed.Id).Append(seed.Id).ToHashSet();
        return CurrentSolution.Projects.Where(p => ids.Contains(p.Id));
    }

    private sealed record AffectedSelection(IReadOnlyList<string> Projects, IReadOnlyList<object> Tests);

    private async Task<AffectedSelection> AffectedSelectionAsync(string? target, CancellationToken ct)
    {
        var symbols = new List<ISymbol>();
        if (!string.IsNullOrWhiteSpace(target))
        {
            (ISymbol? symbol, _) = await ResolveAsync(ExpandHandle(target), ct).ConfigureAwait(false);
            if (symbol is not null) symbols.Add(symbol);
            else if (FindDocument(target) is { } document)
            {
                SyntaxNode? root = await document.GetSyntaxRootAsync(ct).ConfigureAwait(false);
                SemanticModel? model = await document.GetSemanticModelAsync(ct).ConfigureAwait(false);
                if (root is not null && model is not null)
                {
                    symbols.AddRange(root.DescendantNodes().Where(IsDeclaration)
                        .Select(node => model.GetDeclaredSymbol(node, ct)).OfType<ISymbol>());
                }
            }
        }
        var tests = new List<ISymbol>();
        int symbolCount = 0;
        foreach (ISymbol symbol in symbols.Distinct(SymbolEqualityComparer.Default))
        {
            if (symbolCount++ >= 100) break;
            tests.AddRange(await FindRelatedTestsAsync(symbol, ct).ConfigureAwait(false));
        }
        object[] mapped = tests.Distinct(SymbolEqualityComparer.Default).Select(test =>
        {
            FileLinePositionSpan? location = test.Locations.FirstOrDefault(x => x.IsInSource)?.GetLineSpan();
            return (object)new
            {
                name = test.ToDisplayString(),
                file = location is null ? null : Relative(location.Value.Path),
                line = location?.StartLinePosition.Line + 1,
            };
        }).ToArray();
        return new AffectedSelection(AffectedProjects(target).Select(p => p.Name).ToArray(), mapped);
    }

    private static bool IsTestProject(Project project) => project.Name.Contains("test", StringComparison.OrdinalIgnoreCase) ||
        project.FilePath?.Replace('\\', '/').Contains("/tests/", StringComparison.OrdinalIgnoreCase) == true ||
        project.MetadataReferences.Any(r => Path.GetFileNameWithoutExtension(r.Display ?? "") is
            "xunit.core" or "nunit.framework" or "Microsoft.VisualStudio.TestPlatform.TestFramework");
}
