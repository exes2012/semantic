#pragma warning disable CA1506 // WorkspaceHost partial facet intentionally shares the host facade type.
using Semantic.Core.Indexing;

namespace Semantic.Core;

public sealed partial class WorkspaceHost
{
    private const int MaxAreaFiles = 15;

    private static List<SymbolHit> WithArea(List<SymbolHit> hits, string query, IndexSnapshot snapshot)
    {
        int index = hits.FindIndex(hit => hit.Kind == nameof(SymbolKind.NamedType)
            && string.Equals(ShortName(hit.Name), query, StringComparison.Ordinal)
            && !hit.File.StartsWith('['));
        if (index < 0) return hits;
        SymbolArea? area = BuildArea(hits[index], snapshot);
        if (area is not null) hits[index] = hits[index] with { Area = area };
        return hits;
    }

    private static SymbolArea? BuildArea(SymbolHit hit, IndexSnapshot snapshot)
    {
        string directory = DirectoryOf(hit.File);
        HashSet<string> own = new(hit.Parts ?? [hit.File], StringComparer.OrdinalIgnoreCase);
        List<AreaFile> files = CollectFolderFiles(directory, own, snapshot);
        if (files.Count == 0) return null;
        AreaFile[] listed = files.Take(MaxAreaFiles).ToArray();
        int left = files.Count - listed.Length;
        return new SymbolArea(directory, listed, left > 0 ? left : null);
    }

    private static List<AreaFile> CollectFolderFiles(string directory, HashSet<string> own, IndexSnapshot snapshot)
    {
        int prefixLength = directory.Length == 0 ? 0 : directory.Length + 1;
        var byFile = new SortedDictionary<string, List<string>>(StringComparer.OrdinalIgnoreCase);
        foreach (SymbolRecord record in snapshot.AllSymbols)
        {
            if (!record.IsTopLevelType || own.Contains(record.File)) continue;
            if (!string.Equals(DirectoryOf(record.File), directory, StringComparison.OrdinalIgnoreCase)) continue;
            if (!byFile.TryGetValue(record.File, out List<string>? types))
                byFile[record.File] = types = [];
            string description = DescribeAreaType(record);
            if (!types.Contains(description, StringComparer.Ordinal))
                types.Add(description);
        }
        return byFile.Select(pair => new AreaFile(pair.Key[prefixLength..], pair.Value.ToArray())).ToList();
    }

    private static string DescribeAreaType(SymbolRecord record)
    {
        string kind = record.TypeKind switch
        {
            "Interface" => "interface",
            "Enum" => "enum",
            "Delegate" => "delegate",
            "RecordStruct" => "record struct",
            "Struct" => "struct",
            "Record" => "record",
            _ => "class",
        };
        return record.TypeKind == "Delegate"
            ? $"{record.Name} ({kind})"
            : $"{record.Name} ({kind}, {record.MemberCount} members)";
    }

    private static string DirectoryOf(string relativeFile)
    {
        int slash = relativeFile.LastIndexOf('/');
        return slash < 0 ? "" : relativeFile[..slash];
    }
}
