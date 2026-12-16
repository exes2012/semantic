#pragma warning disable CA1502, CA1506 // Surgical symbol/range semantic editing with automatic using injection and compile verification.
using Semantic.Core.Operations;

namespace Semantic.Core;

public sealed partial class WorkspaceHost
{
    private static readonly Regex _editLineRangeRegex = new(
        @"^(?<file>.+):(?<start>\d+)(?:-(?<end>\d+))?$",
        RegexOptions.Compiled | RegexOptions.CultureInvariant);

    private readonly record struct SemanticEditSpec(
        string Target,
        string? OldText,
        string? Code,
        string? ExplicitPos,
        bool Create = false,
        bool Overwrite = false,
        string? Namespace = null,
        int? LineHint = null);

    private readonly record struct SliceLine(int Start, int End, int EndWithBreak, int IndentLen, string Trimmed);

    private async Task<AgentResult> HandleSemanticEditAsync(
        string operation, AgentRequest request, CancellationToken ct)
    {
        JsonElement args = request.Arguments ?? JsonDocument.Parse("{}").RootElement.Clone();
        (List<SemanticEditSpec>? specs, string? parseErr) = ParseSemanticEditSpecs(operation, request.Target, args);
        if (parseErr is not null || specs is null || specs.Count == 0)
            return AgentResult.Error(parseErr ?? "refactor(operation=\"edit\") requires target and edit arguments.");

        bool autoImport = !Degraded && !string.Equals(Arg(args, "autoImport"), "false", StringComparison.OrdinalIgnoreCase);
        bool formatDoc = string.Equals(Arg(args, "format"), "true", StringComparison.OrdinalIgnoreCase);

        Solution workingSolution = CurrentSolution;
        var touchedDocIds = new List<DocumentId>();
        var touchedSet = new HashSet<DocumentId>();
        var originalTexts = new Dictionary<DocumentId, string>();

        for (int i = 0; i < specs.Count; i++)
        {
            SemanticEditSpec spec = specs[i];
            string prefix = specs.Count > 1 ? $"Edit [{i + 1}/{specs.Count}] ({spec.Target}): " : string.Empty;

            if (spec.Create)
            {
                (Document? createdDoc, Solution afterCreate, string? createErr) =
                    CreateSemanticDocumentInMemory(spec.Target, spec.Code!, spec.Namespace, spec.Overwrite, workingSolution);
                workingSolution = afterCreate;
                if (createErr is not null || createdDoc?.FilePath is null)
                    return AgentResult.Error(prefix + (createErr ?? $"Failed to create '{spec.Target}'."));

                if (touchedSet.Add(createdDoc.Id))
                {
                    touchedDocIds.Add(createdDoc.Id);
                    originalTexts[createdDoc.Id] = File.Exists(createdDoc.FilePath)
                        ? await File.ReadAllTextAsync(createdDoc.FilePath, ct).ConfigureAwait(false)
                        : string.Empty;
                }
                continue;
            }

            (Document? doc, SyntaxNode? targetNode, int? rangeStart, int? rangeEnd, Solution updatedSolution, string? resolveErr) =
                await ResolveSemanticEditTargetAsync(spec.Target, workingSolution, touchedSet, ct).ConfigureAwait(false);
            workingSolution = updatedSolution;
            if (resolveErr is not null || doc?.FilePath is null)
                return AgentResult.Error(prefix + (resolveErr ?? $"Edit target not found: {spec.Target}"));

            SourceText currentSource = await doc.GetTextAsync(ct).ConfigureAwait(false);
            string currentText = currentSource.ToString();
            if (touchedSet.Add(doc.Id))
            {
                touchedDocIds.Add(doc.Id);
                originalTexts[doc.Id] = currentText;
            }

            string lineEnding = currentText.Contains("\r\n", StringComparison.Ordinal) ? "\r\n" : "\n";
            string updatedText;
            string? editErr;
            if (spec.OldText is not null)
            {
                SyntaxNode? docRoot = await doc.GetSyntaxRootAsync(ct).ConfigureAwait(false);
                (updatedText, editErr) = ApplyScopedTextPatch(
                    currentSource, Relative(doc.FilePath), docRoot, targetNode, rangeStart, rangeEnd, spec.OldText, spec.Code!, spec.LineHint);
            }
            else if (rangeStart is int sLine)
            {
                (updatedText, editErr) = ApplyLineRangeEdit(
                    currentSource, sLine, rangeEnd ?? sLine, spec.ExplicitPos ?? "replace", spec.Code!, lineEnding);
            }
            else if (targetNode is not null)
            {
                string position = spec.ExplicitPos ?? (IsContainerDeclaration(targetNode) ? "add_member" : "replace");
                (updatedText, editErr) = ApplyNodeEdit(currentSource, targetNode, position, spec.Code!, lineEnding);
            }
            else
            {
                return AgentResult.Error(prefix + $"Target '{spec.Target}' resolved to a file; pass arguments.oldText + arguments.newText, a line range 'file:start-end', or a symbol target.");
            }

            if (editErr is not null)
                return AgentResult.Error(prefix + editErr);

            workingSolution = workingSolution.WithDocumentText(doc.Id, SourceText.From(updatedText, currentSource.Encoding));
        }

        // Apply automatic unambiguous `using` directives and optional formatting strictly in-memory (preview-safe!).
        var addedImports = new SortedSet<string>(StringComparer.Ordinal);
        var ambiguousImports = new SortedSet<string>(StringComparer.Ordinal);
        var writes = new Dictionary<string, string>(StringComparer.OrdinalIgnoreCase);

        foreach (DocumentId docId in touchedDocIds)
        {
            Document? editedDoc = workingSolution.GetDocument(docId);
            if (editedDoc?.FilePath is not string filePath) continue;
            SourceText editedSource = await editedDoc.GetTextAsync(ct).ConfigureAwait(false);
            string docText = editedSource.ToString();

            if (autoImport)
            {
                AutoImportOutcome outcome = await AutoImportFixer.AnalyzeAsync(editedDoc, ct).ConfigureAwait(false);
                if (outcome.UpdatedText is not null && outcome.AddedNamespaces.Count > 0)
                {
                    docText = outcome.UpdatedText;
                    editedDoc = editedDoc.WithText(SourceText.From(docText, editedSource.Encoding));
                    workingSolution = editedDoc.Project.Solution;
                    foreach (string ns in outcome.AddedNamespaces) addedImports.Add(ns);
                }
                foreach (string ambig in outcome.AmbiguousCandidates) ambiguousImports.Add(ambig);
            }

            if (formatDoc)
            {
                Document formatted = await Formatter.FormatAsync(editedDoc, cancellationToken: ct).ConfigureAwait(false);
                docText = (await formatted.GetTextAsync(ct).ConfigureAwait(false)).ToString();
            }

            if (!string.Equals(docText, originalTexts[docId], StringComparison.Ordinal))
                writes[filePath] = docText;
        }

        if (writes.Count == 0)
            return AgentResult.Error("edit produced no source changes.");

        string displayTarget = specs.Count == 1
            ? specs[0].Target
            : $"{specs.Count} edit(s) across {writes.Count} file(s)";

        return await StageOrCommitAsync(
            "edit", displayTarget, writes, null, request, args, ct,
            addedImports: addedImports.Count > 0 ? addedImports.ToList() : null,
            ambiguousImports: ambiguousImports.Count > 0 ? ambiguousImports.ToList() : null)
            .ConfigureAwait(false);
    }

    private static (List<SemanticEditSpec>? Specs, string? Error) ParseSemanticEditSpecs(
        string operation, string? defaultTarget, JsonElement args)
    {
        if (args.ValueKind == JsonValueKind.Object &&
            args.TryGetProperty("edits", out JsonElement editsEl) &&
            editsEl.ValueKind == JsonValueKind.Array)
        {
            var list = new List<SemanticEditSpec>();
            int idx = 0;
            foreach (JsonElement item in editsEl.EnumerateArray())
            {
                idx++;
                if (item.ValueKind != JsonValueKind.Object)
                    return (null, $"arguments.edits[{idx - 1}] must be an object.");
                string? itemTarget = (Arg(item, "target") ?? defaultTarget)?.Trim();
                if (string.IsNullOrWhiteSpace(itemTarget))
                    return (null, $"arguments.edits[{idx - 1}] requires a target (or top-level target).");
                (SemanticEditSpec? spec, string? err) = ParseSingleEditSpec(operation, itemTarget, item);
                if (err is not null || spec is null)
                    return (null, $"arguments.edits[{idx - 1}] ({itemTarget}): {err}");
                list.Add(spec.Value);
            }
            if (list.Count > 0)
                return (list, null);
            bool hasSinglePayload =
                Arg(args, "oldText") is not null || Arg(args, "old_text") is not null ||
                Arg(args, "code") is not null || Arg(args, "newText") is not null ||
                Arg(args, "new_text") is not null || Arg(args, "content") is not null;
            if (!hasSinglePayload)
                return (null, "arguments.edits must not be empty.");
        }

        string trimmedTarget = (defaultTarget ?? string.Empty).Trim();
        if (trimmedTarget.Length == 0)
            return (null, "refactor(operation=\"edit\") requires target or arguments.edits.");
        (SemanticEditSpec? single, string? singleErr) = ParseSingleEditSpec(operation, trimmedTarget, args);
        if (singleErr is not null || single is null)
            return (null, singleErr);
        return ([single.Value], null);
    }

    private static (SemanticEditSpec? Spec, string? Error) ParseSingleEditSpec(
        string operation, string target, JsonElement obj)
    {
        string? oldText = Arg(obj, "oldText") ?? Arg(obj, "old_text");
        string? code = Arg(obj, "code") ?? Arg(obj, "newText") ?? Arg(obj, "new_text") ?? Arg(obj, "content");
        string? explicitPos = (Arg(obj, "position") ?? Arg(obj, "action"))?.Trim().ToLowerInvariant();
        if (string.IsNullOrEmpty(explicitPos) && operation == "add_member")
            explicitPos = "add_member";
        bool create = string.Equals(Arg(obj, "create"), "true", StringComparison.OrdinalIgnoreCase) ||
            explicitPos is "create" or "create_file" ||
            operation == "create_file";
        bool overwrite = string.Equals(Arg(obj, "overwrite"), "true", StringComparison.OrdinalIgnoreCase);
        string? ns = Arg(obj, "namespace");
        int? lineHint = int.TryParse(Arg(obj, "lineHint") ?? Arg(obj, "line_hint"), out int parsedHint) && parsedHint > 0
            ? parsedHint
            : null;

        if (oldText is null && string.IsNullOrWhiteSpace(code))
            return (null, "refactor(operation=\"edit\") requires arguments.code (or arguments.oldText + arguments.newText).");
        if (oldText is not null && code is null)
            return (null, "refactor(operation=\"edit\") with arguments.oldText requires arguments.newText (or arguments.code).");

        return (new SemanticEditSpec(target, oldText, code, explicitPos, create, overwrite, ns, lineHint), null);
    }

    private async Task<(Document? Doc, SyntaxNode? Node, int? StartLine, int? EndLine, Solution WorkingSolution, string? Error)>
        ResolveSemanticEditTargetAsync(string rawTarget, Solution workingSolution, HashSet<DocumentId> alreadyTouched, CancellationToken ct)
    {
        async Task<Document?> ResolveFreshDocAsync(Document? candidate)
        {
            if (candidate?.FilePath is null) return null;
            if (alreadyTouched.Contains(candidate.Id))
                return workingSolution.GetDocument(candidate.Id) ?? candidate;

            Solution beforeSync = CurrentSolution;
            SyncDocumentIfChangedOnDisk(candidate.FilePath);
            if (!ReferenceEquals(CurrentSolution, beforeSync))
            {
                Document? synced = CurrentSolution.GetDocument(candidate.Id);
                if (synced is not null)
                {
                    SourceText syncedText = await synced.GetTextAsync(ct).ConfigureAwait(false);
                    workingSolution = workingSolution.WithDocumentText(candidate.Id, syncedText);
                    return workingSolution.GetDocument(candidate.Id);
                }
            }
            return workingSolution.GetDocument(candidate.Id) ?? candidate;
        }

        // 1. Explicit file:start-end or file:line (only when it does not look like a symbol handle or file::symbol).
        if (!rawTarget.Contains("::", StringComparison.Ordinal) && !rawTarget.StartsWith("sym:", StringComparison.OrdinalIgnoreCase))
        {
            Match rangeMatch = _editLineRangeRegex.Match(rawTarget);
            if (rangeMatch.Success)
            {
                string filePart = rangeMatch.Groups["file"].Value.Trim();
                Document? rangeDoc = await ResolveFreshDocAsync(FindDocumentIn(workingSolution, filePart)).ConfigureAwait(false);
                if (rangeDoc is not null)
                {
                    int start = int.Parse(rangeMatch.Groups["start"].Value, System.Globalization.CultureInfo.InvariantCulture);
                    int end = rangeMatch.Groups["end"].Success
                        ? int.Parse(rangeMatch.Groups["end"].Value, System.Globalization.CultureInfo.InvariantCulture)
                        : start;
                    if (start < 1 || end < start)
                        return (null, null, null, null, workingSolution, $"Invalid line range '{rawTarget}'.");
                    return (rangeDoc, null, start, end, workingSolution, null);
                }
            }
        }

        // 2. Plain existing C# document path (used for file-scoped oldText/newText patches).
        if (!rawTarget.Contains("::", StringComparison.Ordinal) &&
            rawTarget.EndsWith(".cs", StringComparison.OrdinalIgnoreCase))
        {
            Document? plainDoc = await ResolveFreshDocAsync(FindDocumentIn(workingSolution, rawTarget)).ConfigureAwait(false);
            if (plainDoc is not null)
                return (plainDoc, null, null, null, workingSolution, null);
        }

        // 3. File-qualified symbol `<file.cs>::<Symbol>` -> prefer declaring SyntaxNode in that exact file (handles partials!).
        int sep = rawTarget.IndexOf("::", StringComparison.Ordinal);
        if (sep > 0)
        {
            string filePart = rawTarget[..sep].Trim();
            string symPart = rawTarget[(sep + 2)..].Trim();
            Document? fileDoc = await ResolveFreshDocAsync(FindDocumentIn(workingSolution, filePart)).ConfigureAwait(false);
            if (fileDoc is not null)
            {
                SyntaxNode? root = await fileDoc.GetSyntaxRootAsync(ct).ConfigureAwait(false);
                SyntaxNode? matched = root is null ? null : FindDeclarationInSyntaxTree(root, symPart);
                if (matched is not null)
                    return (fileDoc, matched, null, null, workingSolution, null);
            }
        }

        // 4. Semantic handle / Type / Type.Member resolution.
        string resolvedId = await ResolveRefactorTargetAsync(rawTarget, ct).ConfigureAwait(false);
        if (string.IsNullOrEmpty(resolvedId))
            return (null, null, null, null, workingSolution, $"Edit target not found: '{rawTarget}'.");

        (ISymbol? resolvedSym, SyntaxNode? node) = await ResolveAsync(resolvedId, ct).ConfigureAwait(false);
        if (node is null)
            return (null, null, null, null, workingSolution, $"Source declaration not found for '{rawTarget}'.");

        Document? baseDoc = CurrentSolution.GetDocument(node.SyntaxTree);
        Document? doc = await ResolveFreshDocAsync(baseDoc).ConfigureAwait(false);
        if (doc?.FilePath is null)
            return (null, null, null, null, workingSolution, $"Source document not found for '{rawTarget}'.");

        // Re-locate syntax node in the current working document (so batch edits to the same file see updated spans!).
        SyntaxNode? workingRoot = await doc.GetSyntaxRootAsync(ct).ConfigureAwait(false);
        SyntaxNode? workingNode = null;
        if (workingRoot is not null && resolvedSym is not null)
        {
            string query = resolvedSym.ContainingType is { } ctType
                ? $"{ctType.Name}.{resolvedSym.Name}"
                : resolvedSym.Name;
            workingNode = FindDeclarationInSyntaxTree(workingRoot, query);
        }
        return (doc, workingNode ?? node, null, null, workingSolution, null);
    }

    private static MemberDeclarationSyntax? FindDeclarationInSyntaxTree(SyntaxNode root, string symbolQuery)
    {
        string normalized = symbolQuery.Trim().Replace("::", ".", StringComparison.Ordinal);
        int paren = normalized.IndexOf('(');
        if (paren > 0)
            normalized = normalized[..paren].Trim();

        string shortName = normalized.Contains('.', StringComparison.Ordinal)
            ? normalized[(normalized.LastIndexOf('.') + 1)..]
            : normalized;
        string? containerName = normalized.Contains('.', StringComparison.Ordinal)
            ? normalized[..normalized.LastIndexOf('.')]
            : null;
        if (containerName is not null && containerName.Contains('.', StringComparison.Ordinal))
            containerName = containerName[(containerName.LastIndexOf('.') + 1)..];

        foreach (MemberDeclarationSyntax member in root.DescendantNodes().OfType<MemberDeclarationSyntax>())
        {
            string? name = GetMemberName(member);
            if (!string.Equals(name, shortName, StringComparison.Ordinal))
                continue;
            if (containerName is not null)
            {
                BaseTypeDeclarationSyntax? parentType = member.Ancestors().OfType<BaseTypeDeclarationSyntax>().FirstOrDefault();
                if (parentType is null || !string.Equals(parentType.Identifier.ValueText, containerName, StringComparison.Ordinal))
                    continue;
            }
            return member;
        }
        return null;
    }

    private static string? GetMemberName(MemberDeclarationSyntax member) => member switch
    {
        BaseTypeDeclarationSyntax type => type.Identifier.ValueText,
        EnumMemberDeclarationSyntax enumMember => enumMember.Identifier.ValueText,
        MethodDeclarationSyntax method => method.Identifier.ValueText,
        PropertyDeclarationSyntax prop => prop.Identifier.ValueText,
        EventDeclarationSyntax ev => ev.Identifier.ValueText,
        FieldDeclarationSyntax field => field.Declaration.Variables.FirstOrDefault()?.Identifier.ValueText,
        EventFieldDeclarationSyntax evField => evField.Declaration.Variables.FirstOrDefault()?.Identifier.ValueText,
        ConstructorDeclarationSyntax ctor => ctor.Identifier.ValueText,
        DelegateDeclarationSyntax del => del.Identifier.ValueText,
        _ => null,
    };

    private static bool IsContainerDeclaration(SyntaxNode node) =>
        node is TypeDeclarationSyntax or EnumDeclarationSyntax or BaseNamespaceDeclarationSyntax;

    private static (string Updated, string? Error) ApplyScopedTextPatch(
        SourceText source, string relFile, SyntaxNode? root, SyntaxNode? scopeNode, int? startLine, int? endLine, string oldText, string newText, int? lineHint = null)
    {
        string full = source.ToString();
        int spanStart = 0;
        int spanLength = full.Length;

        if (startLine is int s)
        {
            int total = source.Lines.Count;
            if (s > total) return ("", $"Start line {s} exceeds file line count ({total}).");
            int e = Math.Min(endLine ?? s, total);
            spanStart = source.Lines[s - 1].Start;
            spanLength = source.Lines[e - 1].EndIncludingLineBreak - spanStart;
        }
        else if (scopeNode is not null)
        {
            spanStart = scopeNode.FullSpan.Start;
            spanLength = scopeNode.FullSpan.Length;
        }

        string scopeSlice = full.Substring(spanStart, spanLength);
        string effectiveOld = oldText;
        string effectiveNew = newText;
        int first = scopeSlice.IndexOf(effectiveOld, StringComparison.Ordinal);

        // Normalize CRLF/LF mismatch transparently when the caller passes LF against a CRLF file.
        if (first < 0 && full.Contains("\r\n", StringComparison.Ordinal) && !oldText.Contains("\r\n", StringComparison.Ordinal))
        {
            effectiveOld = oldText.Replace("\n", "\r\n", StringComparison.Ordinal);
            effectiveNew = newText.Replace("\r\n", "\n", StringComparison.Ordinal).Replace("\n", "\r\n", StringComparison.Ordinal);
            first = scopeSlice.IndexOf(effectiveOld, StringComparison.Ordinal);
        }

        if (first < 0)
        {
            string lineEnding = full.Contains("\r\n", StringComparison.Ordinal) ? "\r\n" : "\n";
            (string updatedIndent, string? indentErr) =
                TryApplyIndentTolerantPatch(full, spanStart, scopeSlice, oldText, newText, lineEnding);
            if (indentErr is not null && indentErr.StartsWith("arguments.oldText was not found", StringComparison.Ordinal))
            {
                return ("", BuildOldTextMissError(source, relFile, root, scopeNode, startLine, scopeSlice, spanStart, oldText, lineHint));
            }
            return (updatedIndent, indentErr);
        }

        int second = scopeSlice.IndexOf(effectiveOld, first + Math.Max(effectiveOld.Length, 1), StringComparison.Ordinal);
        if (second >= 0)
            return ("", "arguments.oldText matched multiple locations inside the target scope; include more surrounding text or narrow the target.");

        int absStart = spanStart + first;
        string updated = string.Concat(full.AsSpan(0, absStart), effectiveNew, full.AsSpan(absStart + effectiveOld.Length));
        return (updated, null);
    }

    /// <summary>
    /// Fallback matcher when exact `oldText` fails solely due to uniform base-indentation shift
    /// (e.g., patching a method right after `add_member` auto-indented it). Requires exact line text,
    /// exact relative inner indentation, and a strictly unique match inside the target scope.
    /// </summary>
    private static (string Updated, string? Error) TryApplyIndentTolerantPatch(
        string full, int spanStart, string scopeSlice, string oldText, string newText, string lineEnding)
    {
        List<SliceLine> scopeLines = SplitSliceLines(scopeSlice);
        (string[] oldLines, bool hadTrailingBreak) = SplitPatternLines(oldText);
        if (oldLines.Length == 0 || oldLines.Length > scopeLines.Count)
            return ("", "arguments.oldText was not found inside the target scope.");

        int oldMinIndent = int.MaxValue;
        int[] oldIndents = new int[oldLines.Length];
        string[] oldTrimmed = new string[oldLines.Length];
        for (int k = 0; k < oldLines.Length; k++)
        {
            oldTrimmed[k] = oldLines[k].Trim();
            oldIndents[k] = CountLeadingIndent(oldLines[k]);
            if (oldTrimmed[k].Length > 0 && oldIndents[k] < oldMinIndent)
                oldMinIndent = oldIndents[k];
        }
        if (oldMinIndent == int.MaxValue)
            return ("", "arguments.oldText was not found inside the target scope.");

        int matchStart = -1;
        int matchCount = 0;
        int matchedWindowMinIndent = 0;

        for (int i = 0; i <= scopeLines.Count - oldLines.Length; i++)
        {
            int windowMinIndent = int.MaxValue;
            bool textMatches = true;
            for (int k = 0; k < oldLines.Length; k++)
            {
                SliceLine sl = scopeLines[i + k];
                if (oldTrimmed[k].Length == 0)
                {
                    if (sl.Trimmed.Length != 0) { textMatches = false; break; }
                }
                else
                {
                    if (!string.Equals(sl.Trimmed, oldTrimmed[k], StringComparison.Ordinal))
                    {
                        textMatches = false;
                        break;
                    }
                    if (sl.IndentLen < windowMinIndent)
                        windowMinIndent = sl.IndentLen;
                }
            }
            if (!textMatches || windowMinIndent == int.MaxValue) continue;

            // Verify relative inner indentation matches uniformly across all non-empty lines.
            bool relIndentMatches = true;
            for (int k = 0; k < oldLines.Length; k++)
            {
                if (oldTrimmed[k].Length == 0) continue;
                if (scopeLines[i + k].IndentLen - windowMinIndent != oldIndents[k] - oldMinIndent)
                {
                    relIndentMatches = false;
                    break;
                }
            }
            if (!relIndentMatches) continue;

            matchCount++;
            matchStart = i;
            matchedWindowMinIndent = windowMinIndent;
            if (matchCount > 1)
                return ("", "arguments.oldText matched multiple locations inside the target scope (after indentation normalization); include more surrounding text or narrow the target.");
        }

        if (matchCount != 1 || matchStart < 0)
            return ("", "arguments.oldText was not found inside the target scope.");

        // Extract the exact base indentation string from the first non-empty matched line.
        string matchedBaseIndent = string.Empty;
        for (int k = 0; k < oldLines.Length; k++)
        {
            if (oldTrimmed[k].Length > 0)
            {
                SliceLine firstNonEmpty = scopeLines[matchStart + k];
                matchedBaseIndent = scopeSlice.Substring(firstNonEmpty.Start, matchedWindowMinIndent);
                break;
            }
        }

        string reindentedNew = ReindentRelativePatch(newText, oldMinIndent, matchedBaseIndent, lineEnding, hadTrailingBreak);
        int relStart = scopeLines[matchStart].Start;
        SliceLine lastLine = scopeLines[matchStart + oldLines.Length - 1];
        int relEnd = hadTrailingBreak ? lastLine.EndWithBreak : lastLine.End;

        int absStart = spanStart + relStart;
        int absEnd = spanStart + relEnd;
        string updated = string.Concat(full.AsSpan(0, absStart), reindentedNew, full.AsSpan(absEnd));
        return (updated, null);
    }

    private static List<SliceLine> SplitSliceLines(string text)
    {
        var lines = new List<SliceLine>();
        int pos = 0;
        while (pos < text.Length)
        {
            int start = pos;
            while (pos < text.Length && text[pos] != '\n' && text[pos] != '\r') pos++;
            int end = pos;
            if (pos < text.Length)
            {
                if (text[pos] == '\r' && pos + 1 < text.Length && text[pos + 1] == '\n') pos += 2;
                else pos++;
            }
            string raw = text[start..end];
            lines.Add(new SliceLine(start, end, pos, CountLeadingIndent(raw), raw.Trim()));
        }
        return lines;
    }

    private static (string[] Lines, bool HadTrailingBreak) SplitPatternLines(string text)
    {
        string norm = text.Replace("\r\n", "\n", StringComparison.Ordinal);
        bool trailing = norm.EndsWith('\n');
        if (trailing) norm = norm[..^1];
        if (norm.Length == 0) return (Array.Empty<string>(), trailing);
        return (norm.Split('\n'), trailing);
    }

    private static int CountLeadingIndent(string line)
    {
        int i = 0;
        while (i < line.Length && (line[i] == ' ' || line[i] == '\t')) i++;
        return i;
    }

    private static string ReindentRelativePatch(
        string newText, int oldBaseIndent, string targetBaseIndent, string lineEnding, bool keepTrailingBreak)
    {
        if (newText.Length == 0) return string.Empty;
        string norm = newText.Replace("\r\n", "\n", StringComparison.Ordinal);
        bool newHadTrailing = norm.EndsWith('\n');
        if (newHadTrailing) norm = norm[..^1];
        string[] lines = norm.Split('\n');

        var sb = new StringBuilder(newText.Length + 32);
        for (int i = 0; i < lines.Length; i++)
        {
            if (i > 0) sb.Append(lineEnding);
            if (string.IsNullOrWhiteSpace(lines[i])) continue;
            int ownIndent = CountLeadingIndent(lines[i]);
            int strip = Math.Min(oldBaseIndent, ownIndent);
            sb.Append(targetBaseIndent).Append(lines[i][strip..]);
        }
        if (keepTrailingBreak || newHadTrailing)
            sb.Append(lineEnding);
        return sb.ToString();
    }

    private static (string Updated, string? Error) ApplyLineRangeReplace(
        SourceText source, int startLine, int endLine, string code, string lineEnding)
    {
        int total = source.Lines.Count;
        if (startLine < 1 || startLine > total)
            return ("", $"Start line {startLine} is out of range (1..{total}).");
        int clampedEnd = Math.Min(endLine, total);
        int startPos = source.Lines[startLine - 1].Start;
        int endPos = source.Lines[clampedEnd - 1].End;

        string normalized = NormalizeLineEndings(code, lineEnding).TrimEnd('\r', '\n');
        string full = source.ToString();
        string updated = string.Concat(full.AsSpan(0, startPos), normalized, full.AsSpan(endPos));
        return (updated, null);
    }

    private static (string Updated, string? Error) ApplyNodeEdit(
        SourceText source, SyntaxNode targetNode, string position, string code, string lineEnding)
    {
        SyntaxNode decl = PromoteToMemberDeclaration(targetNode);
        string full = source.ToString();

        switch (position)
        {
            case "add_member" or "append_member" or "append":
                {
                    (SyntaxToken closeBrace, SyntaxNodeListInfo info)? container = GetContainerBraceInfo(decl);
                    if (container is null)
                        return ("", $"Target '{decl.Kind()}' does not have a braced body for position='add_member'.");

                    SyntaxToken close = container.Value.closeBrace;
                    if (close.IsMissing)
                        return ("", "Target container has no closing brace (e.g. semicolon-only record/type); use position='replace' to add a body.");

                    string memberIndent = ComputeMemberIndent(source, decl, container.Value.info.FirstMemberStart);
                    string formattedBlock = ReindentBlock(code, memberIndent, lineEnding);

                    int closeLineIndex = source.Lines.GetLineFromPosition(close.SpanStart).LineNumber;
                    int insertPos = source.Lines[closeLineIndex].Start;
                    string prefix = container.Value.info.HasMembers && !PrecededByBlankLine(source, closeLineIndex)
                        ? lineEnding
                        : string.Empty;
                    string insertion = prefix + formattedBlock + lineEnding;
                    return (string.Concat(full.AsSpan(0, insertPos), insertion, full.AsSpan(insertPos)), null);
                }

            case "insert_after" or "after":
                {
                    string declIndent = LineIndentAt(source, decl.SpanStart);
                    string formattedBlock = ReindentBlock(code, declIndent, lineEnding);
                    int endLineIdx = source.Lines.GetLineFromPosition(decl.Span.End).LineNumber;
                    int insertPos = source.Lines[endLineIdx].EndIncludingLineBreak;
                    string leadingBreak = insertPos == full.Length && !full.EndsWith('\n') ? lineEnding : string.Empty;
                    string insertion = leadingBreak + lineEnding + formattedBlock + lineEnding;
                    return (string.Concat(full.AsSpan(0, insertPos), insertion, full.AsSpan(insertPos)), null);
                }

            case "insert_before" or "before":
                {
                    string declIndent = LineIndentAt(source, decl.SpanStart);
                    string formattedBlock = ReindentBlock(code, declIndent, lineEnding);
                    int startLineIdx = source.Lines.GetLineFromPosition(decl.SpanStart).LineNumber;
                    int insertPos = source.Lines[startLineIdx].Start;
                    string insertion = formattedBlock + lineEnding + lineEnding;
                    return (string.Concat(full.AsSpan(0, insertPos), insertion, full.AsSpan(insertPos)), null);
                }

            case "replace":
                {
                    string declIndent = LineIndentAt(source, decl.SpanStart);
                    string formattedBlock = ReindentBlock(code, declIndent, lineEnding);
                    int startLineIdx = source.Lines.GetLineFromPosition(decl.SpanStart).LineNumber;
                    int replaceStart = source.Lines[startLineIdx].Start;
                    int replaceEnd = decl.Span.End;
                    return (string.Concat(full.AsSpan(0, replaceStart), formattedBlock, full.AsSpan(replaceEnd)), null);
                }

            default:
                return ("", $"Unsupported edit position '{position}'. Use: replace, add_member, insert_before, insert_after.");
        }
    }

    private readonly record struct SyntaxNodeListInfo(bool HasMembers, int? FirstMemberStart);

    private static (SyntaxToken closeBrace, SyntaxNodeListInfo info)? GetContainerBraceInfo(SyntaxNode node) => node switch
    {
        TypeDeclarationSyntax t => (t.CloseBraceToken, new SyntaxNodeListInfo(t.Members.Count > 0, t.Members.FirstOrDefault()?.SpanStart)),
        EnumDeclarationSyntax e => (e.CloseBraceToken, new SyntaxNodeListInfo(e.Members.Count > 0, e.Members.FirstOrDefault()?.SpanStart)),
        NamespaceDeclarationSyntax ns => (ns.CloseBraceToken, new SyntaxNodeListInfo(ns.Members.Count > 0, ns.Members.FirstOrDefault()?.SpanStart)),
        _ => null,
    };

    private static SyntaxNode PromoteToMemberDeclaration(SyntaxNode node) => node switch
    {
        VariableDeclaratorSyntax { Parent.Parent: FieldDeclarationSyntax field } => field,
        VariableDeclaratorSyntax { Parent.Parent: EventFieldDeclarationSyntax ev } => ev,
        _ => node,
    };

    private static string ComputeMemberIndent(SourceText source, SyntaxNode container, int? firstMemberStart)
    {
        if (firstMemberStart is int pos)
            return LineIndentAt(source, pos);
        string outer = LineIndentAt(source, container.SpanStart);
        return outer + "    ";
    }

    private static string LineIndentAt(SourceText source, int position)
    {
        string lineText = source.Lines.GetLineFromPosition(position).ToString();
        int i = 0;
        while (i < lineText.Length && (lineText[i] == ' ' || lineText[i] == '\t')) i++;
        return lineText[..i];
    }

    private static bool PrecededByBlankLine(SourceText source, int lineIndex) =>
        lineIndex > 0 && string.IsNullOrWhiteSpace(source.Lines[lineIndex - 1].ToString());

    private static string NormalizeLineEndings(string text, string lineEnding) =>
        text.Replace("\r\n", "\n", StringComparison.Ordinal).Replace("\n", lineEnding, StringComparison.Ordinal);

    private static string ReindentBlock(string rawCode, string targetIndent, string lineEnding)
    {
        string[] lines = rawCode.Replace("\r\n", "\n", StringComparison.Ordinal).Split('\n');
        int firstNonEmpty = 0;
        while (firstNonEmpty < lines.Length && string.IsNullOrWhiteSpace(lines[firstNonEmpty])) firstNonEmpty++;
        int lastNonEmpty = lines.Length - 1;
        while (lastNonEmpty >= firstNonEmpty && string.IsNullOrWhiteSpace(lines[lastNonEmpty])) lastNonEmpty--;
        if (firstNonEmpty > lastNonEmpty) return string.Empty;

        int minIndent = int.MaxValue;
        for (int i = firstNonEmpty; i <= lastNonEmpty; i++)
        {
            if (string.IsNullOrWhiteSpace(lines[i])) continue;
            int spaces = 0;
            while (spaces < lines[i].Length && (lines[i][spaces] == ' ' || lines[i][spaces] == '\t')) spaces++;
            if (spaces < minIndent) minIndent = spaces;
        }
        if (minIndent == int.MaxValue) minIndent = 0;

        var sb = new StringBuilder();
        for (int i = firstNonEmpty; i <= lastNonEmpty; i++)
        {
            if (i > firstNonEmpty) sb.Append(lineEnding);
            if (string.IsNullOrWhiteSpace(lines[i])) continue;
            sb.Append(targetIndent).Append(lines[i][minIndent..]);
        }
        return sb.ToString();
    }
}
