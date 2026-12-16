#pragma warning disable CA1502, CA1506 // Diagnostic enrichment and changed-file discovery for fast verify.
using Semantic.Core.Indexing;

namespace Semantic.Core;

public sealed partial class WorkspaceHost
{
    private const int MaxDiagnosticHints = 6;
    private const int MaxMembersPerDiagnosticHint = 8;

    private static readonly Regex _csNoMemberRegex = new(
        @"'([^']+)' does not contain a definition for '([^']+)'",
        RegexOptions.Compiled | RegexOptions.CultureInvariant);

    private static readonly Regex _csNoOverloadRegex = new(
        @"No overload for method '([^']+)' takes \d+ arguments",
        RegexOptions.Compiled | RegexOptions.CultureInvariant);

    private static readonly Regex _csRequiredParamRegex = new(
        @"required parameter '[^']+' of '([^']+)'",
        RegexOptions.Compiled | RegexOptions.CultureInvariant);

    private static readonly Regex _csMissingSymbolRegex = new(
        @"(?:type or namespace name|The name) '([^']+)' (?:could not be found|does not exist)",
        RegexOptions.Compiled | RegexOptions.CultureInvariant);

    private static string[]? ResolveBatchVerifyTargets(AgentRequest request)
    {
        if (request.Arguments is not JsonElement args || args.ValueKind != JsonValueKind.Object)
            return null;
        if (!args.TryGetProperty("targets", out JsonElement prop) || prop.ValueKind != JsonValueKind.Array)
            return null;
        string[] list = prop.EnumerateArray()
            .Where(e => e.ValueKind == JsonValueKind.String)
            .Select(e => e.GetString()?.Trim())
            .Where(s => !string.IsNullOrWhiteSpace(s))
            .Cast<string>()
            .Distinct(StringComparer.OrdinalIgnoreCase)
            .ToArray();
        return list.Length == 0 ? null : list;
    }

    private async Task<IReadOnlyList<string>> CollectChangedSourceFilesAsync(CancellationToken ct)
    {
        var files = new HashSet<string>(StringComparer.OrdinalIgnoreCase);

        // 1. Fast git status --porcelain for modified/untracked .cs files under SolutionDirectory.
        foreach (string gitFile in await QueryGitModifiedCSharpFilesAsync(ct).ConfigureAwait(false))
            files.Add(gitFile);

        // 2. Compare current solution document stamps on disk so non-git edits are caught too.
        foreach (Document doc in CurrentSolution.Projects.SelectMany(p => p.Documents))
        {
            if (doc.FilePath is null || !File.Exists(doc.FilePath)) continue;
            string full = Path.GetFullPath(doc.FilePath);
            var info = new FileInfo(full);
            if (_knownFileStamps.TryGetValue(full, out var stamp) &&
                (stamp.LastWriteTicks != info.LastWriteTimeUtc.Ticks || stamp.Length != info.Length))
            {
                files.Add(full);
            }
        }

        // 3. Include files changed in recent in-memory epochs (Epoch > 1) when git returned nothing.
        lock (_epochHistoryGate)
        {
            foreach (EpochChange change in _epochHistory)
            {
                if (change.Epoch <= 1) continue;
                foreach (string rel in change.ChangedFiles.Concat(change.AddedFiles))
                {
                    string full = Path.GetFullPath(Path.Combine(SolutionDirectory, rel));
                    if (File.Exists(full)) files.Add(full);
                }
            }
        }

        foreach (string file in files)
            SyncDocumentIfChangedOnDisk(file);

        return files.Order(StringComparer.OrdinalIgnoreCase).ToArray();
    }

    private async Task<List<string>> QueryGitModifiedCSharpFilesAsync(CancellationToken ct)
    {
        var results = new List<string>();
        System.Diagnostics.Process? process = null;
        bool started = false;
        try
        {
            process = new System.Diagnostics.Process
            {
                StartInfo = new ProcessStartInfo("git", "status --porcelain")
                {
                    WorkingDirectory = SolutionDirectory,
                    RedirectStandardOutput = true,
                    RedirectStandardError = true,
                    RedirectStandardInput = true,
                    UseShellExecute = false,
                    CreateNoWindow = true,
                },
            };
            if (!process.Start()) return results;
            started = true;
            try
            {
                process.StandardInput.Close();
            }
            catch (Exception ex) when (ex is InvalidOperationException or ObjectDisposedException or IOException)
            {
                await Console.Error.WriteLineAsync($"[verify] git stdin close skipped: {ex.Message}").ConfigureAwait(false);
            }
            using var timeoutCts = CancellationTokenSource.CreateLinkedTokenSource(ct);
            timeoutCts.CancelAfter(TimeSpan.FromSeconds(2));
            string stdout = await process.StandardOutput.ReadToEndAsync(timeoutCts.Token).ConfigureAwait(false);
            await process.WaitForExitAsync(timeoutCts.Token).ConfigureAwait(false);
            if (process.ExitCode != 0) return results;

            foreach (string rawLine in stdout.Split('\n'))
            {
                string line = rawLine.TrimEnd('\r');
                if (line.Length < 4) continue;
                string rel = line[3..].Trim();
                int arrow = rel.IndexOf(" -> ", StringComparison.Ordinal);
                if (arrow >= 0) rel = rel[(arrow + 4)..].Trim();
                rel = rel.Trim('"');
                if (!rel.EndsWith(".cs", StringComparison.OrdinalIgnoreCase)) continue;
                string full = Path.GetFullPath(Path.Combine(SolutionDirectory, rel));
                if (File.Exists(full)) results.Add(full);
            }
        }
#pragma warning disable CA1031 // Best-effort git detection falls back to file-stamp / epoch history cleanly.
        catch (Exception ex)
        {
            if (started && process is not null)
            {
                try
                {
                    if (!process.HasExited)
                    {
                        await Console.Error.WriteLineAsync($"[verify] killing timed-out/failed git status process tree: {ex.Message}").ConfigureAwait(false);
                        process.Kill(entireProcessTree: true);
                        await Semantic.Core.Process.BoundedProcessRunner.WaitBrieflyForExitAsync(process).ConfigureAwait(false);
                    }
                }
                catch (Exception killEx) when (killEx is InvalidOperationException or System.ComponentModel.Win32Exception or AggregateException or NotSupportedException)
                {
                    await Console.Error.WriteLineAsync($"[verify] git status tree kill skipped: {killEx.Message}").ConfigureAwait(false);
                }
            }
            await Console.Error.WriteLineAsync($"[verify] git status skipped: {ex.Message}").ConfigureAwait(false);
        }
#pragma warning restore CA1031
        finally
        {
            process?.Dispose();
        }
        return results;
    }

    private async Task<DiagnosticReport> ComputeFilesDiagnosticsReportAsync(
        IReadOnlyList<string> filePaths, string? severity, string? code, string level, CancellationToken ct)
    {
        if (filePaths.Count == 0)
            return new DiagnosticReport(_noDiagnostics, 0);

        DiagnosticSeverity? requestedSeverity = ParseSeverity(severity);
        if (severity is not null && requestedSeverity is null)
            return new DiagnosticReport([$"Invalid diagnostic severity '{severity}'."], 0);

        bool syntaxOnly = level == "syntax";
        bool runAnalyzers = level == "analyzers";

        var docs = new List<Document>();
        var seenDocIds = new HashSet<DocumentId>();
        foreach (string path in filePaths)
        {
            SyncDocumentIfChangedOnDisk(path);
            foreach (Document doc in FindDocuments(path))
            {
                if (seenDocIds.Add(doc.Id))
                    docs.Add(doc);
            }
        }
        if (docs.Count == 0)
            return new DiagnosticReport(_noDiagnostics, 0);

        DiagnosticReport[] reports = await Task.WhenAll(docs.Select(doc =>
            ComputeSingleFileDiagnosticsAsync(doc, requestedSeverity, code, syntaxOnly, runAnalyzers, ct)))
            .ConfigureAwait(false);

        List<string> merged = reports
            .SelectMany(r => r.Items)
            .Where(item => !string.Equals(item, _noDiagnostics[0], StringComparison.Ordinal))
            .Distinct(StringComparer.Ordinal)
            .Order(StringComparer.Ordinal)
            .ToList();
        int suppressed = reports.Sum(r => r.Suppressed);
        return new DiagnosticReport(merged.Count == 0 ? _noDiagnostics : merged, suppressed);
    }

    private async Task<IReadOnlyList<string>> EnrichDiagnosticsAsync(
        IReadOnlyList<string> diagnostics, CancellationToken ct)
    {
        if (diagnostics.Count == 0 || (diagnostics.Count == 1 && diagnostics[0] == _noDiagnostics[0]))
            return Array.Empty<string>();

        List<string> errorLines = diagnostics
            .Where(d => d.StartsWith("E ", StringComparison.Ordinal))
            .Take(20)
            .ToList();
        if (errorLines.Count == 0)
            return Array.Empty<string>();

        IndexSnapshot snapshot = await GetIndexSnapshotAsync(ct).ConfigureAwait(false);
        var hints = new List<string>();
        var seenKeys = new HashSet<string>(StringComparer.OrdinalIgnoreCase);

        foreach (string line in errorLines)
        {
            if (hints.Count >= MaxDiagnosticHints) break;

            Match noMember = _csNoMemberRegex.Match(line);
            if (noMember.Success)
            {
                string typeShort = ShortTypeDisplay(noMember.Groups[1].Value);
                string missing = noMember.Groups[2].Value;
                if (seenKeys.Add($"member:{typeShort}:{missing}") &&
                    TryBuildTypeMembersHint(snapshot, typeShort, missing) is { } hint)
                {
                    hints.Add(hint);
                }
                continue;
            }

            Match noOverload = _csNoOverloadRegex.Match(line);
            if (noOverload.Success)
            {
                string methodName = noOverload.Groups[1].Value;
                if (seenKeys.Add($"overload:{methodName}") &&
                    TryBuildMethodSignaturesHint(snapshot, methodName) is { } hint)
                {
                    hints.Add(hint);
                }
                continue;
            }

            Match reqParam = _csRequiredParamRegex.Match(line);
            if (reqParam.Success)
            {
                string symbolHead = reqParam.Groups[1].Value.Split('(')[0];
                string methodName = symbolHead[(symbolHead.LastIndexOf('.') + 1)..];
                if (seenKeys.Add($"req:{methodName}") &&
                    TryBuildMethodSignaturesHint(snapshot, methodName) is { } hint)
                {
                    hints.Add(hint);
                }
                continue;
            }

            Match missingSym = _csMissingSymbolRegex.Match(line);
            if (missingSym.Success)
            {
                string name = missingSym.Groups[1].Value;
                if (seenKeys.Add($"missing:{name}") &&
                    TryBuildSimilarSymbolsHint(snapshot, name) is { } hint)
                {
                    hints.Add(hint);
                }
            }
        }

        return hints;
    }

    private static string? TryBuildTypeMembersHint(IndexSnapshot snapshot, string typeShort, string missingMember)
    {
        List<SymbolRecord> members = snapshot.AllSymbols
            .Where(s => s.Kind != nameof(SymbolKind.NamedType) &&
                string.Equals(s.ContainingTypeName, typeShort, StringComparison.OrdinalIgnoreCase))
            .OrderBy(s => RankMemberSimilarity(s.Name, missingMember))
            .ThenBy(s => s.Name, StringComparer.OrdinalIgnoreCase)
            .DistinctBy(s => s.DocId)
            .Take(MaxMembersPerDiagnosticHint)
            .ToList();
        if (members.Count == 0) return null;
        string joined = string.Join(" | ", members.Select(FormatCompactSymbolSignature));
        return $"{typeShort} members: {joined}";
    }

    private static string? TryBuildMethodSignaturesHint(IndexSnapshot snapshot, string methodName)
    {
        string[] sigs = snapshot.AllSymbols
            .Where(s => s.Kind == nameof(SymbolKind.Method) &&
                string.Equals(s.Name, methodName, StringComparison.OrdinalIgnoreCase))
            .DistinctBy(s => s.DocId)
            .Take(5)
            .Select(s => $"{FormatCompactSymbolSignature(s)} ({s.File}:{s.StartLine})")
            .ToArray();
        return sigs.Length == 0 ? null : $"'{methodName}' overloads: {string.Join(" | ", sigs)}";
    }

    private static string? TryBuildSimilarSymbolsHint(IndexSnapshot snapshot, string missingName)
    {
        if (missingName.Length < 2) return null;
        string prefix = missingName.Length >= 4 ? missingName[..4] : missingName;
        string[] matches = snapshot.AllSymbols
            .Where(s => string.Equals(s.Name, missingName, StringComparison.OrdinalIgnoreCase) ||
                s.Name.Contains(missingName, StringComparison.OrdinalIgnoreCase) ||
                missingName.Contains(s.Name, StringComparison.OrdinalIgnoreCase) ||
                s.Name.StartsWith(prefix, StringComparison.OrdinalIgnoreCase))
            .OrderBy(s => RankMemberSimilarity(s.Name, missingName))
            .ThenBy(s => s.Name, StringComparer.OrdinalIgnoreCase)
            .DistinctBy(s => s.DocId)
            .Take(4)
            .Select(s => $"{FormatCompactSymbolSignature(s)} ({s.File}:{s.StartLine})")
            .ToArray();
        return matches.Length == 0 ? null : $"'{missingName}' candidates: {string.Join(" | ", matches)}";
    }

    private static int RankMemberSimilarity(string candidate, string target)
    {
        if (string.Equals(candidate, target, StringComparison.OrdinalIgnoreCase)) return 0;
        if (candidate.Contains(target, StringComparison.OrdinalIgnoreCase) ||
            target.Contains(candidate, StringComparison.OrdinalIgnoreCase)) return 1;
        int common = 0;
        int max = Math.Min(candidate.Length, target.Length);
        while (common < max && char.ToLowerInvariant(candidate[common]) == char.ToLowerInvariant(target[common]))
            common++;
        return common >= 3 ? 2 : 3;
    }
}
