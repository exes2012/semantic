using Semantic.Core.Process;
using Semantic.Core.Workspace;

namespace Semantic.Core;

internal sealed record ChangedBuildPlan(
    bool NoChanges,
    bool NotGitRepo,
    bool Escalated,
    string? Reason,
    IReadOnlyList<string> ChangedFiles,
    IReadOnlyList<Project> AffectedProjects,
    IReadOnlyList<Project> AffectedTestProjects,
    int TotalTestProjects);

internal sealed record ChangedBatchOutcome(
    bool HandedOff,
    AgentResult? HandoffResult,
    int ExitCode,
    bool TimedOut,
    bool PipeForceClosed,
    List<string> Important,
    string Output,
    List<string> Summaries);

public sealed partial class WorkspaceHost
{
    private async Task<AgentResult> BuildChangedAsync(AgentRequest request, string action, CancellationToken ct)
    {
        JsonElement buildArgs = request.Arguments ?? default;
        bool noRestore = string.Equals(Arg(buildArgs, "noRestore"), "true", StringComparison.OrdinalIgnoreCase);
        bool noBuild = string.Equals(Arg(buildArgs, "noBuild"), "true", StringComparison.OrdinalIgnoreCase);
        bool explicitRestoreFalse = string.Equals(Arg(buildArgs, "noRestore"), "false", StringComparison.OrdinalIgnoreCase);
        bool runFmt = string.Equals(Arg(buildArgs, "fmt"), "true", StringComparison.OrdinalIgnoreCase);
        string? fmtNote = runFmt ? "fmt not supported for .NET here" : null;
        int? timeoutSeconds = int.TryParse(Arg(buildArgs, "timeoutSec"), out int parsedTimeout) ? parsedTimeout : null;
        string cfg = request.Configuration ?? Configuration;
        string? filter = Arg(buildArgs, "filter");
        bool isBuildTest = action is "build_test" or "build+test" or "verify" or "check_test";

        ChangedBuildPlan plan = await SelectChangedBuildPlanAsync(ct).ConfigureAwait(false);
        if (plan.NoChanges)
        {
            string msg = plan.NotGitRepo
                ? "no changes (not a git repository; nothing to run)."
                : "no changes (0 .cs/.csproj/.props/.sln changed files; nothing to run).";
            return AppendFmtNote(Ok(msg, new
            {
                affected = CreateAffectedPayload(plan, Array.Empty<string>(), Array.Empty<string>()),
            }), fmtNote);
        }

        AgentResult result = await ExecuteChangedPlanAsync(
            plan, isBuildTest, explicitRestoreFalse, cfg, filter, noRestore, noBuild, timeoutSeconds, ct)
            .ConfigureAwait(false);
        return AppendFmtNote(result, fmtNote);
    }

    internal async Task<ChangedBuildPlan> SelectChangedBuildPlanAsync(CancellationToken ct)
    {
        Solution solution = CurrentSolution;
        int totalTests = solution.Projects.Count(IsTestProject);
        (bool isGitRepo, HashSet<string> merged) = await CollectMergedChangedPathsAsync(solution, ct)
            .ConfigureAwait(false);

        if (merged.Count == 0)
        {
            return EmptyChangedPlan(isGitRepo, isGitRepo ? "no changes" : "not a git repository", totalTests);
        }

        string[] orderedFull = merged.Order(StringComparer.OrdinalIgnoreCase).ToArray();
        string[] changedRel = orderedFull.Select(Relative).Distinct(StringComparer.OrdinalIgnoreCase).ToArray();

        if (CheckSolutionEscalation(solution, orderedFull) is { } escalationReason)
        {
            return EscalatedChangedPlan(isGitRepo, escalationReason, changedRel, totalTests);
        }

        (List<Project> seeds, string? seedEscalation) = ResolveSeedProjects(solution, orderedFull);
        if (seedEscalation is not null)
        {
            return EscalatedChangedPlan(isGitRepo, seedEscalation, changedRel, totalTests);
        }

        if (seeds.Count == 0)
        {
            return EmptyChangedPlan(isGitRepo, "no solution-owned .cs/.csproj/.props changed files", totalTests);
        }

        return BuildAffectedPlanFromSeeds(solution, seeds, isGitRepo, changedRel, totalTests);
    }

    private static ChangedBuildPlan EmptyChangedPlan(bool isGitRepo, string reason, int totalTests) =>
        new(
            NoChanges: true,
            NotGitRepo: !isGitRepo,
            Escalated: false,
            Reason: reason,
            ChangedFiles: Array.Empty<string>(),
            AffectedProjects: Array.Empty<Project>(),
            AffectedTestProjects: Array.Empty<Project>(),
            TotalTestProjects: totalTests);

    private static ChangedBuildPlan EscalatedChangedPlan(
        bool isGitRepo,
        string reason,
        string[] changedRel,
        int totalTests) =>
        new(
            NoChanges: false,
            NotGitRepo: !isGitRepo,
            Escalated: true,
            Reason: reason,
            ChangedFiles: changedRel,
            AffectedProjects: Array.Empty<Project>(),
            AffectedTestProjects: Array.Empty<Project>(),
            TotalTestProjects: totalTests);

    private static ChangedBuildPlan BuildAffectedPlanFromSeeds(
        Solution solution,
        List<Project> seeds,
        bool isGitRepo,
        string[] changedRel,
        int totalTests)
    {
        ProjectDependencyGraph graph = solution.GetProjectDependencyGraph();
        var affectedIds = new HashSet<ProjectId>();
        foreach (Project seed in seeds)
        {
            affectedIds.Add(seed.Id);
            foreach (ProjectId depId in graph.GetProjectsThatTransitivelyDependOnThisProject(seed.Id))
            {
                affectedIds.Add(depId);
            }
        }

        Project[] affectedProjects = solution.Projects
            .Where(p => affectedIds.Contains(p.Id))
            .OrderBy(p => p.Name, StringComparer.OrdinalIgnoreCase)
            .ToArray();
        Project[] affectedTests = affectedProjects
            .Where(IsTestProject)
            .OrderBy(p => p.Name, StringComparer.OrdinalIgnoreCase)
            .ToArray();

        return new ChangedBuildPlan(
            NoChanges: false,
            NotGitRepo: !isGitRepo,
            Escalated: false,
            Reason: null,
            ChangedFiles: changedRel,
            AffectedProjects: affectedProjects,
            AffectedTestProjects: affectedTests,
            TotalTestProjects: totalTests);
    }

    private async Task<(bool IsGitRepo, HashSet<string> Files)> CollectMergedChangedPathsAsync(
        Solution solution,
        CancellationToken ct)
    {
        (bool isGitRepo, List<string> gitFiles) = await QueryGitChangedBuildFilesAsync(solution, ct)
            .ConfigureAwait(false);
        var merged = new HashSet<string>(gitFiles, StringComparer.OrdinalIgnoreCase);
        foreach (string srcFile in await CollectChangedSourceFilesAsync(ct).ConfigureAwait(false))
        {
            string full = Path.GetFullPath(srcFile);
            if (!IsUnderIgnoredBuildDirectory(full))
            {
                merged.Add(full);
            }
        }
        return (isGitRepo, merged);
    }

    private async Task<AgentResult> ExecuteChangedPlanAsync(
        ChangedBuildPlan plan,
        bool isBuildTest,
        bool explicitRestoreFalse,
        string cfg,
        string? filter,
        bool noRestore,
        bool noBuild,
        int? timeoutSeconds,
        CancellationToken ct)
    {
        (string header, object affected, string[] targetPaths, string testVerb) = ResolveChangedExecutionTargets(
            plan, isBuildTest);

        if (targetPaths.Length == 0)
        {
            return Ok(header, new { exitCode = 0, lines = Array.Empty<string>(), affected });
        }

        if (testVerb == "build")
        {
            return await RunBuildOnlyBatchAsync(
                header, targetPaths, explicitRestoreFalse, cfg, noRestore, timeoutSeconds, affected, ct)
                .ConfigureAwait(false);
        }

        ChangedBatchOutcome? priorBuild = null;
        var comboStarted = Stopwatch.StartNew();
        TimeSpan softTotal = BoundedProcessRunner.ResolveSoftTimeout();
        if (isBuildTest)
        {
            priorBuild = await RunTargetBatchAsync(
                "build", targetPaths, explicitRestoreFalse, cfg, null, noRestore: false, noBuild: false,
                timeoutSeconds, softTotal, string.Empty, ct).ConfigureAwait(false);
            if (priorBuild.HandedOff) return priorBuild.HandoffResult!;
            if (priorBuild.ExitCode != 0 || priorBuild.TimedOut)
            {
                string failArt = StoreArtifact("build", priorBuild.Output);
                return BuildChangedBatchResult(
                    header, priorBuild, buildExitCode: priorBuild.ExitCode, testExitCode: null, failArt, affected);
            }
            await TryRecoverDegradedAfterBuildAsync(cfg, ct).ConfigureAwait(false);
        }

        TimeSpan? testSoft = isBuildTest ? RemainingComboTimeout(softTotal, comboStarted.Elapsed) : null;
        ChangedBatchOutcome testRun = await RunTargetBatchAsync(
            "test", targetPaths, explicitRestoreFalse, cfg, filter,
            noRestore: isBuildTest || noRestore, noBuild: isBuildTest || noBuild,
            timeoutSeconds, testSoft, priorBuild?.Output ?? string.Empty, ct).ConfigureAwait(false);
        if (testRun.HandedOff) return testRun.HandoffResult!;

        if (testRun.ExitCode == 0 && !testRun.TimedOut)
        {
            await TryRecoverDegradedAfterBuildAsync(cfg, ct).ConfigureAwait(false);
        }
        return CombineComboOrTestResult(header, priorBuild, testRun, affected);
    }

    private async Task<AgentResult> RunBuildOnlyBatchAsync(
        string header,
        string[] targetPaths,
        bool explicitRestoreFalse,
        string cfg,
        bool noRestore,
        int? timeoutSeconds,
        object affected,
        CancellationToken ct)
    {
        ChangedBatchOutcome buildOnly = await RunTargetBatchAsync(
            "build", targetPaths, explicitRestoreFalse, cfg, null, noRestore, noBuild: false,
            timeoutSeconds, softBudget: null, priorOutput: string.Empty, ct).ConfigureAwait(false);
        if (buildOnly.HandedOff) return buildOnly.HandoffResult!;
        if (buildOnly.ExitCode == 0 && !buildOnly.TimedOut)
        {
            await TryRecoverDegradedAfterBuildAsync(cfg, ct).ConfigureAwait(false);
        }
        string buildArt = StoreArtifact("build", buildOnly.Output);
        return BuildChangedBatchResult(header, buildOnly, buildExitCode: null, testExitCode: null, buildArt, affected);
    }

    private (string Header, object Affected, string[] Targets, string Verb) ResolveChangedExecutionTargets(
        ChangedBuildPlan plan,
        bool isBuildTest)
    {
        if (plan.Escalated)
        {
            object affected = CreateAffectedPayload(plan, Array.Empty<string>(), Array.Empty<string>());
            return ($"FULL RUN (target=changed escalated: {plan.Reason})", affected, [SolutionPath], "test");
        }

        string[] affectedNames = plan.AffectedProjects.Select(p => p.Name).ToArray();
        string[] testNames = plan.AffectedTestProjects.Select(p => p.Name).ToArray();
        int notRunCount = Math.Max(0, plan.TotalTestProjects - plan.AffectedTestProjects.Count);
        object partialAffected = CreateAffectedPayload(plan, affectedNames, testNames);

        if (plan.AffectedTestProjects.Count == 0)
        {
            if (!isBuildTest)
            {
                string skipHeader = $"PARTIAL CHECK (target=changed): ran none (0 affected test project(s) for {string.Join(", ", affectedNames)}) for {plan.ChangedFiles.Count} changed file(s); not run: {notRunCount} other test project(s)";
                return (skipHeader, partialAffected, Array.Empty<string>(), "none");
            }
            string[] buildTargets = plan.AffectedProjects.Select(p => p.FilePath).OfType<string>().ToArray();
            string buildHeader = $"PARTIAL CHECK (target=changed): ran {string.Join(", ", affectedNames)} (build only; 0 affected test project(s)) for {plan.ChangedFiles.Count} changed file(s); not run: {notRunCount} other test project(s)";
            return (buildHeader, partialAffected, buildTargets, "build");
        }

        string[] testTargets = plan.AffectedTestProjects.Select(p => p.FilePath).OfType<string>().ToArray();
        string header = $"PARTIAL CHECK (target=changed): ran {string.Join(", ", testNames)} for {plan.ChangedFiles.Count} changed file(s); not run: {notRunCount} other test project(s)";
        return (header, partialAffected, testTargets, "test");
    }

    private async Task<ChangedBatchOutcome> RunTargetBatchAsync(
        string verb,
        string[] targets,
        bool explicitRestoreFalse,
        string cfg,
        string? filter,
        bool noRestore,
        bool noBuild,
        int? timeoutSeconds,
        TimeSpan? softBudget,
        string priorOutput,
        CancellationToken ct)
    {
        var important = new List<string>();
        var output = new StringBuilder(priorOutput);
        var summaries = new List<string>();
        int exitCode = 0;
        bool timedOut = false;
        bool pipeClosed = false;

        foreach (string targetPath in targets)
        {
            bool effectiveNoRestore = ResolveBatchNoRestore(verb, targetPath, noRestore, explicitRestoreFalse);
            DotnetSoftRunOutcome softRun = await RunDotnetSoftBoundedAsync(
                verb, targetPath, cfg, false, filter, ct,
                noRestore: effectiveNoRestore, noBuild: noBuild,
                timeoutSeconds: timeoutSeconds, softTimeoutOverride: softBudget).ConfigureAwait(false);
            string label = FormatTargetLabel(verb, targetPath, filter);
            if (softRun.StillRunning)
            {
                return new ChangedBatchOutcome(
                    HandedOff: true,
                    HandoffResult: HandoffDotnetToBackground(label, cfg, softRun, output.ToString()),
                    0, false, false, important, string.Empty, summaries);
            }
            DotnetRunOutcome run = softRun.Completed!.Value;
            if (run.ExitCode != 0 && exitCode == 0) exitCode = run.ExitCode;
            timedOut |= run.TimedOut;
            pipeClosed |= run.PipeForceClosed;
            important.AddRange(run.Important);
            output.AppendLine(run.Output);
            summaries.Add(DotnetTestSummary.FormatVerbSummary(verb, label, run, SolutionDirectory));
        }

        return new ChangedBatchOutcome(false, null, exitCode, timedOut, pipeClosed, important, output.ToString(), summaries);
    }

    private bool ResolveBatchNoRestore(string verb, string targetPath, bool noRestore, bool explicitRestoreFalse)
    {
        if (noRestore) return true;
        if (verb != "build" || explicitRestoreFalse) return false;
        if (string.Equals(targetPath, SolutionPath, StringComparison.OrdinalIgnoreCase))
        {
            return CurrentSolution.Projects.Any(ProjectHasAssetsFile);
        }
        string? dir = Path.GetDirectoryName(targetPath);
        return dir is not null && File.Exists(Path.Combine(dir, "obj", "project.assets.json"));
    }

    private static string FormatTargetLabel(string verb, string targetPath, string? filter) =>
        $"dotnet {verb} {Path.GetFileName(targetPath)}{(filter is null ? "" : $" --filter {filter}")}";

    private static AgentResult CombineComboOrTestResult(
        string header,
        ChangedBatchOutcome? priorBuild,
        ChangedBatchOutcome testRun,
        object affected)
    {
        var lines = new List<string>();
        if (priorBuild is not null)
        {
            lines.Add("--- build ---");
            lines.AddRange(priorBuild.Important);
            lines.Add("--- test ---");
        }
        lines.AddRange(testRun.Important);

        var combinedOutcome = testRun with
        {
            Important = lines,
            PipeForceClosed = testRun.PipeForceClosed || (priorBuild?.PipeForceClosed ?? false),
        };
        string artifact = StoreArtifact("build", testRun.Output);
        return BuildChangedBatchResult(
            header,
            combinedOutcome,
            buildExitCode: priorBuild?.ExitCode,
            testExitCode: testRun.ExitCode,
            artifact,
            affected);
    }

    private static AgentResult BuildChangedBatchResult(
        string header,
        ChangedBatchOutcome outcome,
        int? buildExitCode,
        int? testExitCode,
        string artifact,
        object affected)
    {
        string body = outcome.Summaries.Count == 0
            ? "dotnet run completed."
            : string.Join(" | ", outcome.Summaries);
        return new AgentResult(
            outcome.ExitCode == 0 && !outcome.TimedOut ? "ok" : "error",
            $"{header}\n{body}",
            new
            {
                exitCode = outcome.ExitCode,
                buildExitCode,
                testExitCode,
                lines = outcome.Important,
                timedOut = outcome.TimedOut ? (bool?)true : null,
                pipeForceClosed = outcome.PipeForceClosed ? (bool?)true : null,
                affected,
            },
            Artifact: artifact,
            Degraded: outcome.TimedOut);
    }

    private static bool ProjectHasAssetsFile(Project project) =>
        project.FilePath is not null &&
        File.Exists(Path.Combine(Path.GetDirectoryName(project.FilePath)!, "obj", "project.assets.json"));

    private static TimeSpan RemainingComboTimeout(TimeSpan total, TimeSpan elapsed)
    {
        TimeSpan rem = total - elapsed;
        return rem < TimeSpan.FromMilliseconds(500) ? TimeSpan.FromMilliseconds(500) : rem;
    }

    private static object CreateAffectedPayload(
        ChangedBuildPlan plan,
        IReadOnlyList<string> packages,
        IReadOnlyList<string> testTargets) => new
        {
            changedFiles = plan.ChangedFiles,
            packages,
            testTargets,
            escalated = plan.Escalated,
            reason = plan.Reason,
        };

    private static string? CheckSolutionEscalation(Solution solution, IReadOnlyList<string> fullPaths)
    {
        foreach (string full in fullPaths)
        {
            string name = Path.GetFileName(full);
            if (name.Equals("Directory.Build.props", StringComparison.OrdinalIgnoreCase) ||
                name.Equals("Directory.Build.targets", StringComparison.OrdinalIgnoreCase) ||
                name.Equals("Directory.Packages.props", StringComparison.OrdinalIgnoreCase) ||
                name.Equals("global.json", StringComparison.OrdinalIgnoreCase) ||
                name.EndsWith(".sln", StringComparison.OrdinalIgnoreCase) ||
                name.EndsWith(".slnx", StringComparison.OrdinalIgnoreCase))
            {
                return $"{name} changed";
            }
        }
        return solution.Projects.Any() ? null : "solution has no loaded projects";
    }

    private static (List<Project> Seeds, string? EscalationReason) ResolveSeedProjects(
        Solution solution,
        IReadOnlyList<string> fullPaths)
    {
        var seeds = new List<Project>();
        var seen = new HashSet<ProjectId>();
        foreach (string full in fullPaths)
        {
            List<Document> docs = FindDocumentsIn(solution, full);
            if (docs.Count > 0)
            {
                foreach (Document d in docs)
                {
                    if (seen.Add(d.Project.Id)) seeds.Add(d.Project);
                }
                continue;
            }

            string normalized = NormalizePath(full);
            Project? byCsproj = solution.Projects.FirstOrDefault(p =>
                p.FilePath is not null && NormalizePath(p.FilePath) == normalized);
            if (byCsproj is not null)
            {
                if (seen.Add(byCsproj.Id)) seeds.Add(byCsproj);
                continue;
            }

            if (full.EndsWith(".csproj", StringComparison.OrdinalIgnoreCase))
            {
                return (seeds, $"unloaded project '{Path.GetFileName(full)}' changed");
            }

            Project? owner = FindOwningProjectByDir(solution, full);
            if (owner is not null)
            {
                if (seen.Add(owner.Id)) seeds.Add(owner);
                continue;
            }

            if (full.EndsWith(".props", StringComparison.OrdinalIgnoreCase) ||
                full.EndsWith(".targets", StringComparison.OrdinalIgnoreCase))
            {
                return (seeds, $"shared MSBuild file '{Path.GetFileName(full)}' changed");
            }
        }
        return (seeds, null);
    }

    private static Project? FindOwningProjectByDir(Solution solution, string fullPath)
    {
        string targetNorm = NormalizePath(fullPath);
        Project? best = null;
        int bestLen = -1;
        foreach (Project p in solution.Projects)
        {
            if (p.FilePath is null) continue;
            string? dir = Path.GetDirectoryName(p.FilePath);
            if (string.IsNullOrEmpty(dir)) continue;
            string dirNorm = NormalizePath(dir);
            if (targetNorm == dirNorm ||
                targetNorm.StartsWith(dirNorm + "\\", StringComparison.Ordinal))
            {
                if (dirNorm.Length > bestLen)
                {
                    bestLen = dirNorm.Length;
                    best = p;
                }
            }
        }
        return best;
    }

    private async Task<(bool IsGitRepo, List<string> Files)> QueryGitChangedBuildFilesAsync(
        Solution solution,
        CancellationToken ct)
    {
        var results = new List<string>();
        (int topExit, string topOut, string topErr) = await RunGitCommandAsync(
            SolutionDirectory, "rev-parse --show-toplevel", ct).ConfigureAwait(false);
        if (topExit != 0 || string.IsNullOrWhiteSpace(topOut))
        {
            if (!string.IsNullOrWhiteSpace(topErr))
            {
                await Console.Error.WriteLineAsync($"[build-changed] git rev-parse: {topErr.Trim()}").ConfigureAwait(false);
            }
            return (false, results);
        }

        string gitRoot = Path.GetFullPath(topOut.Trim());
        var relCandidates = new List<string>();
        var untrackedDirs = new List<string>();

        (int stExit, string stOut, string stErr) = await RunGitCommandAsync(
            gitRoot, "-c core.quotepath=false status --porcelain --untracked-files=normal", ct).ConfigureAwait(false);
        if (stExit != 0)
        {
            await Console.Error.WriteLineAsync($"[build-changed] git status exited {stExit}: {stErr.Trim()}").ConfigureAwait(false);
            return (false, results);
        }
        ParsePorcelainBuildEntries(stOut, relCandidates, untrackedDirs);
        if (untrackedDirs.Count > 0)
        {
            await ExpandUntrackedDotnetDirsAsync(gitRoot, untrackedDirs, relCandidates, ct).ConfigureAwait(false);
        }

        (int diffExit, string diffOut, string diffErr) = await RunGitCommandAsync(
            gitRoot, "-c core.quotepath=false diff --name-only HEAD", ct).ConfigureAwait(false);
        if (diffExit == 0)
        {
            foreach (string line in diffOut.Split('\n'))
            {
                string trimmed = line.Trim().TrimEnd('\r').Trim('"');
                if (!string.IsNullOrEmpty(trimmed)) relCandidates.Add(trimmed);
            }
        }
        else if (!string.IsNullOrWhiteSpace(diffErr))
        {
            await Console.Error.WriteLineAsync($"[build-changed] git diff HEAD skipped: {diffErr.Trim()}").ConfigureAwait(false);
        }

        var seen = new HashSet<string>(StringComparer.OrdinalIgnoreCase);
        foreach (string rel in relCandidates)
        {
            if (!IsDotnetBuildRelevantRel(rel)) continue;
            string full = Path.GetFullPath(Path.Combine(gitRoot, rel.Replace('/', Path.DirectorySeparatorChar)));
            if (!IsPathInsideSolutionOrProjects(solution, full) || IsUnderIgnoredBuildDirectory(full)) continue;
            if (seen.Add(full)) results.Add(full);
        }
        return (true, results);
    }

    private static void ParsePorcelainBuildEntries(
        string stdout,
        List<string> outPaths,
        List<string>? untrackedDirs)
    {
        foreach (string rawLine in stdout.Split('\n'))
        {
            string line = rawLine.TrimEnd('\r');
            if (line.Length < 4) continue;
            string xy = line[..2];
            if (xy == "!!") continue;
            string rest = line[3..].Trim();
            int arrow = rest.IndexOf(" -> ", StringComparison.Ordinal);
            if (arrow >= 0)
            {
                string newPath = rest[(arrow + 4)..].Trim().Trim('"');
                if (!string.IsNullOrEmpty(newPath)) outPaths.Add(newPath);
                if (xy.Contains('R', StringComparison.Ordinal))
                {
                    string oldPath = rest[..arrow].Trim().Trim('"');
                    if (!string.IsNullOrEmpty(oldPath)) outPaths.Add(oldPath);
                }
                continue;
            }
            string clean = rest.Trim('"');
            bool isUntrackedDir = xy == "??" && clean.EndsWith('/');
            string trimmed = clean.TrimEnd('/');
            if (string.IsNullOrEmpty(trimmed)) continue;
            if (isUntrackedDir)
            {
                if (untrackedDirs is not null && !HasIgnoredRelSegment(trimmed, includeLeaf: true))
                {
                    untrackedDirs.Add(trimmed);
                }
                continue;
            }
            outPaths.Add(trimmed);
        }
    }

    private static async Task ExpandUntrackedDotnetDirsAsync(
        string gitRoot,
        List<string> dirs,
        List<string> outPaths,
        CancellationToken ct)
    {
        const string excludes =
            "\":(exclude,glob)**/bin/**\" \":(exclude,glob)**/obj/**\" \":(exclude,glob)**/target/**\" " +
            "\":(exclude,glob)**/node_modules/**\" \":(exclude,glob)**/dist/**\" \":(exclude,glob)**/.worktrees/**\" " +
            "\":(exclude)bin\" \":(exclude)obj\" \":(exclude)target\" \":(exclude)node_modules\" \":(exclude)dist\" \":(exclude).worktrees\"";
        foreach (string[] batch in dirs.Chunk(32))
        {
            string quotedDirs = string.Join(" ", batch.Select(d => $"\"{d}\""));
            (int ex, string stdOut, _) = await RunGitCommandAsync(
                gitRoot,
                $"-c core.quotepath=false status --porcelain -uall -- {quotedDirs} {excludes}",
                ct).ConfigureAwait(false);
            if (ex == 0 && !string.IsNullOrEmpty(stdOut))
            {
                ParsePorcelainBuildEntries(stdOut, outPaths, untrackedDirs: null);
            }
        }
    }

    private static bool IsDotnetBuildRelevantRel(string rel) =>
        rel.EndsWith(".cs", StringComparison.OrdinalIgnoreCase) ||
        rel.EndsWith(".csproj", StringComparison.OrdinalIgnoreCase) ||
        rel.EndsWith(".props", StringComparison.OrdinalIgnoreCase) ||
        rel.EndsWith(".targets", StringComparison.OrdinalIgnoreCase) ||
        rel.EndsWith(".sln", StringComparison.OrdinalIgnoreCase) ||
        rel.EndsWith(".slnx", StringComparison.OrdinalIgnoreCase) ||
        string.Equals(Path.GetFileName(rel), "global.json", StringComparison.OrdinalIgnoreCase);

    private bool IsPathInsideSolutionOrProjects(Solution solution, string fullPath)
    {
        if (IsUnderDirectory(SolutionDirectory, fullPath)) return true;
        foreach (Project p in solution.Projects)
        {
            string? dir = p.FilePath is null ? null : Path.GetDirectoryName(p.FilePath);
            if (dir is not null && IsUnderDirectory(dir, fullPath)) return true;
        }
        return false;
    }

    private bool IsUnderIgnoredBuildDirectory(string fullPath)
    {
        string rel = RelativeFromSolutionOrProject(fullPath);
        return !string.IsNullOrEmpty(rel) && HasIgnoredRelSegment(rel, includeLeaf: false);
    }

    private string RelativeFromSolutionOrProject(string fullPath)
    {
        string rel = Relative(fullPath);
        if (!string.IsNullOrEmpty(rel) && !rel.StartsWith("..", StringComparison.Ordinal))
        {
            return rel;
        }
        string normalizedFull = NormalizePath(fullPath);
        foreach (Project p in CurrentSolution.Projects)
        {
            string? dir = p.FilePath is null ? null : Path.GetDirectoryName(p.FilePath);
            if (dir is not null && IsUnderDirectory(dir, normalizedFull))
            {
                return Path.GetRelativePath(NormalizePath(dir), normalizedFull).Replace('\\', '/');
            }
        }
        return string.Empty;
    }

    private static bool HasIgnoredRelSegment(string rel, bool includeLeaf)
    {
        string[] segs = rel.Split('/', StringSplitOptions.RemoveEmptyEntries);
        int limit = includeLeaf ? segs.Length : Math.Max(0, segs.Length - 1);
        for (int i = 0; i < limit; i++)
        {
            string seg = segs[i];
            if (WorkspacePathPolicy.IsIgnoredSegment(seg) ||
                string.Equals(seg, "target", StringComparison.OrdinalIgnoreCase) ||
                string.Equals(seg, "dist", StringComparison.OrdinalIgnoreCase))
            {
                return true;
            }
        }
        return false;
    }

    private static bool IsUnderDirectory(string rootDir, string fullPath)
    {
        string r = NormalizePath(rootDir);
        string p = NormalizePath(fullPath);
        return p == r || p.StartsWith(r + "\\", StringComparison.Ordinal);
    }

    private static async Task<(int ExitCode, string Stdout, string Stderr)> RunGitCommandAsync(
        string workingDirectory,
        string arguments,
        CancellationToken ct)
    {
        var psi = new ProcessStartInfo("git", arguments)
        {
            WorkingDirectory = workingDirectory,
            RedirectStandardOutput = true,
            RedirectStandardError = true,
            RedirectStandardInput = true,
            UseShellExecute = false,
            CreateNoWindow = true,
        };
        using System.Diagnostics.Process? process = System.Diagnostics.Process.Start(psi);
        if (process is null) return (-1, string.Empty, "failed to start git");
        try
        {
            process.StandardInput.Close();
        }
        catch (Exception ex) when (ex is InvalidOperationException or ObjectDisposedException or IOException)
        {
            await Console.Error.WriteLineAsync($"[build-changed] git stdin close skipped: {ex.Message}").ConfigureAwait(false);
        }

        try
        {
            using var timeoutCts = CancellationTokenSource.CreateLinkedTokenSource(ct);
            timeoutCts.CancelAfter(TimeSpan.FromSeconds(2));
            Task<string> stdoutTask = process.StandardOutput.ReadToEndAsync(timeoutCts.Token);
            Task<string> stderrTask = process.StandardError.ReadToEndAsync(timeoutCts.Token);
            await process.WaitForExitAsync(timeoutCts.Token).ConfigureAwait(false);
            return (process.ExitCode, await stdoutTask.ConfigureAwait(false), await stderrTask.ConfigureAwait(false));
        }
#pragma warning disable CA1031 // Bounded best-effort git invocation falls back to non-git/empty change detection cleanly.
        catch (Exception ex)
        {
            try
            {
                if (!process.HasExited)
                {
                    process.Kill(entireProcessTree: true);
                    await BoundedProcessRunner.WaitBrieflyForExitAsync(process).ConfigureAwait(false);
                }
            }
            catch (Exception killEx) when (killEx is InvalidOperationException or System.ComponentModel.Win32Exception or AggregateException or NotSupportedException)
            {
                await Console.Error.WriteLineAsync($"[build-changed] git kill skipped: {killEx.Message}").ConfigureAwait(false);
            }
            return (-1, string.Empty, ex.Message);
        }
#pragma warning restore CA1031
    }
}
