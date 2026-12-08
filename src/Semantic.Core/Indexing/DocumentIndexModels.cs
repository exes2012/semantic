namespace Semantic.Core.Indexing;

/// <summary>Flat, Roslyn-free symbol declaration record stored per document and cached on disk.</summary>
internal sealed record SymbolRecord(
    string DocId,
    string Handle,
    string Name,
    string DisplayName,
    string Kind,
    string TypeKind,
    string ContainingTypeName,
    bool IsTopLevelType,
    int MemberCount,
    string File,
    int StartLine,
    int EndLine,
    string Accessibility,
    string[] Modifiers,
    string[] BaseTypes,
    string[] Attributes,
    string? ReturnType,
    string[] ParamTypes,
    string ProjectName,
    string ProjectId,
    string DocumentId);

/// <summary>Flat caller-to-callee edge identified by Roslyn documentation comment IDs.</summary>
internal sealed record CallEdge(string CallerDocId, string CalleeDocId);

/// <summary>Per-document flat semantic index entry (retains zero ISymbol or SyntaxNode references).</summary>
internal sealed record DocumentIndexEntry(
    string RelativePath,
    string ProjectName,
    string ContentHash,
    string PublicSignatureHash,
    SymbolRecord[] Symbols,
    CallEdge[] CallEdges,
    string CompilationFingerprint = "");

/// <summary>Immutable lookup snapshot derived from per-document index entries.</summary>
internal sealed class IndexSnapshot
{
    public static IndexSnapshot Empty { get; } = new(
        Array.Empty<SymbolRecord>(),
        new Dictionary<string, SymbolRecord>(StringComparer.Ordinal),
        new Dictionary<string, string[]>(StringComparer.Ordinal),
        new Dictionary<string, (ProjectId ProjectId, DocumentId DocumentId)>(StringComparer.Ordinal),
        new Dictionary<string, string>(StringComparer.Ordinal),
        new Dictionary<string, string[]>(StringComparer.Ordinal),
        new Dictionary<string, string[]>(StringComparer.Ordinal));

    public IndexSnapshot(
        IReadOnlyList<SymbolRecord> allSymbols,
        IReadOnlyDictionary<string, SymbolRecord> primaryByDocId,
        IReadOnlyDictionary<string, string[]> partFilesByDocId,
        IReadOnlyDictionary<string, (ProjectId ProjectId, DocumentId DocumentId)> docIdLocations,
        IReadOnlyDictionary<string, string> handleToDocId,
        IReadOnlyDictionary<string, string[]> callers,
        IReadOnlyDictionary<string, string[]> callees)
    {
        AllSymbols = allSymbols;
        PrimaryByDocId = primaryByDocId;
        PartFilesByDocId = partFilesByDocId;
        DocIdLocations = docIdLocations;
        HandleToDocId = handleToDocId;
        Callers = callers;
        Callees = callees;
    }

    public IReadOnlyList<SymbolRecord> AllSymbols { get; }
    public IReadOnlyDictionary<string, SymbolRecord> PrimaryByDocId { get; }
    public IReadOnlyDictionary<string, string[]> PartFilesByDocId { get; }
    public IReadOnlyDictionary<string, (ProjectId ProjectId, DocumentId DocumentId)> DocIdLocations { get; }
    public IReadOnlyDictionary<string, string> HandleToDocId { get; }
    public IReadOnlyDictionary<string, string[]> Callers { get; }
    public IReadOnlyDictionary<string, string[]> Callees { get; }
}
