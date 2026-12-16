#pragma warning disable CA1502, CA1505, CA1506 // The compact facade routes the eight tool operations to specialized host facets.
using Semantic.Core.Indexing;
using Semantic.Core.Operations;

namespace Semantic.Core;

public sealed partial class WorkspaceHost
{
    private static readonly string[] _cleanupCapabilities =
        ["format", "imports", "safe", "full", "auto_import", "code-actions", "analyzer-fix:<diagnostic-id>"];
    private static readonly string[] _readCapabilities =
        ["outline", "skeleton", "body", "range", "signature", "references", "members", "callers", "callees",
         "path", "impact", "closure", "dependencies", "implementations", "hierarchy", "related_tests", "diagnostics"];
    private static readonly string[] _verifyCapabilities =
        ["syntax", "semantic", "analyzers", "affected"];
    private static readonly string[] _buildCapabilities =
        ["restore", "build", "rebuild", "test", "build_test", "affected", "start", "status", "cancel"];

    private static readonly IReadOnlySet<string> _readableExtensions = Text.TextQuery.SearchableExtensions;
    private const int _maxPhysicalReadBytes = Text.TextQuery.MaxFileBytes;

    /// <summary>Handles workspace status, projects, configurations, tree, changes, reload, warnings, and capabilities.</summary>
    /// <param name="request">Agent request.</param>
    /// <param name="ct">Cancellation token.</param>
    public async Task<AgentResult> WorkspaceAsync(AgentRequest request, CancellationToken ct = default)
    {
        FlushPendingDiskChanges();
        string action = request.Action?.ToLowerInvariant() ?? "status";
        if (action == "status")
        {
            string statusSummary = Degraded ? DegradedMessage() : "Workspace is warm.";
            return Ok(statusSummary, new
            {
                solution = SolutionPath,
                configuration = Configuration,
                projects = CurrentSolution.ProjectIds.Count,
                loadSeconds = LoadSeconds,
                loadWarnings = LoadWarnings.Count,
                unresolvedProjects = UnresolvedProjects,
                epoch = SolutionEpoch,
                indexesWarm = IndexesWarm,
                indexCacheHits = _indexStore.CacheHits,
                indexCacheMisses = _indexStore.CacheMisses,
                manifest = Manifest.Path,
                degraded = Degraded,
                degradedReasons = DegradedReasons(),
                autoRestore = AutoRestore,
            });
        }

        if (action == "projects")
        {
            return Ok("Projects in the active solution.", CurrentSolution.Projects.Select(p => new
            {
                p.Name,
                path = Relative(p.FilePath),
                documents = p.DocumentIds.Count,
                references = p.ProjectReferences.Count(),
            }).ToList());
        }

        if (action == "configurations")
            return Ok("Detected solution configurations.", DetectConfigurations());

        if (action == "tree")
            return Ok("Compact project tree.", BuildTree(request.Target, Math.Clamp(request.Depth ?? 3, 1, 8)));

        if (action == "changes")
        {
            long? since = long.TryParse(request.Target, out long targetEpoch) ? targetEpoch :
                ArgumentLong(request.Arguments, "since");
            return Ok("Workspace changes.", ChangesSince(since));
        }

        if (action is "reload" or "switch_configuration")
        {
            await ReloadSolutionAsync(request.Configuration ?? request.Target, ct).ConfigureAwait(false);
            return Ok("Solution reloaded atomically.", new
            {
                configuration = Configuration,
                projects = CurrentSolution.ProjectIds.Count,
                epoch = SolutionEpoch,
                degraded = Degraded,
                autoRestore = AutoRestore,
            });
        }

        if (action == "warnings")
        {
            return Ok("Workspace load warnings.", new
            {
                workspace = LoadWarnings,
                manifest = Manifest.Path,
            });
        }

        if (action == "capabilities")
        {
            return Ok("Available operations behind the compact tool facade.", new
            {
                refactor = RefactorOperations.AgentCatalog.Select(item => item.Name).ToArray(),
                refactorDetails = RefactorOperations.Registry.Select(item => new
                {
                    name = item.Name,
                    summary = item.Summary,
                    requiredArguments = item.RequiredArguments,
                    maturity = item.Maturity,
                }).ToArray(),
                cleanup = _cleanupCapabilities,
                read = _readCapabilities,
                verify = _verifyCapabilities,
                build = _buildCapabilities,
                docRoots = Manifest.DocRoots ?? Array.Empty<string>(),
            });
        }

        return AgentResult.Error($"Unknown workspace action '{action}'.", "Use workspace(action='capabilities').");
    }

    /// <summary>Handles structured symbol, file, text, and regex searches.</summary>
    /// <param name="request">Agent request.</param>
    /// <param name="ct">Cancellation token.</param>
    public async Task<AgentResult> SearchAsync(AgentRequest request, CancellationToken ct = default)
    {
        FlushPendingDiskChanges();
        string query = request.Query ?? request.Target ?? string.Empty;
        string kind = request.Kind?.ToLowerInvariant() ?? "symbol";
        if (string.IsNullOrWhiteSpace(query) && kind == "symbol" &&
            request.Arguments is { ValueKind: JsonValueKind.Object } filters &&
            filters.EnumerateObject().Any())
        {
            query = "*";
        }
        if (string.IsNullOrWhiteSpace(query))
            return AgentResult.Error("query is required.");
        int limit = Math.Clamp(request.Limit ?? 30, 1, 2000);
        int offset = Math.Max(request.Offset ?? 0, 0);

        if (kind == "file")
        {
            List<string> files = CurrentSolution.Projects.SelectMany(p => p.Documents)
                .Where(d => d.FilePath is not null && !DocumentIndexStore.IsBuildOutputPath(d.FilePath) &&
                    Relative(d.FilePath).Contains(query, StringComparison.OrdinalIgnoreCase))
                .Select(d => Relative(d.FilePath)).Distinct(StringComparer.OrdinalIgnoreCase).ToList();
            ResultPage<string> page = ResultPage<string>.Create(files, offset, limit);
            return Ok($"Found {page.Returned} of {page.Total} files.", page);
        }

        if (kind is "text" or "regex")
        {
            (ResultPage<object>? textPage, string? textError, bool grouped) =
                await SearchTextAsync(query, kind, request.Arguments, offset, limit, ct).ConfigureAwait(false);
            if (textError is not null) return AgentResult.Error(textError);
            return Ok($"Found {textPage!.Returned} of {textPage.Total} {(grouped ? "file(s) with matches" : "matches")}.", textPage);
        }

        (ResultPage<SymbolHit>? symbolPage, string? symbolError) =
            await SearchSymbolsAsync(query, request.Arguments, offset, limit, ct).ConfigureAwait(false);
        if (symbolError is not null) return AgentResult.Error(symbolError);
        return Ok($"Found {symbolPage!.Returned} of {symbolPage.Total} symbols.", symbolPage);
    }

    /// <summary>Reads symbols, files, graph views, and diagnostics.</summary>
    /// <param name="request">Agent request.</param>
    /// <param name="ct">Cancellation token.</param>
    public async Task<AgentResult> ReadAsync(AgentRequest request, CancellationToken ct = default)
    {
        FlushPendingDiskChanges();
        if (string.IsNullOrWhiteSpace(request.Target)) return AgentResult.Error("target is required.");
        request = await ResolveFileLineSymbolAsync(NormalizeLineRange(request), ct).ConfigureAwait(false);
        string target = ExpandHandle(request.Target!);
        string view = request.View?.ToLowerInvariant() ?? "auto";
        int limit = Math.Clamp(request.Limit ?? 100, 1, 2000);

        if (target.StartsWith("N:", StringComparison.Ordinal) && target.Length > 2 && target[2] is not ('\\' or '/'))
            return await ReadNamespaceAsync(target, view, request.Offset ?? 0, limit, request.Budget, ct).ConfigureAwait(false);

        if (IsSymbolDocId(target))
            return await ReadSymbolViewAsync(request, target, view, limit, ct).ConfigureAwait(false);

        if (TrySplitFileSymbolTarget(target, out string filePart, out string symPart))
        {
            string? inFileDocId = await ResolveSymbolInFileAsync(filePart, symPart, ct).ConfigureAwait(false);
            if (inFileDocId is not null)
                return await ReadSymbolViewAsync(request, inFileDocId, view, limit, ct).ConfigureAwait(false);
            return AgentResult.Error($"Symbol '{symPart}' not found in '{filePart}'.");
        }

        if (view == "diagnostics")
        {
            DiagnosticReport report = await GetDiagnosticsReportAsync("file", target,
                Arg(request.Arguments ?? default, "severity"), Arg(request.Arguments ?? default, "code"),
                level: "semantic", ct).ConfigureAwait(false);
            if (report.Items.Count == 1 && report.Items[0].StartsWith("Invalid diagnostic severity", StringComparison.Ordinal))
                return new AgentResult("error", report.Items[0], Degraded: Degraded);
            ResultPage<string> page = Limit(ResultPage<string>.Create(report.Items,
                Math.Max(0, request.Offset ?? 0), limit), request.Budget);
            AgentResult result = Ok("File diagnostics.", new { diagnostics = page, suppressed = report.Suppressed });
            if (page.Truncated && page.NextOffset is int nextOffset)
                return result.WithNext($"read {QuoteCliArgument(target)} diagnostics --offset {nextOffset} --limit {limit}");
            if (page.Total == 1 && page.Items.Count == 1 && page.Items[0] == "No errors or warnings.")
                return result.WithNext("verify diagnostics");
            return result;
        }
        if (view == "dependencies")
            return Ok("File dependencies.", Limit(await FileDependenciesAsync(target, request.Offset ?? 0, limit, ct).ConfigureAwait(false), request.Budget));

        SyncDocumentIfChangedOnDisk(target);
        Document? document = FindDocument(target);
        if (document is null)
        {
            AgentResult? physical = await ReadPhysicalFileAsync(request, target, ct).ConfigureAwait(false);
            if (physical is not null) return physical;

            string? symbolHit = await FindSymbolByNameOrFqnAsync(target, ct).ConfigureAwait(false);
            if (symbolHit is not null)
                return await ReadAsync(request with { Target = symbolHit }, ct).ConfigureAwait(false);

            return AgentResult.Error($"File or symbol not found: '{request.Target}'.");
        }

        return await ReadDocumentViewAsync(request, document, target, view, ct).ConfigureAwait(false);
    }

    private static bool IsSymbolDocId(string target) =>
        target.StartsWith("T:", StringComparison.Ordinal) || target.StartsWith("M:", StringComparison.Ordinal) ||
        target.StartsWith("P:", StringComparison.Ordinal) || target.StartsWith("F:", StringComparison.Ordinal) ||
        target.StartsWith("E:", StringComparison.Ordinal);

    private async Task<AgentResult> ReadSymbolViewAsync(AgentRequest request, string target, string view, int limit,
        CancellationToken ct)
    {
        ReadIncludeOptions include = ReadIncludeOptions.Parse(request);
        if (view == "references")
        {
            ResultPage<ReferenceHit> references = await FindReferencesAsync(target, request.Offset ?? 0, limit, ct).ConfigureAwait(false);
            if (include.Mode != ReadIncludeMode.None)
            {
                references = await EnrichReferencesAsync(references, include, ct).ConfigureAwait(false);
                return Ok(references.Total == 0 ? EmptyGraphSummary(view) : "Semantic references.", references);
            }
            return Ok(references.Total == 0 ? EmptyGraphSummary(view) : "Semantic references.", Limit(references, request.Budget));
        }
        if (view == "members")
            return Ok("Type members.", Limit(await MembersAsync(target, request.Offset ?? 0, limit, ct).ConfigureAwait(false), request.Budget));
        if (view == "outline")
        {
            AgentResult? typeOutline = await TryReadTypeOutlineAsync(target, request.Offset ?? 0, limit, request.Budget, ct).ConfigureAwait(false);
            if (typeOutline is not null) return typeOutline;
        }
        if (view == "path")
            return Ok("Call path.", Limit(await CallPathAsync(target, Arg(request.Arguments ?? default, "to"),
                request.Offset ?? 0, limit, ct).ConfigureAwait(false), request.Budget));
        if (view == "closure")
        {
            (ResultPage<object> closure, int methods) = await FeatureClosureAsync(target, request.Offset ?? 0, limit, ct).ConfigureAwait(false);
            return Ok($"Feature closure: {methods} methods in {closure.Total} files.", Limit(closure, request.Budget));
        }
        if (view == "impact")
            return Ok("Symbol impact.", Limit(await ImpactAsync(target,
                ArgumentInt(request.Arguments, "depth") ?? request.Depth ?? 1, request.Offset ?? 0, limit, ct).ConfigureAwait(false), request.Budget));
        if (view is "callers" or "implementations" or "hierarchy" or "callees" or "related_tests")
        {
            int depth = ArgumentInt(request.Arguments, "depth") ?? request.Depth ?? 1;
            ResultPage<object> related = await RelatedSymbolsAsync(target, view, request.Offset ?? 0, limit, depth, ct).ConfigureAwait(false);
            if (include.Mode != ReadIncludeMode.None)
            {
                related = await EnrichRelatedPageAsync(related, include, ct).ConfigureAwait(false);
                return Ok(related.Total == 0 ? EmptyGraphSummary(view) : $"Semantic {view}.", related);
            }
            return Ok(related.Total == 0 ? EmptyGraphSummary(view) : $"Semantic {view}.", Limit(related, request.Budget));
        }
        SymbolDetail? detail = await GetSymbolAsync(target, view is "body" or "auto" or "skeleton", ct).ConfigureAwait(false);
        if (detail is null) return AgentResult.Error($"Symbol not found: {request.Target}");
        if (request.SinceVersion == detail.Version)
            return new AgentResult("unchanged", "Symbol has not changed.",
                Version: new VersionStamp(SolutionEpoch, Symbol: detail.Version), Degraded: Degraded);
        return new AgentResult("ok", "Symbol detail.", Limit(detail, request.Budget),
            new VersionStamp(SolutionEpoch, Symbol: detail.Version), Degraded: Degraded);
    }

    private async Task<AgentResult> ReadDocumentViewAsync(AgentRequest request, Document document, string target,
        string view, CancellationToken ct)
    {
        SourceText documentText = await document.GetTextAsync(ct).ConfigureAwait(false);
        string documentVersion = ShortHash(documentText.ToString());
        if (request.SinceVersion == documentVersion)
            return new AgentResult("unchanged", "File has not changed.",
                Version: new VersionStamp(SolutionEpoch, Document: documentVersion), Degraded: Degraded);

        (int? parsedStart, int? parsedEnd) = ParseLineRange(request.View);
        if (view == "range" || parsedStart is not null)
        {
            int? startLine = parsedStart ?? ArgumentInt(request.Arguments, "startLine");
            int? endLine = parsedEnd ?? ArgumentInt(request.Arguments, "endLine");
            if (startLine is null || endLine is null || startLine < 1 || endLine < startLine)
                return AgentResult.Error("read(view='range') requires valid arguments.startLine and arguments.endLine (1-based), or a range format like '1-50' or '10:30'.");
            string[] lines = documentText.ToString().Replace("\r\n", "\n", StringComparison.Ordinal)
                .Replace('\r', '\n').Split('\n');
            if (lines.Length > 1 && lines[^1].Length == 0) lines = lines[..^1];
            if (lines.Length == 0) lines = [""];
            int actualStart = Math.Min(startLine.Value, lines.Length);
            int requestedEnd = Math.Min(endLine.Value, lines.Length);
            int maxChars = request.Budget ?? 8500;
            var sb = new StringBuilder();
            int actualEnd = requestedEnd;
            bool truncated = false;
            for (int ln = actualStart; ln <= requestedEnd; ln++)
            {
                string lineStr = lines[ln - 1];
                if (maxChars > 0 && sb.Length > 0 && sb.Length + lineStr.Length + 1 > maxChars)
                {
                    actualEnd = ln - 1;
                    truncated = true;
                    break;
                }
                if (sb.Length > 0) sb.Append('\n');
                sb.Append(lineStr);
            }
            var range = new
            {
                path = Relative(document.FilePath),
                version = documentVersion,
                startLine = actualStart,
                endLine = actualEnd,
                totalLines = lines.Length,
                content = sb.ToString(),
                truncated,
                nextStartLine = truncated && actualEnd < requestedEnd ? actualEnd + 1 : (int?)null,
            };
            return new AgentResult("ok", "File range.", range,
                new VersionStamp(SolutionEpoch, Document: documentVersion), Degraded: Degraded);
        }

        if (view is "body" or "content")
        {
            return new AgentResult("ok", "File content.", new
            {
                path = Relative(document.FilePath),
                version = documentVersion,
                totalLines = documentText.Lines.Count,
                content = documentText.ToString(),
            }, new VersionStamp(SolutionEpoch, Document: documentVersion), Degraded: Degraded);
        }

        if (view == "skeleton")
        {
            string skeleton = await SkeletonGenerator.GenerateSkeletonAsync(document, ct).ConfigureAwait(false);
            return new AgentResult("ok", "File skeleton.", new
            {
                path = Relative(document.FilePath),
                version = documentVersion,
                skeleton,
            }, new VersionStamp(SolutionEpoch, Document: documentVersion), Degraded: Degraded);
        }

        if (view is not (null or "" or "outline" or "auto"))
        {
            return AgentResult.Error($"read(view='{view}') needs a symbol, but '{request.Target}' is a file. A file supports " +
                "outline, body, range, skeleton, diagnostics and dependencies; take a handle from its outline for symbol views.");
        }

        IReadOnlyList<SymbolOutlineEntry> outline = await OutlineAsync(target, ct).ConfigureAwait(false);
        var mapped = outline.Select(e => new
        {
            handle = Handle(e.Id),
            e.Id,
            e.Kind,
            e.Signature,
            e.StartLine,
            e.EndLine,
        }).ToList();
        return new AgentResult("ok", "File outline.", Limit(mapped, request.Budget),
            new VersionStamp(SolutionEpoch, Document: documentVersion), Degraded: Degraded);
    }

    private static bool TrySplitFileSymbolTarget(string target, out string filePart, out string symbolPart)
    {
        int cut = target.IndexOf("::", StringComparison.Ordinal);
        if (cut > 0 && cut + 2 < target.Length)
        {
            string left = target[..cut].Trim();
            string right = target[(cut + 2)..].Trim();
            if (left.EndsWith(".cs", StringComparison.OrdinalIgnoreCase) && right.Length > 0)
            {
                filePart = left;
                symbolPart = right;
                return true;
            }
        }
        filePart = string.Empty;
        symbolPart = string.Empty;
        return false;
    }

    private async Task<string?> ResolveSymbolInFileAsync(string filePart, string symbolPart, CancellationToken ct)
    {
        SyncDocumentIfChangedOnDisk(filePart);
        Document? doc = FindDocument(filePart);
        if (doc?.FilePath is null) return null;
        string relPath = Relative(doc.FilePath).Replace('\\', '/');
        IndexSnapshot snapshot = await GetIndexSnapshotAsync(ct).ConfigureAwait(false);
        string queryNoParams = symbolPart.Split('(')[0].Trim();
        SymbolRecord? best = null;
        int bestRank = 0;
        foreach (SymbolRecord record in snapshot.AllSymbols)
        {
            if (!string.Equals(record.File.Replace('\\', '/'), relPath, StringComparison.OrdinalIgnoreCase))
                continue;
            int rank = MatchQualifiedSymbolRank(record, queryNoParams);
            if (rank > bestRank)
            {
                bestRank = rank;
                best = record;
            }
        }
        return best?.DocId;
    }

    private static int MatchQualifiedSymbolRank(SymbolRecord record, string query)
    {
        string displayNoParams = record.DisplayName.Split('(')[0];
        if (string.Equals(record.DocId, query, StringComparison.OrdinalIgnoreCase) ||
            string.Equals(displayNoParams, query, StringComparison.OrdinalIgnoreCase))
            return 4;
        string qualified = string.IsNullOrEmpty(record.ContainingTypeName)
            ? record.Name
            : $"{record.ContainingTypeName}.{record.Name}";
        if (string.Equals(qualified, query, StringComparison.OrdinalIgnoreCase))
            return 3;
        if (string.Equals(record.Name, query, StringComparison.OrdinalIgnoreCase))
            return 2;
        if (displayNoParams.EndsWith("." + query, StringComparison.OrdinalIgnoreCase))
            return 2;
        return 0;
    }

    private async Task<string?> FindSymbolByNameOrFqnAsync(string query, CancellationToken ct)
    {
        if (string.IsNullOrWhiteSpace(query)) return null;
        string clean = query.Split('(')[0].Trim();
        (ResultPage<SymbolHit>? page, _) = await SearchSymbolsAsync(clean, null, 0, 20, ct).ConfigureAwait(false);
        if (page is not null && page.Items.Count > 0)
        {
            SymbolHit? exact = page.Items.FirstOrDefault(item =>
            {
                string nameNoParams = item.Name.Split('(')[0];
                return string.Equals(item.Id, clean, StringComparison.OrdinalIgnoreCase) ||
                    string.Equals(nameNoParams, clean, StringComparison.OrdinalIgnoreCase) ||
                    nameNoParams.EndsWith("." + clean, StringComparison.OrdinalIgnoreCase);
            });
            return exact?.Id ?? page.Items[0].Id;
        }
        return null;
    }

    private async Task<AgentResult?> ReadPhysicalFileAsync(AgentRequest request, string target, CancellationToken ct)
    {
        string solutionRoot = Path.GetFullPath(Path.GetDirectoryName(SolutionPath)!);
        string fullPath;
        try
        {
            fullPath = Path.GetFullPath(Path.IsPathRooted(target) ? target : Path.Combine(solutionRoot, target));
        }
        catch (ArgumentException)
        {
            return null;
        }

        string rootPrefix = Path.TrimEndingDirectorySeparator(solutionRoot) + Path.DirectorySeparatorChar;
        if (!fullPath.StartsWith(rootPrefix, StringComparison.OrdinalIgnoreCase))
            return AgentResult.Error($"Path escapes the solution root: {request.Target}");

        if (!File.Exists(fullPath)) return null;

        string extension = Path.GetExtension(fullPath);
        if (!_readableExtensions.Contains(extension))
            return AgentResult.Error($"File extension '{(extension.Length == 0 ? "<none>" : extension)}' is not readable.");

        var file = new FileInfo(fullPath);
        if (file.Length > _maxPhysicalReadBytes)
            return AgentResult.Error($"File '{request.Target}' is too large to read (maximum is 2 MB).");

        try
        {
            int probeLength = (int)Math.Min(file.Length, 8192);
            await using var stream = new FileStream(fullPath, FileMode.Open, FileAccess.Read, FileShare.ReadWrite,
                bufferSize: 8192, useAsync: true);
            byte[] bytes = new byte[probeLength];
            int read = 0;
            while (read < bytes.Length)
            {
                int count = await stream.ReadAsync(bytes.AsMemory(read, bytes.Length - read), ct).ConfigureAwait(false);
                if (count == 0) break;
                read += count;
            }
            if (bytes.AsSpan(0, read).IndexOf((byte)0) >= 0)
                return AgentResult.Error($"File '{request.Target}' is binary and cannot be read as text.");
        }
        catch (Exception ex) when (ex is IOException or UnauthorizedAccessException)
        {
            return AgentResult.Error($"Could not read '{request.Target}': {ex.Message}");
        }

        string text;
        try { text = await File.ReadAllTextAsync(fullPath, ct).ConfigureAwait(false); }
        catch (Exception ex) when (ex is IOException or UnauthorizedAccessException)
        {
            return AgentResult.Error($"Could not read '{request.Target}': {ex.Message}");
        }

        string version = ShortHash(text);
        if (request.SinceVersion == version)
            return new AgentResult("unchanged", "File has not changed.",
                Version: new VersionStamp(SolutionEpoch, Document: version), Degraded: Degraded);

        string relative = Path.GetRelativePath(solutionRoot, fullPath).Replace('\\', '/');
        string[] lines = text.Replace("\r\n", "\n", StringComparison.Ordinal).Replace('\r', '\n').Split('\n');
        if (lines.Length > 1 && lines[^1].Length == 0) lines = lines[..^1];
        if (lines.Length == 0) lines = [""];
        (int? parsedStart, int? parsedEnd) = ParseLineRange(request.View);
        int? startLine = parsedStart ?? ArgumentInt(request.Arguments, "startLine");
        int? endLine = parsedEnd ?? ArgumentInt(request.Arguments, "endLine");
        if (request.View?.Equals("range", StringComparison.OrdinalIgnoreCase) == true || parsedStart is not null)
        {
            if (startLine is null || endLine is null || startLine < 1 || endLine < startLine)
                return AgentResult.Error("read(view='range') requires valid arguments.startLine and arguments.endLine (1-based).");
            int actualStart = Math.Min(startLine.Value, lines.Length);
            int actualEnd = Math.Min(endLine.Value, lines.Length);
            var range = new
            {
                path = relative,
                version,
                startLine = actualStart,
                endLine = actualEnd,
                totalLines = lines.Length,
                content = string.Join('\n', lines[(actualStart - 1)..actualEnd]),
            };
            return new AgentResult("ok", "File range.", range,
                new VersionStamp(SolutionEpoch, Document: version), Degraded: Degraded);
        }

        return new AgentResult("ok", "File content.", new
        {
            path = relative,
            version,
            totalLines = lines.Length,
            content = text,
        }, new VersionStamp(SolutionEpoch, Document: version), Degraded: Degraded);
    }

    private static int? ArgumentInt(JsonElement? arguments, string name)
    {
        if (arguments is not JsonElement value || value.ValueKind != JsonValueKind.Object ||
            !value.TryGetProperty(name, out JsonElement property)) return null;
        if (property.ValueKind == JsonValueKind.Number && property.TryGetInt32(out int number)) return number;
        return property.ValueKind == JsonValueKind.String && int.TryParse(property.GetString(),
            System.Globalization.NumberStyles.Integer, System.Globalization.CultureInfo.InvariantCulture, out int parsed) ? parsed : null;
    }

    private static long? ArgumentLong(JsonElement? arguments, string name)
    {
        if (arguments is not JsonElement value || value.ValueKind != JsonValueKind.Object ||
            !value.TryGetProperty(name, out JsonElement property) || property.ValueKind != JsonValueKind.Number ||
            !property.TryGetInt64(out long number)) return null;
        return number;
    }

    /// <summary>Builds bounded semantic context for a task.</summary>
    /// <param name="request">Agent request.</param>
    /// <param name="ct">Cancellation token.</param>
    public async Task<AgentResult> ContextAsync(AgentRequest request, CancellationToken ct = default)
    {
        FlushPendingDiskChanges();
        string? task = request.Query ?? request.Target;
        if (string.IsNullOrWhiteSpace(task)) return AgentResult.Error("task is required.");
        TaskTerms terms = ExtractTaskTerms(task);
        int take = Math.Clamp((request.Budget ?? 2400) / 120, 5, 25);
        (List<(SymbolRecord Record, int Score)> ranked, IndexSnapshot snapshot) =
            await RankTaskSymbolsAsync(terms, take, ct).ConfigureAwait(false);
        var hits = new List<SymbolHit>();
        foreach ((SymbolRecord record, _) in ranked)
        {
            Handle(record.DocId);
            hits.Add(new SymbolHit(record.Handle, record.DocId, record.Kind, record.DisplayName,
                record.File, record.StartLine, snapshot.PartFilesByDocId.GetValueOrDefault(record.DocId)));
        }
        hits = hits.DistinctBy(h => h.Id).ToList();
        object? skeleton = await TaskSkeletonAsync(ranked, ct).ConfigureAwait(false);
        var diagnostics = new List<string>();
        foreach (string file in hits.Select(h => h.File).Distinct().Take(3))
            diagnostics.AddRange((await GetDiagnosticsAsync("file", file, ct: ct).ConfigureAwait(false)).Take(5));
        List<object> docs = LoadDocContext(task, request.Budget ?? 2400);
        object[] graph = await Task.WhenAll(hits.Take(2).Select(async hit => (object)new
        {
            hit.Handle,
            callers = await RelatedSymbolsAsync(hit.Id, "callers", 0, 8, ct).ConfigureAwait(false),
            callees = await RelatedSymbolsAsync(hit.Id, "callees", 0, 8, ct).ConfigureAwait(false),
        })).ConfigureAwait(false);
        var package = new
        {
            bestScore = ranked.Count == 0 ? 0 : ranked[0].Score,
            relevantSymbols = hits,
            skeleton,
            graph,
            docs,
            diagnostics = diagnostics.Distinct().Take(10),
            configuration = Configuration,
            budget = request.Budget ?? 2400,
        };
        return Ok($"Task context for '{Clip(task, 100)}'.", Limit(package, request.Budget ?? 2400));
    }

    private List<object> LoadDocContext(string task, int budget)
    {
        List<string> terms = Regex.Matches(task, @"[\p{L}\p{N}_]{4,}").Select(m => m.Value).ToList();
        var result = new List<object>();
        foreach (string configured in Manifest.DocRoots ?? Array.Empty<string>())
        {
            string path = Path.GetFullPath(Path.Combine(Path.GetDirectoryName(SolutionPath)!, configured));
            IEnumerable<string> files = File.Exists(path) ? [path] : Directory.Exists(path)
                ? Directory.EnumerateFiles(path, "*.md", SearchOption.AllDirectories) : Array.Empty<string>();
            foreach (string file in files)
            {
                string text = File.ReadAllText(file);
                int score = terms.Count(term => text.Contains(term, StringComparison.OrdinalIgnoreCase));
                if (score == 0) continue;
                result.Add(new
                {
                    file = Relative(file),
                    score,
                    excerpt = Clip(text.Replace('\r', ' ').Replace('\n', ' '), Math.Clamp(budget * 2, 300, 1800)),
                });
            }
        }
        return result.OrderByDescending(x => (int)x.GetType().GetProperty("score")!.GetValue(x)!).Take(5).ToList();
    }

    private static readonly char[] _rangeSeparators = ['-', ':', ','];

    /// <summary>Parses line range strings like '1-30', '10:50', or 'L1-L30'.</summary>
    /// <param name="input">Range string.</param>
    public static (int? Start, int? End) ParseLineRange(string? input)
    {
        if (string.IsNullOrWhiteSpace(input)) return (null, null);
        string clean = input.Trim().TrimStart('L', 'l');
        string[] parts = clean.Split(_rangeSeparators, StringSplitOptions.RemoveEmptyEntries);
        if (parts.Length == 2 &&
            int.TryParse(parts[0].Trim().TrimStart('L', 'l'), out int s) &&
            int.TryParse(parts[1].Trim().TrimStart('L', 'l'), out int e))
        {
            if (s > 0 && e >= s) return (s, e);
        }
        return (null, null);
    }
}
