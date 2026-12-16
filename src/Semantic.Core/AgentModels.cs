using System.Text.Json.Serialization;

namespace Semantic.Core;

/// <summary>Request envelope accepted by the semantic workspace host.</summary>
/// <param name="Action">Workspace or build action name.</param>
/// <param name="Target">Symbol, file, or transaction target.</param>
/// <param name="Query">Search query or context task.</param>
/// <param name="Kind">Optional search kind.</param>
/// <param name="View">Requested read view or verification level.</param>
/// <param name="Scope">Optional search or diagnostic scope.</param>
/// <param name="Operation">Refactoring operation name.</param>
/// <param name="Profile">Cleanup profile name.</param>
/// <param name="Mode">Preview or commit execution mode.</param>
/// <param name="Configuration">Solution configuration.</param>
/// <param name="SinceVersion">Version boundary for incremental reads.</param>
/// <param name="Budget">Maximum response token budget.</param>
/// <param name="Limit">Maximum number of returned items.</param>
/// <param name="Offset">Result-page offset.</param>
/// <param name="Depth">Traversal depth.</param>
/// <param name="Arguments">Operation-specific JSON arguments.</param>
/// <param name="Collection">Optional verification collection to continue.</param>
public sealed record AgentRequest(
    string? Action = null,
    string? Target = null,
    string? Query = null,
    string? Kind = null,
    string? View = null,
    string? Scope = null,
    string? Operation = null,
    string? Profile = null,
    string? Mode = null,
    string? Configuration = null,
    string? SinceVersion = null,
    int? Budget = null,
    int? Limit = null,
    int? Offset = null,
    int? Depth = null,
    JsonElement? Arguments = null,
    string? Collection = null);

/// <summary>Helper for normalizing file line-range targets.</summary>
/// <param name="Target">File or symbol target.</param>
/// <param name="View">Requested projection.</param>
/// <param name="Budget">Maximum response size.</param>
/// <param name="SinceVersion">Optional incremental version.</param>
/// <param name="Limit">Maximum number of returned items for a paged view.</param>
/// <param name="Offset">Zero-based offset for a paged view.</param>
/// <param name="Arguments">Optional view arguments.</param>
/// <param name="Depth">Traversal depth of callers/callees/impact.</param>
public sealed record ReadRequest(string Target, string? View = null, int? Budget = null, string? SinceVersion = null,
    int? Limit = null, int? Offset = null, JsonElement? Arguments = null, int? Depth = null)
{
    /// <summary>Folds top-level <c>startLine</c>/<c>endLine</c> parameters into a "path:start-end" target.</summary>
    /// <param name="target">File target.</param>
    /// <param name="startLine">First line, 1-based.</param>
    /// <param name="endLine">Last line; defaults to 60 lines after the first.</param>
    public static string WithLines(string? target, int? startLine, int? endLine)
    {
        string file = target ?? string.Empty;
        if (startLine is not int start || file.Length == 0) return file;
        start = Math.Max(1, start);
        return $"{file}:{start}-{Math.Max(start, endLine ?? start + 59)}";
    }
}

/// <summary>Result returned by an agent operation.</summary>
/// <param name="Status">Machine-readable status (<c>ok</c>, <c>error</c>, <c>unchanged</c>, <c>applied</c>, <c>undone</c>).</param>
/// <param name="Summary">Human-readable summary.</param>
/// <param name="Data">Operation-specific payload.</param>
/// <param name="Version">Current solution version.</param>
/// <param name="Artifact">Optional artifact handle.</param>
/// <param name="Next">Suggested follow-up actions.</param>
/// <param name="Degraded">Whether the result came from degraded analysis.</param>
public sealed record AgentResult(
    string Status,
    string Summary,
    object? Data = null,
    VersionStamp? Version = null,
    string? Artifact = null,
    IReadOnlyList<string>? Next = null,
    bool Degraded = false)
{
    /// <summary>Creates an error result with optional recovery actions.</summary>
    /// <param name="message">Error message.</param>
    /// <param name="next">Suggested recovery actions.</param>
    public static AgentResult Error(string message, params string[] next) =>
        new("error", message, Next: next.Length == 0 ? null : next);

    /// <summary>Adds follow-up actions to a result, ignoring empty input.</summary>
    /// <param name="actions">Concrete calls the agent can make next.</param>
    /// <returns>The result carrying the suggestions.</returns>
    public AgentResult WithNext(params string[] actions) =>
        actions.Length == 0 ? this : this with { Next = actions };
}

/// <summary>Monotonic version stamp for solution, document, and symbol state.</summary>
/// <param name="Solution">Solution epoch.</param>
/// <param name="Document">Optional document version.</param>
/// <param name="Symbol">Optional symbol version.</param>
public sealed record VersionStamp(long Solution, string? Document = null, string? Symbol = null);

/// <summary>A page of results that makes total size and truncation explicit.</summary>
/// <param name="Items">Items returned in this page.</param>
/// <param name="Returned">Number of returned items.</param>
/// <param name="Total">Total matching items.</param>
/// <param name="Truncated">Whether more items exist.</param>
/// <param name="NextOffset">Offset for the next page.</param>
/// <param name="TruncationReason">Reason for budget truncation.</param>
[JsonConverter(typeof(ResultPageJsonConverterFactory))]
public sealed record ResultPage<T>(IReadOnlyList<T> Items, int Returned, int Total, bool Truncated,
    int? NextOffset = null, string? TruncationReason = null)
    : IReadOnlyList<T>
{
    internal static ResultPage<T> Create(IReadOnlyList<T> all, int offset, int limit)
    {
        int start = Math.Clamp(offset, 0, all.Count);
        int count = Math.Min(Math.Max(limit, 1), all.Count - start);
        T[] items = all.Skip(start).Take(count).ToArray();
        bool truncated = start + items.Length < all.Count;
        return new ResultPage<T>(items, items.Length, all.Count, truncated,
            truncated ? start + items.Length : null);
    }

    internal ResultPage<T> WithBudget(IReadOnlyList<T> items, string reason)
    {
        int start = NextOffset is null ? Math.Max(0, Total - Returned) : NextOffset.Value - Returned;
        int next = start + items.Count;
        return this with
        {
            Items = items,
            Returned = items.Count,
            Truncated = true,
            NextOffset = next < Total ? next : null,
            TruncationReason = reason,
        };
    }

    internal ResultPage<T> FitBudget(int maxChars)
    {
        for (int count = Items.Count; count > 1; count = Math.Max(1, count / 2))
        {
            ResultPage<T> candidate = WithBudget(Items.Take(count).ToArray(), "response budget");
            if (JsonSerializer.Serialize(candidate).Length <= maxChars) return candidate;
        }
        if (Items.Count == 0) return WithBudget(Array.Empty<T>(), "response budget");
        return WithBudget([Items[0]], "single item exceeds budget");
    }

    /// <summary>Gets the number of items in this page.</summary>
    public int Count => Items.Count;
    /// <summary>Gets an item by page-relative index.</summary>
    public T this[int index] => Items[index];
    /// <summary>Enumerates the page items.</summary>
    public IEnumerator<T> GetEnumerator() => Items.GetEnumerator();
    System.Collections.IEnumerator System.Collections.IEnumerable.GetEnumerator() => GetEnumerator();
}

internal sealed class ResultPageJsonConverterFactory : JsonConverterFactory
{
    public override bool CanConvert(Type typeToConvert) => typeToConvert.IsGenericType &&
        typeToConvert.GetGenericTypeDefinition() == typeof(ResultPage<>);

    public override JsonConverter CreateConverter(Type typeToConvert, JsonSerializerOptions options)
    {
        Type itemType = typeToConvert.GetGenericArguments()[0];
        return (JsonConverter)Activator.CreateInstance(typeof(ResultPageJsonConverter<>).MakeGenericType(itemType))!;
    }
}

internal sealed class ResultPageJsonConverter<T> : JsonConverter<ResultPage<T>>
{
    public override ResultPage<T> Read(ref Utf8JsonReader reader, Type typeToConvert, JsonSerializerOptions options)
    {
        using JsonDocument document = JsonDocument.ParseValue(ref reader);
        JsonElement root = document.RootElement;
        IReadOnlyList<T> items = root.GetProperty("items").Deserialize<IReadOnlyList<T>>(options) ?? Array.Empty<T>();
        return new ResultPage<T>(items,
            root.GetProperty("returned").GetInt32(),
            root.GetProperty("total").GetInt32(),
            root.GetProperty("truncated").GetBoolean(),
            root.TryGetProperty("nextOffset", out JsonElement next) && next.ValueKind != JsonValueKind.Null
                ? next.GetInt32() : null,
            root.TryGetProperty("truncationReason", out JsonElement reason) && reason.ValueKind != JsonValueKind.Null
                ? reason.GetString() : null);
    }

    public override void Write(Utf8JsonWriter writer, ResultPage<T> value, JsonSerializerOptions options)
    {
        writer.WriteStartObject();
        writer.WritePropertyName("items");
        JsonSerializer.Serialize(writer, value.Items, options);
        writer.WriteNumber("returned", value.Returned);
        writer.WriteNumber("total", value.Total);
        writer.WriteBoolean("truncated", value.Truncated);
        if (value.NextOffset is int nextOffset) writer.WriteNumber("nextOffset", nextOffset);
        if (value.TruncationReason is not null) writer.WriteString("truncationReason", value.TruncationReason);
        writer.WriteEndObject();
    }
}

/// <summary>Compact symbol search result.</summary>
/// <param name="Handle">Stable compact symbol handle.</param>
/// <param name="Id">Roslyn symbol identifier.</param>
/// <param name="Kind">Symbol kind.</param>
/// <param name="Name">Symbol display name.</param>
/// <param name="File">Containing file.</param>
/// <param name="Line">Declaration line.</param>
/// <param name="Parts">Every file of a partial type declared in more than one file; null otherwise.</param>
/// <param name="Area">Other files of the folder, attached to the first exactly named type hit.</param>
/// <param name="Signature">Compact declaration signature (modifiers, return type, parameters or base types).</param>
/// <param name="Members">Optional compact member signatures for matched types.</param>
/// <param name="EndLine">Optional 1-based declaration end line.</param>
public sealed record SymbolHit(
    string Handle,
    string Id,
    string Kind,
    string Name,
    string File,
    int Line,
    IReadOnlyList<string>? Parts = null,
    SymbolArea? Area = null,
    string? Signature = null,
    IReadOnlyList<string>? Members = null,
    int? EndLine = null);

/// <summary>The folder around a found type.</summary>
/// <param name="Dir">Folder, relative to the solution.</param>
/// <param name="Files">Other files of the folder (file name only) with their top-level types.</param>
/// <param name="More">Files left out of <paramref name="Files"/>; null when none were.</param>
public sealed record SymbolArea(string Dir, IReadOnlyList<AreaFile> Files, int? More);

/// <summary>One file of a <see cref="SymbolArea"/>.</summary>
/// <param name="File">File name.</param>
/// <param name="Types">Top-level types, as "Name (kind, N members)" or "Name (delegate)".</param>
public sealed record AreaFile(string File, IReadOnlyList<string> Types);

/// <summary>Reference occurrence returned by semantic search.</summary>
/// <param name="File">Containing file.</param>
/// <param name="Line">Reference line.</param>
/// <param name="Text">Source text at the occurrence.</param>
/// <param name="ContainingHandle">Containing symbol handle.</param>
/// <param name="ContainingSymbol">Containing symbol display name.</param>
/// <param name="Context">Optional surrounding source lines when include='context'.</param>
/// <param name="Body">Optional enclosing member body when include='body'.</param>
/// <param name="EndLine">Optional 1-based end line when include='body'.</param>
public sealed record ReferenceHit(
    string File,
    int Line,
    string Text,
    string? ContainingHandle,
    string? ContainingSymbol,
    string? Context = null,
    string? Body = null,
    int? EndLine = null);

/// <summary>Preview of a transactional refactoring.</summary>
/// <param name="Transaction">Transaction token.</param>
/// <param name="Operation">Operation name.</param>
/// <param name="FilesChanged">Number of changed files.</param>
/// <param name="Files">Changed file paths.</param>
/// <param name="Diff">Unified diff lines.</param>
/// <param name="Summary">Preview summary.</param>
/// <param name="Evidence">Optional semantic receipt.</param>
/// <param name="AddedImports">Optional namespaces auto-imported during preview.</param>
/// <param name="AmbiguousImports">Optional unresolved ambiguous symbol import candidates.</param>
public sealed record RefactorPreview(
    string Transaction,
    string Operation,
    int FilesChanged,
    IReadOnlyList<string> Files,
    IReadOnlyList<string> Diff,
    string Summary,
    SemanticReceipt? Evidence = null,
    IReadOnlyList<string>? AddedImports = null,
    IReadOnlyList<string>? AmbiguousImports = null);

/// <summary>Semantic evidence attached to a prepared or applied edit.</summary>
/// <param name="ChangedLines">Number of changed lines.</param>
/// <param name="AddedDeclarations">Added declarations.</param>
/// <param name="RemovedDeclarations">Removed declarations.</param>
/// <param name="Files">Affected files.</param>
public sealed record SemanticReceipt(
    int ChangedLines,
    IReadOnlyList<string> AddedDeclarations,
    IReadOnlyList<string> RemovedDeclarations,
    IReadOnlyList<string> Files);
