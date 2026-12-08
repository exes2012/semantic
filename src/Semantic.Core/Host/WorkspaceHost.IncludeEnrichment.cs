#pragma warning disable CA1502, CA1506 // Bounded body/context enrichment for graph reads and symbol search hits.
using Semantic.Core.Indexing;
using Semantic.Core.Operations;

namespace Semantic.Core;

public sealed partial class WorkspaceHost
{
    private const int DefaultIncludeMaxLines = 35;
    private const int DefaultIncludeBudgetChars = 8_000;

    internal enum ReadIncludeMode
    {
        None,
        Context,
        Body,
    }

    internal sealed record ReadIncludeOptions(
        ReadIncludeMode Mode,
        int ContextLines,
        int MaxLines,
        int Budget)
    {
        public static ReadIncludeOptions Parse(AgentRequest request)
        {
            string? raw = Arg(request.Arguments ?? default, "include")?.Trim().ToLowerInvariant();
            int? ctxArg = ArgumentInt(request.Arguments, "contextLines");
            ReadIncludeMode mode = raw switch
            {
                "body" or "full" => ReadIncludeMode.Body,
                "context" or "snippet" or "window" => ReadIncludeMode.Context,
                "none" or "false" => ReadIncludeMode.None,
                _ when ctxArg is > 0 => ReadIncludeMode.Context,
                _ => ReadIncludeMode.None,
            };
            int ctxLines = Math.Clamp(ctxArg ?? (mode == ReadIncludeMode.Context ? 3 : 0), 0, 15);
            int maxLines = Math.Clamp(ArgumentInt(request.Arguments, "maxLines") ?? DefaultIncludeMaxLines, 5, 150);
            int budget = Math.Clamp(request.Budget ?? DefaultIncludeBudgetChars, 500, 40_000);
            return new ReadIncludeOptions(mode, ctxLines, maxLines, budget);
        }
    }

    private async Task<ResultPage<ReferenceHit>> EnrichReferencesAsync(
        ResultPage<ReferenceHit> page, ReadIncludeOptions include, CancellationToken ct)
    {
        if (include.Mode == ReadIncludeMode.None || page.Items.Count == 0)
            return page;

        var docCache = new Dictionary<string, SourceText?>(StringComparer.OrdinalIgnoreCase);
        var emittedEnclosing = new HashSet<string>(StringComparer.Ordinal);
        var enriched = new List<ReferenceHit>(page.Items.Count);
        // Account for actual rendered header overhead (`:line [handle] ShortSymbol | text`) so output stays <= 10KB inline.
        int headerReserve = page.Items.Sum(h =>
            Math.Min(h.Text?.Length ?? 0, 120) + Math.Min(h.ContainingSymbol?.Length ?? 0, 60) + 45);
        int usedChars = headerReserve;
        bool budgetHit = false;

        foreach (ReferenceHit hit in page.Items)
        {
            if (budgetHit)
            {
                enriched.Add(hit);
                continue;
            }

            if (include.Mode == ReadIncludeMode.Context)
            {
                SourceText? text = await GetCachedSourceTextAsync(hit.File, docCache, ct).ConfigureAwait(false);
                if (text is null)
                {
                    enriched.Add(hit);
                    continue;
                }
                int ctx = Math.Max(include.ContextLines, 1);
                string window = FormatNumberedWindow(text, hit.Line - ctx, hit.Line + ctx, ctx * 2 + 1);
                if (usedChars + window.Length > include.Budget && (usedChars > headerReserve || headerReserve >= include.Budget))
                {
                    budgetHit = true;
                    enriched.Add(hit);
                    continue;
                }
                usedChars += window.Length;
                enriched.Add(hit with { Context = window });
                continue;
            }

            string? body = null;
            int? endLine = null;
            bool duplicateEnclosing = false;
            if (!string.IsNullOrEmpty(hit.ContainingHandle))
            {
                if (emittedEnclosing.Add(hit.ContainingHandle))
                {
                    string docId = ExpandHandle(hit.ContainingHandle);
                    (_, SyntaxNode? node) = await ResolveAsync(docId, ct).ConfigureAwait(false);
                    if (node is not null)
                    {
                        (body, endLine) = await FormatNodeBodyAsync(node, include.MaxLines, ct).ConfigureAwait(false);
                    }
                }
                else
                {
                    duplicateEnclosing = true;
                }
            }

            if (body is null && !duplicateEnclosing)
            {
                SourceText? text = await GetCachedSourceTextAsync(hit.File, docCache, ct).ConfigureAwait(false);
                if (text is not null)
                    body = FormatNumberedWindow(text, hit.Line - 3, hit.Line + 3, 7);
            }

            if (body is not null)
            {
                if (usedChars > headerReserve && usedChars + body.Length > include.Budget)
                {
                    budgetHit = true;
                    enriched.Add(hit);
                    continue;
                }
                usedChars += body.Length;
                enriched.Add(hit with { Body = body, EndLine = endLine });
            }
            else
            {
                enriched.Add(hit);
            }
        }

        return page with
        {
            Items = enriched,
            TruncationReason = budgetHit ? "include budget" : page.TruncationReason,
        };
    }

    private async Task<ResultPage<object>> EnrichRelatedPageAsync(
        ResultPage<object> page, ReadIncludeOptions include, CancellationToken ct)
    {
        if (include.Mode == ReadIncludeMode.None || page.Items.Count == 0)
            return page;

        var docCache = new Dictionary<string, SourceText?>(StringComparer.OrdinalIgnoreCase);
        var enriched = new List<object>(page.Items.Count);
        int headerReserve = page.Items.Count * 125;
        int usedChars = headerReserve;
        bool budgetHit = false;

        foreach (object item in page.Items)
        {
            if (budgetHit)
            {
                enriched.Add(item);
                continue;
            }

            Dictionary<string, object?> dict = ToMutableMap(item);
            string? id = dict.TryGetValue("id", out object? idVal) ? idVal as string : null;
            string? file = dict.TryGetValue("file", out object? fileVal) ? fileVal as string : null;
            int line = dict.TryGetValue("line", out object? lineVal) && lineVal is int l ? l : 0;

            if (include.Mode == ReadIncludeMode.Body && !string.IsNullOrEmpty(id))
            {
                (ISymbol? sym, SyntaxNode? node) = await ResolveAsync(id, ct).ConfigureAwait(false);
                if (node is not null)
                {
                    (string body, int endLine) = await FormatRelatedBodyAsync(sym, node, include.MaxLines, ct)
                        .ConfigureAwait(false);
                    if (usedChars > headerReserve && usedChars + body.Length > include.Budget)
                    {
                        budgetHit = true;
                        enriched.Add(item);
                        continue;
                    }
                    usedChars += body.Length;
                    dict["endLine"] = endLine;
                    dict["body"] = body;
                    enriched.Add(dict);
                    continue;
                }
            }

            if (include.Mode == ReadIncludeMode.Context && !string.IsNullOrEmpty(file) && line > 0)
            {
                SourceText? text = await GetCachedSourceTextAsync(file, docCache, ct).ConfigureAwait(false);
                if (text is not null)
                {
                    int ctx = Math.Max(include.ContextLines, 1);
                    int[] focusLines = ExtractCallSiteLineNumbers(dict, line);
                    var chunks = new List<string>(focusLines.Length);
                    foreach (int fl in focusLines)
                        chunks.Add(FormatNumberedWindow(text, fl - ctx, fl + ctx, ctx * 2 + 1));
                    string combined = string.Join("---\n", chunks);
                    if (usedChars > headerReserve && usedChars + combined.Length > include.Budget)
                    {
                        budgetHit = true;
                        enriched.Add(item);
                        continue;
                    }
                    usedChars += combined.Length;
                    dict["context"] = combined;
                    enriched.Add(dict);
                    continue;
                }
            }

            enriched.Add(item);
        }

        return page with
        {
            Items = enriched,
            TruncationReason = budgetHit ? "include budget" : page.TruncationReason,
        };
    }

    private static async Task<(string Body, int EndLine)> FormatRelatedBodyAsync(
        ISymbol? symbol, SyntaxNode node, int maxLines, CancellationToken ct)
    {
        FileLinePositionSpan span = node.GetLocation().GetLineSpan();
        int startLine = span.StartLinePosition.Line + 1;
        int endLine = span.EndLinePosition.Line + 1;
        int totalLines = endLine - startLine + 1;

        if (symbol is INamedTypeSymbol type && IsSkeletonType(type) && totalLines > maxLines)
        {
            string skeleton = await SkeletonGenerator.GenerateTypeSkeletonAsync(type, maxLines * 90, ct)
                .ConfigureAwait(false);
            if (!string.IsNullOrWhiteSpace(skeleton))
                return (skeleton, endLine);
        }

        return await FormatNodeBodyAsync(node, maxLines, ct).ConfigureAwait(false);
    }

    private static async Task<(string Body, int EndLine)> FormatNodeBodyAsync(
        SyntaxNode node, int maxLines, CancellationToken ct)
    {
        FileLinePositionSpan span = node.GetLocation().GetLineSpan();
        int startLine = span.StartLinePosition.Line + 1;
        int endLine = span.EndLinePosition.Line + 1;
        SourceText text = await node.SyntaxTree.GetTextAsync(ct).ConfigureAwait(false);
        return (FormatNumberedWindow(text, startLine, endLine, maxLines), endLine);
    }

    private static string FormatNumberedWindow(SourceText text, int startLine1, int endLine1, int maxLines)
    {
        int total = text.Lines.Count;
        if (total == 0) return string.Empty;
        int start = Math.Clamp(startLine1, 1, total);
        int end = Math.Clamp(endLine1, start, total);
        int shownEnd = Math.Min(end, start + Math.Max(maxLines, 1) - 1);
        var sb = new StringBuilder();
        for (int line = start; line <= shownEnd; line++)
            sb.Append(line).Append(": ").Append(text.Lines[line - 1].ToString()).Append('\n');
        if (shownEnd < end)
            sb.Append("// ... (+").Append(end - shownEnd).Append(" lines)\n");
        return sb.ToString();
    }

    private async Task<SourceText?> GetCachedSourceTextAsync(
        string relPath, Dictionary<string, SourceText?> cache, CancellationToken ct)
    {
        if (cache.TryGetValue(relPath, out SourceText? cached))
            return cached;
        Document? doc = FindDocument(relPath);
        SourceText? text = doc is null ? null : await doc.GetTextAsync(ct).ConfigureAwait(false);
        cache[relPath] = text;
        return text;
    }

    private static Dictionary<string, object?> ToMutableMap(object item)
    {
        if (item is Dictionary<string, object?> existing)
            return new Dictionary<string, object?>(existing, StringComparer.Ordinal);
        var map = new Dictionary<string, object?>(StringComparer.Ordinal);
        foreach (System.Reflection.PropertyInfo prop in item.GetType().GetProperties())
            map[JsonNamingPolicy.CamelCase.ConvertName(prop.Name)] = prop.GetValue(item);
        return map;
    }

    private static int[] ExtractCallSiteLineNumbers(Dictionary<string, object?> dict, int fallbackLine)
    {
        if (dict.TryGetValue("calls", out object? callsObj) && callsObj is IEnumerable<string> calls)
        {
            var nums = new List<int>(2);
            foreach (string entry in calls)
            {
                int colon = entry.IndexOf(':', StringComparison.Ordinal);
                if (colon > 0 && int.TryParse(entry[..colon], System.Globalization.NumberStyles.Integer,
                    System.Globalization.CultureInfo.InvariantCulture, out int lineNum))
                {
                    nums.Add(lineNum);
                    if (nums.Count >= 2) break;
                }
            }
            if (nums.Count > 0) return [.. nums];
        }
        return [fallbackLine];
    }

    internal static string FormatCompactSymbolSignature(SymbolRecord record)
    {
        string acc = FormatAccessibility(record.Accessibility);
        string mods = record.Modifiers.Length == 0 ? "" : string.Join(' ', record.Modifiers) + " ";
        if (record.Kind == nameof(SymbolKind.NamedType))
        {
            string kindWord = record.TypeKind switch
            {
                "Interface" => "interface",
                "Struct" => "struct",
                "RecordStruct" => "record struct",
                "Record" => "record",
                "Enum" => "enum",
                "Delegate" => "delegate",
                _ => "class",
            };
            string bases = record.BaseTypes.Length == 0
                ? ""
                : " : " + string.Join(", ", record.BaseTypes.Where(b => !b.StartsWith("T:", StringComparison.Ordinal))
                    .Select(ShortTypeDisplay).Distinct(StringComparer.Ordinal).Take(3));
            string memberNote = record.MemberCount > 0 ? $" ({record.MemberCount} members)" : "";
            return $"{acc}{mods}{kindWord} {record.Name}{bases}{memberNote}".Trim();
        }

        if (record.Kind == nameof(SymbolKind.Method))
        {
            string ret = string.IsNullOrEmpty(record.ReturnType) ? "" : ShortTypeDisplay(record.ReturnType) + " ";
            string shortDisplay = ShortenQualifiedDisplay(record.DisplayName);
            return $"{acc}{mods}{ret}{shortDisplay}".Trim();
        }

        return $"{acc}{mods}{ShortenQualifiedDisplay(record.DisplayName)}".Trim();
    }

    internal static string[]? CollectTypeMembersFromSnapshot(SymbolRecord typeRecord, IndexSnapshot snapshot, int maxMembers = 20)
    {
        if (typeRecord.Kind != nameof(SymbolKind.NamedType)) return null;
        string[] members = snapshot.AllSymbols
            .Where(s => s.Kind != nameof(SymbolKind.NamedType) &&
                string.Equals(s.ContainingTypeName, typeRecord.Name, StringComparison.Ordinal) &&
                string.Equals(s.File, typeRecord.File, StringComparison.OrdinalIgnoreCase) &&
                s.StartLine >= typeRecord.StartLine && s.EndLine <= typeRecord.EndLine)
            .OrderBy(s => s.StartLine)
            .Select(FormatCompactSymbolSignature)
            .Distinct(StringComparer.Ordinal)
            .Take(maxMembers)
            .ToArray();
        return members.Length == 0 ? null : members;
    }

    internal async Task<string[]?> CollectPositionalTypeParametersAsync(SymbolRecord typeRecord, CancellationToken ct)
    {
        if (typeRecord.Kind != nameof(SymbolKind.NamedType)) return null;
        Document? doc = FindDocument(typeRecord.File);
        if (doc is null) return null;
        SyntaxNode? root = await doc.GetSyntaxRootAsync(ct).ConfigureAwait(false);
        if (root is null) return null;
        TypeDeclarationSyntax? typeNode = root.DescendantNodes()
            .OfType<TypeDeclarationSyntax>()
            .FirstOrDefault(t => string.Equals(t.Identifier.ValueText, typeRecord.Name, StringComparison.Ordinal) &&
                t.GetLocation().GetLineSpan().StartLinePosition.Line + 1 == typeRecord.StartLine);
        if (typeNode?.ParameterList is not { Parameters.Count: > 0 } plist)
            return null;
        return plist.Parameters
            .Take(20)
            .Select(p => p.ToString().Trim())
            .ToArray();
    }

    private static string FormatAccessibility(string accessibility) => accessibility switch
    {
        "Public" => "public ",
        "Internal" => "internal ",
        "Protected" => "protected ",
        "ProtectedOrInternal" => "protected internal ",
        "Private" => "private ",
        _ => "",
    };

    private static string ShortTypeDisplay(string typeName)
    {
        int generic = typeName.IndexOf('<', StringComparison.Ordinal);
        if (generic >= 0)
        {
            string head = ShortTypeDisplay(typeName[..generic]);
            return head + typeName[generic..];
        }
        int dot = typeName.LastIndexOf('.');
        return dot >= 0 && dot + 1 < typeName.Length ? typeName[(dot + 1)..] : typeName;
    }

    private static string ShortenQualifiedDisplay(string displayName)
    {
        int paren = displayName.IndexOf('(', StringComparison.Ordinal);
        string head = paren >= 0 ? displayName[..paren] : displayName;
        string tail = paren >= 0 ? displayName[paren..] : "";
        string[] segs = head.Split('.');
        string shortHead = segs.Length <= 2 ? head : $"{segs[^2]}.{segs[^1]}";
        return shortHead + tail;
    }
}
