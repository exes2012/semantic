#pragma warning disable CA1502, CA1506 // Symbol search evaluates flat precomputed filters on DocumentIndexStore records.
using Semantic.Core.Analysis;
using Semantic.Core.Indexing;

namespace Semantic.Core;

public sealed partial class WorkspaceHost
{
    private async Task<(ResultPage<SymbolHit>? Page, string? Error)> SearchSymbolsAsync(string query,
        JsonElement? arguments, int offset, int limit, CancellationToken ct)
    {
        SymbolSearchOptions? options = SymbolSearchOptions.Parse(arguments, query, out string? error);
        if (error is not null) return (null, error);
        if (options!.Project is string projectName && !CurrentSolution.Projects.Any(project =>
                string.Equals(project.Name, projectName, StringComparison.OrdinalIgnoreCase)))
        {
            return (null, $"No project named '{projectName}'. Projects: " +
                string.Join(", ", CurrentSolution.Projects.Select(project => project.Name).Distinct().Order()) + ".");
        }

        IndexSnapshot snapshot = await GetIndexSnapshotAsync(ct).ConfigureAwait(false);
        var seenDocIds = new HashSet<string>(StringComparer.Ordinal);
        var candidates = new List<(SymbolHit Hit, int Score, int PathDepth)>();

        foreach (SymbolRecord record in snapshot.AllSymbols)
        {
            if (!MatchesRecordName(record, options, query)) continue;
            if (!MatchesRecordFilters(record, options)) continue;
            if (!seenDocIds.Add(record.DocId)) continue;

            int score = SymbolNameScore(record.Name, query);
            if (!IsTestPath(record.File)) score += 10;
            if (IsMigrationPath(record.File) && !query.Contains("migration", StringComparison.OrdinalIgnoreCase))
                score -= 200;
            int depth = record.File.Count(c => c is '/' or '\\');
            string[]? parts = snapshot.PartFilesByDocId.GetValueOrDefault(record.DocId);
            string sig = FormatCompactSymbolSignature(record);
            candidates.Add((new SymbolHit(record.Handle, record.DocId, record.Kind, record.DisplayName,
                record.File, record.StartLine, parts, Signature: sig, EndLine: record.EndLine), score, depth));
        }

        List<SymbolHit> all = candidates
            .OrderByDescending(candidate => candidate.Score)
            .ThenBy(candidate => candidate.PathDepth)
            .ThenBy(candidate => candidate.Hit.File, StringComparer.OrdinalIgnoreCase)
            .ThenBy(candidate => candidate.Hit.Name, StringComparer.OrdinalIgnoreCase)
            .Select(candidate => candidate.Hit)
            .ToList();

        // Only scan metadata assemblies when no source symbols match an unfiltered query.
        if (all.Count == 0 && options.NamePattern is null && arguments is not { ValueKind: JsonValueKind.Object })
        {
            all.AddRange(await FindMetadataDeclarationsAsync(query, ct).ConfigureAwait(false));
        }

        if (offset == 0 && options.NamePattern is null && options.Area)
            all = WithArea(all, query, snapshot);

        ResultPage<SymbolHit> page = ResultPage<SymbolHit>.Create(all, offset, limit);
        if (page.Items.Count > 0 && (options.IncludeMembers || (offset == 0 && page.Items.Count <= 5 && query != "*")))
        {
            page = await AttachSearchMembersAsync(page, query, options.IncludeMembers, snapshot, ct).ConfigureAwait(false);
        }

        return (page, null);
    }

    private async Task<ResultPage<SymbolHit>> AttachSearchMembersAsync(
        ResultPage<SymbolHit> page, string query, bool explicitMembers, IndexSnapshot snapshot, CancellationToken ct)
    {
        var updated = new List<SymbolHit>(page.Items.Count);
        int enriched = 0;
        string bareQuery = query.Contains('.', StringComparison.Ordinal)
            ? query[(query.LastIndexOf('.') + 1)..]
            : query;

        foreach (SymbolHit hit in page.Items)
        {
            if (enriched >= 5 || hit.Kind != nameof(SymbolKind.NamedType) ||
                !snapshot.PrimaryByDocId.TryGetValue(hit.Id, out SymbolRecord? record))
            {
                updated.Add(hit);
                continue;
            }

            if (!explicitMembers && !string.Equals(record.Name, bareQuery, StringComparison.OrdinalIgnoreCase))
            {
                updated.Add(hit);
                continue;
            }

            string[]? members = CollectTypeMembersFromSnapshot(record, snapshot);
            string[]? positional = await CollectPositionalTypeParametersAsync(record, ct).ConfigureAwait(false);
            string[]? combined = positional is null
                ? members
                : members is null
                    ? positional
                    : [.. positional, .. members.Take(15)];
            if (combined is { Length: > 0 })
            {
                updated.Add(hit with { Members = combined });
                enriched++;
            }
            else
            {
                updated.Add(hit);
            }
        }

        return page with { Items = updated };
    }

    private static bool MatchesRecordName(SymbolRecord record, SymbolSearchOptions options, string query)
    {
        if (options.NamePattern is not null)
            return options.NamePattern.IsMatch(record.Name);

        if (record.Name.Contains(query, StringComparison.OrdinalIgnoreCase))
            return true;

        return query.Contains('.') && record.DisplayName.Contains(query, StringComparison.OrdinalIgnoreCase);
    }

    private static bool MatchesRecordFilters(SymbolRecord record, SymbolSearchOptions options)
    {
        if (options.PathPattern is not null && !options.PathPattern.IsMatch(record.File.Replace('\\', '/')))
            return false;
        if (options.Project is not null && !string.Equals(record.ProjectName, options.Project, StringComparison.OrdinalIgnoreCase))
            return false;
        if (!SymbolKindFilter.MatchesRecord(record, options.SymbolKinds))
            return false;
        if (options.SymbolKinds.Count == 0 && (options.Implements ?? options.Inherits) is not null &&
            record.Kind != nameof(SymbolKind.NamedType))
            return false;
        if (options.Implements is not null && !MatchesBaseType(record.BaseTypes, options.Implements))
            return false;
        if (options.Inherits is not null && !MatchesBaseType(record.BaseTypes, options.Inherits))
            return false;
        if (options.Attribute is not null && !MatchesAttribute(record.Attributes, options.Attribute))
            return false;
        if (options.Accessibility.Count > 0 && !options.Accessibility.Contains(record.Accessibility))
            return false;
        if (options.Modifiers.Count > 0 && options.Modifiers.Any(m => !record.Modifiers.Contains(m, StringComparer.OrdinalIgnoreCase)))
            return false;
        if (options.Returns is not null && (record.ReturnType is null ||
            !string.Equals(record.ReturnType, options.Returns, StringComparison.Ordinal)))
            return false;
        if (options.ParameterType is not null &&
            !record.ParamTypes.Any(p => string.Equals(p, options.ParameterType, StringComparison.Ordinal)))
            return false;
        return true;
    }

    private static bool MatchesBaseType(string[] baseTypes, string filter)
    {
        bool bareFilter = !filter.Contains('.', StringComparison.Ordinal);
        foreach (string entry in baseTypes)
        {
            if (string.Equals(entry, filter, StringComparison.Ordinal)) return true;
            if (entry.EndsWith("." + filter, StringComparison.Ordinal)) return true;
            if (bareFilter && string.Equals(ShortName(entry), filter, StringComparison.Ordinal)) return true;
        }
        return false;
    }

    private static bool MatchesAttribute(string[] attributes, string requested)
    {
        string normalized = requested.EndsWith("Attribute", StringComparison.Ordinal) ? requested[..^9] : requested;
        foreach (string attr in attributes)
        {
            if (string.Equals(attr, requested, StringComparison.Ordinal) ||
                string.Equals(attr, normalized, StringComparison.Ordinal))
                return true;
        }
        return false;
    }

    private static string ShortName(string displayName)
    {
        string head = displayName.Split('(')[0];
        int generic = head.IndexOf('<', StringComparison.Ordinal);
        if (generic >= 0) head = head[..generic];
        int backtick = head.IndexOf('`', StringComparison.Ordinal);
        if (backtick >= 0) head = head[..backtick];
        return head[(head.LastIndexOf('.') + 1)..];
    }

    private static int SymbolNameScore(string name, string query)
    {
        if (string.Equals(name, query, StringComparison.OrdinalIgnoreCase)) return 300;
        if (name.StartsWith(query, StringComparison.OrdinalIgnoreCase)) return 200;
        return name.Contains(query, StringComparison.OrdinalIgnoreCase) ? 100 : 0;
    }

    private static bool IsTestPath(string path) => path.Contains("/test", StringComparison.OrdinalIgnoreCase) ||
        path.Contains("\\test", StringComparison.OrdinalIgnoreCase);

    private static bool IsMigrationPath(string path) => path.Contains("/migrations", StringComparison.OrdinalIgnoreCase) ||
        path.Contains("\\migrations", StringComparison.OrdinalIgnoreCase);

    private sealed record SymbolSearchOptions(
        Regex? NamePattern,
        Regex? PathPattern,
        string? Project,
        IReadOnlySet<string> SymbolKinds,
        string? Implements,
        string? Inherits,
        string? Attribute,
        IReadOnlySet<string> Accessibility,
        IReadOnlySet<string> Modifiers,
        string? Returns,
        string? ParameterType,
        bool Area,
        bool IncludeMembers)
    {
        private static readonly HashSet<string> _keys = new(StringComparer.OrdinalIgnoreCase)
        {
            "name", "symbolKinds", "project", "path", "implements", "inherits", "withAttribute",
            "accessibility", "modifiers", "returns", "hasParameterOfType", "area", "include",
        };

        public static SymbolSearchOptions Parse(JsonElement? arguments, string query, out string? error)
        {
            error = null;
            JsonElement value = arguments ?? default;
            if (value.ValueKind is JsonValueKind.Undefined or JsonValueKind.Null)
            {
                return new SymbolSearchOptions(
                    query.IndexOfAny(['*', '?']) >= 0 ? Glob(query, path: false) : null,
                    null, null, new HashSet<string>(StringComparer.Ordinal), null, null, null,
                    new HashSet<string>(StringComparer.OrdinalIgnoreCase),
                    new HashSet<string>(StringComparer.OrdinalIgnoreCase),
                    null, null, false, false);
            }
            if (value.ValueKind != JsonValueKind.Object)
            {
                error = "search(kind='symbol') arguments must be a JSON object.";
                return null!;
            }
            string? unknown = value.EnumerateObject().Select(property => property.Name)
                .FirstOrDefault(name => !_keys.Contains(name));
            if (unknown is not null)
            {
                error = $"Unknown symbol search filter '{unknown}'.";
                return null!;
            }
            string? name = StringValue(value, "name");
            name ??= query.IndexOfAny(['*', '?']) >= 0 ? query : null;
            if ((StringValue(value, "implements") ?? StringValue(value, "inherits")) is string baseType &&
                string.Equals(baseType.Split('.')[^1], (name ?? query).Split('.')[^1], StringComparison.OrdinalIgnoreCase))
            {
                name = "*";
            }
            if (name is null && query.Trim().Contains(' ', StringComparison.Ordinal) && value.EnumerateObject().Any())
                name = "*";
            Regex? namePattern = name is null ? null : Glob(name, path: false);
            Regex? pathPattern = StringValue(value, "path") is string path ? Text.TextQuery.PathGlob(path) : null;
            HashSet<string> symbolKinds = StringArray(value, "symbolKinds");
            if (SymbolKindFilter.Validate(symbolKinds) is string kindError)
            {
                error = kindError;
                return null!;
            }
            HashSet<string> accessibility = StringArray(value, "accessibility");
            HashSet<string> modifiers = StringArray(value, "modifiers");
            bool area = value.TryGetProperty("area", out JsonElement areaValue) && areaValue.ValueKind == JsonValueKind.True;
            string? includeArg = StringValue(value, "include");
            bool includeMembers = string.Equals(includeArg, "members", StringComparison.OrdinalIgnoreCase) ||
                string.Equals(includeArg, "body", StringComparison.OrdinalIgnoreCase);
            return new SymbolSearchOptions(namePattern, pathPattern, StringValue(value, "project"), symbolKinds,
                StringValue(value, "implements"), StringValue(value, "inherits"), StringValue(value, "withAttribute"),
                accessibility, modifiers, StringValue(value, "returns"), StringValue(value, "hasParameterOfType"), area, includeMembers);
        }

        private static string? StringValue(JsonElement value, string property) =>
            value.TryGetProperty(property, out JsonElement item) && item.ValueKind == JsonValueKind.String ? item.GetString() : null;

        private static HashSet<string> StringArray(JsonElement value, string property)
        {
            if (!value.TryGetProperty(property, out JsonElement item) || item.ValueKind != JsonValueKind.Array)
                return new HashSet<string>(StringComparer.OrdinalIgnoreCase);
            return item.EnumerateArray().Where(element => element.ValueKind == JsonValueKind.String)
                .Select(element => element.GetString()!).ToHashSet(StringComparer.OrdinalIgnoreCase);
        }

        private static Regex Glob(string pattern, bool path)
        {
            string normalized = path ? pattern.Replace('\\', '/') : pattern;
            var builder = new StringBuilder("^");
            for (int index = 0; index < normalized.Length; index++)
            {
                char character = normalized[index];
                if (character == '*' && index + 1 < normalized.Length && normalized[index + 1] == '*')
                {
                    builder.Append(".*");
                    index++;
                }
                else if (character == '*') builder.Append(path ? "[^/]*" : ".*");
                else if (character == '?') builder.Append('.');
                else builder.Append(Regex.Escape(character.ToString()));
            }
            builder.Append('$');
            return new Regex(builder.ToString(), RegexOptions.IgnoreCase | RegexOptions.CultureInvariant);
        }
    }
}
