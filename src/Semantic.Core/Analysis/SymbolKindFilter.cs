using Semantic.Core.Indexing;

namespace Semantic.Core.Analysis;

/// <summary>
/// Matches the <c>symbolKinds</c> filter of symbol search. Accepts C# words (<c>class</c>, <c>interface</c>,
/// <c>record</c>) as well as Roslyn <see cref="SymbolKind"/> names (<c>NamedType</c>, <c>Method</c>).
/// </summary>
public static class SymbolKindFilter
{
    private static readonly string[] _words =
    [
        "class", "interface", "struct", "enum", "record", "delegate", "type", "method", "constructor",
        "property", "field", "event", "namespace", "local", "parameter",
    ];

    /// <summary>Kinds the filter accepts that are neither a C# word nor a <see cref="SymbolKind"/> name.</summary>
    /// <param name="kinds">Requested kinds.</param>
    /// <returns>An error naming the accepted kinds, or <see langword="null"/> when every kind is known.</returns>
    public static string? Validate(IEnumerable<string> kinds)
    {
        string[] unknown = kinds.Where(kind => !_words.Contains(kind, StringComparer.OrdinalIgnoreCase) &&
            !Enum.TryParse<SymbolKind>(kind, ignoreCase: true, out _)).ToArray();
        return unknown.Length == 0 ? null
            : $"Unknown symbolKinds {string.Join(", ", unknown.Select(kind => $"'{kind}'"))}. Use: {string.Join(", ", _words)}.";
    }

    /// <summary>Whether the symbol is one of the requested kinds.</summary>
    /// <param name="symbol">Candidate symbol.</param>
    /// <param name="kinds">Requested kinds, case-insensitive.</param>
    /// <returns><see langword="true"/> when no kind is requested or one matches.</returns>
    public static bool Matches(ISymbol symbol, IReadOnlySet<string> kinds) =>
        kinds.Count == 0 || kinds.Any(kind => Matches(symbol, kind));

    /// <summary>Whether a flat indexed symbol record matches the requested kinds.</summary>
    internal static bool MatchesRecord(SymbolRecord record, IReadOnlySet<string> kinds) =>
        kinds.Count == 0 || kinds.Any(kind => MatchesRecord(record, kind));

    private static bool Matches(ISymbol symbol, string kind)
    {
        if (string.Equals(symbol.Kind.ToString(), kind, StringComparison.OrdinalIgnoreCase)) return true;
        return kind.ToLowerInvariant() switch
        {
            "type" => symbol is INamedTypeSymbol,
            "class" => symbol is INamedTypeSymbol { TypeKind: TypeKind.Class },
            "interface" => symbol is INamedTypeSymbol { TypeKind: TypeKind.Interface },
            "struct" => symbol is INamedTypeSymbol { TypeKind: TypeKind.Struct },
            "enum" => symbol is INamedTypeSymbol { TypeKind: TypeKind.Enum },
            "delegate" => symbol is INamedTypeSymbol { TypeKind: TypeKind.Delegate },
            "record" => symbol is INamedTypeSymbol { IsRecord: true },
            "constructor" => symbol is IMethodSymbol { MethodKind: MethodKind.Constructor or MethodKind.StaticConstructor },
            _ => false,
        };
    }

    private static bool MatchesRecord(SymbolRecord record, string kind)
    {
        if (string.Equals(record.Kind, kind, StringComparison.OrdinalIgnoreCase)) return true;
        return kind.ToLowerInvariant() switch
        {
            "type" => string.Equals(record.Kind, nameof(SymbolKind.NamedType), StringComparison.Ordinal),
            "class" => record.TypeKind is "Class" or "Record",
            "interface" => record.TypeKind == "Interface",
            "struct" => record.TypeKind is "Struct" or "RecordStruct",
            "enum" => record.TypeKind == "Enum",
            "delegate" => record.TypeKind == "Delegate",
            "record" => record.TypeKind is "Record" or "RecordStruct",
            "constructor" => record.TypeKind == "Constructor",
            _ => false,
        };
    }
}
