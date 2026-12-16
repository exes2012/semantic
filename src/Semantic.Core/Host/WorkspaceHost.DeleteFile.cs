using System.Xml;
using Semantic.Core.Workspace;

namespace Semantic.Core;

public sealed partial class WorkspaceHost
{
    private const int MaxDeleteFileReferenceLocations = 10;

    private static readonly HashSet<string> _protectedProjectExtensions = new(StringComparer.OrdinalIgnoreCase)
    {
        ".sln", ".slnx", ".csproj", ".props", ".targets",
    };

    private static readonly HashSet<string> _removableProjectItemNames = new(StringComparer.OrdinalIgnoreCase)
    {
        "Compile", "None", "Content",
    };

    private async Task<AgentResult> PrepareOrCommitDeleteFileAsync(AgentRequest request, CancellationToken ct)
    {
        JsonElement args = request.Arguments ?? JsonDocument.Parse("{}").RootElement.Clone();
        bool force = string.Equals(Arg(args, "force"), "true", StringComparison.OrdinalIgnoreCase);

        (string? fullPath, string? validationError) = ValidateDeleteFileTarget(request.Target!);
        if (validationError is not null || fullPath is null)
            return AgentResult.Error(validationError ?? $"Invalid delete_file target: '{request.Target}'.");

        if (Degraded && !force)
            return CreateDegradedDeleteError();

        List<Document> docs = ResolveDocumentsForDelete(fullPath);
        if (!force && !Degraded && fullPath.EndsWith(".cs", StringComparison.OrdinalIgnoreCase))
        {
            List<string> externalRefs = await CollectExternalReferencesAsync(docs, fullPath, ct).ConfigureAwait(false);
            if (externalRefs.Count > 0)
                return CreateExternalReferencesError(fullPath, externalRefs);
        }

        IReadOnlyDictionary<string, string> preparedWrites = PrepareProjectFileUpdates(docs, fullPath);
        return await StageOrCommitAsync(
            "delete_file",
            Relative(fullPath),
            preparedWrites,
            [fullPath],
            request,
            args,
            ct).ConfigureAwait(false);
    }

    private AgentResult CreateDegradedDeleteError() =>
        new("error", DegradedMessage(), new { autoRestore = AutoRestore, degradedReasons = DegradedReasons() }, Degraded: true);

    private AgentResult CreateExternalReferencesError(string fullPath, List<string> externalRefs)
    {
        string[] shown = externalRefs.Take(MaxDeleteFileReferenceLocations).ToArray();
        bool truncated = externalRefs.Count > MaxDeleteFileReferenceLocations;
        string more = truncated ? " (showing first 10)" : string.Empty;
        string relPath = Relative(fullPath);
        return new AgentResult(
            "error",
            $"delete_file rejected: symbol(s) in '{relPath}' are referenced from other document(s){more}: {string.Join(", ", shown)}. Pass arguments.force=true to override.",
            new { file = relPath, locations = shown, truncated },
            new VersionStamp(SolutionEpoch));
    }

    private Dictionary<string, string> PrepareProjectFileUpdates(List<Document> docs, string fullPath)
    {
        var preparedWrites = new Dictionary<string, string>(StringComparer.OrdinalIgnoreCase);
        foreach (string csprojPath in CollectOwningProjectFiles(docs, fullPath))
        {
            if (TryRemoveExplicitProjectEntries(csprojPath, fullPath) is { } updatedXml)
                preparedWrites[csprojPath] = updatedXml;
        }
        return preparedWrites;
    }

    private (string? FullPath, string? Error) ValidateDeleteFileTarget(string rawTarget)
    {
        string trimmed = rawTarget.Trim();
        if (string.IsNullOrWhiteSpace(trimmed) || trimmed.Contains("::", StringComparison.Ordinal))
            return (null, $"delete_file requires a file path, got '{rawTarget}'.");

        string fullPath;
        try
        {
            fullPath = Path.IsPathRooted(trimmed)
                ? Path.GetFullPath(trimmed)
                : Path.GetFullPath(Path.Combine(SolutionDirectory, trimmed));
        }
        catch (Exception ex) when (ex is ArgumentException or NotSupportedException or PathTooLongException)
        {
            return (null, $"Invalid delete_file target '{rawTarget}': {ex.Message}");
        }

        string slnDirNorm = Path.TrimEndingDirectorySeparator(Path.GetFullPath(SolutionDirectory)) + Path.DirectorySeparatorChar;
        if (!fullPath.StartsWith(slnDirNorm, StringComparison.OrdinalIgnoreCase))
            return (null, $"Access denied: delete_file target '{rawTarget}' is outside solution directory.");

        if (WorkspacePathPolicy.IsUnderIgnoredSegment(fullPath, SolutionDirectory))
            return (null, $"Access denied: delete_file target '{rawTarget}' is inside an ignored directory.");

        string extension = Path.GetExtension(fullPath);
        if (_protectedProjectExtensions.Contains(extension))
            return (null, $"delete_file cannot delete solution or project manifest file '{Relative(fullPath)}'.");

        if (Directory.Exists(fullPath) || !File.Exists(fullPath))
            return (null, $"File not found for delete_file: '{rawTarget}'.");

        return (fullPath, null);
    }

    private List<Document> ResolveDocumentsForDelete(string fullPath)
    {
        SyncDocumentIfChangedOnDisk(fullPath);
        List<Document> docs = FindDocuments(fullPath);
        if (docs.Count == 0 && !Degraded && fullPath.EndsWith(".cs", StringComparison.OrdinalIgnoreCase))
        {
            ReloadFromDisk(fullPath);
            docs = FindDocuments(fullPath);
        }
        return docs;
    }

    private async Task<List<string>> CollectExternalReferencesAsync(
        List<Document> docs, string targetFullPath, CancellationToken ct)
    {
        var locations = new List<string>();
        var seenLocations = new HashSet<string>(StringComparer.OrdinalIgnoreCase);

        foreach (Document doc in docs)
        {
            List<ISymbol> declaredSymbols = await CollectDeclaredSymbolsAsync(doc, ct).ConfigureAwait(false);
            foreach (ISymbol symbol in declaredSymbols)
            {
                IEnumerable<ReferencedSymbol> found = await SymbolFinder
                    .FindReferencesAsync(symbol, CurrentSolution, ct)
                    .ConfigureAwait(false);

                foreach (ReferencedSymbol referenced in found)
                {
                    if (!IsDefinedInFile(referenced.Definition, targetFullPath))
                        continue;

                    foreach (ReferenceLocation loc in referenced.Locations)
                    {
                        if (TryFormatExternalLocation(loc, targetFullPath) is { } formatted &&
                            seenLocations.Add(formatted))
                        {
                            locations.Add(formatted);
                            if (locations.Count > MaxDeleteFileReferenceLocations)
                                return locations;
                        }
                    }
                }
            }
        }

        return locations;
    }

    private static async Task<List<ISymbol>> CollectDeclaredSymbolsAsync(Document doc, CancellationToken ct)
    {
        SyntaxNode? root = await doc.GetSyntaxRootAsync(ct).ConfigureAwait(false);
        SemanticModel? model = await doc.GetSemanticModelAsync(ct).ConfigureAwait(false);
        if (root is null || model is null)
            return [];

        var symbols = new List<ISymbol>();
        var seen = new HashSet<ISymbol>(SymbolEqualityComparer.Default);
        foreach (SyntaxNode node in root.DescendantNodes())
        {
            if (!IsDeletableFileDeclaration(node))
                continue;

            ISymbol? declared = model.GetDeclaredSymbol(node, ct);
            if (declared is null ||
                declared.Kind is SymbolKind.Namespace or SymbolKind.Local or SymbolKind.RangeVariable
                    or SymbolKind.TypeParameter or SymbolKind.Parameter)
            {
                continue;
            }

            if (seen.Add(declared))
                symbols.Add(declared);

            if (declared is INamedTypeSymbol namedType)
            {
                foreach (ISymbol member in namedType.GetMembers())
                {
                    if (member.IsImplicitlyDeclared &&
                        member is IMethodSymbol { MethodKind: MethodKind.Constructor } or IPropertySymbol &&
                        seen.Add(member))
                    {
                        symbols.Add(member);
                    }
                }
            }
        }
        return symbols;
    }

    private static bool IsDeletableFileDeclaration(SyntaxNode node) =>
        node is BaseTypeDeclarationSyntax
            or DelegateDeclarationSyntax
            or BaseMethodDeclarationSyntax
            or PropertyDeclarationSyntax
            or IndexerDeclarationSyntax
            or EventDeclarationSyntax
            or EnumMemberDeclarationSyntax
            or VariableDeclaratorSyntax { Parent.Parent: BaseFieldDeclarationSyntax };

    private static bool IsDefinedInFile(ISymbol definition, string targetFullPath) =>
        definition.Locations.Any(loc =>
            loc.IsInSource &&
            loc.SourceTree?.FilePath is { Length: > 0 } defPath &&
            PathMatches(defPath, targetFullPath));

    private string? TryFormatExternalLocation(ReferenceLocation loc, string targetFullPath)
    {
        if (!loc.Location.IsInSource)
            return null;
        string? refPath = loc.Document.FilePath ?? loc.Location.SourceTree?.FilePath;
        if (string.IsNullOrWhiteSpace(refPath) || PathMatches(refPath, targetFullPath))
            return null;

        int line = loc.Location.GetLineSpan().StartLinePosition.Line + 1;
        return $"{Relative(refPath)}:{line}";
    }

    private List<string> CollectOwningProjectFiles(List<Document> docs, string targetFullPath)
    {
        var seen = new HashSet<string>(StringComparer.OrdinalIgnoreCase);
        var projects = new List<string>();
        foreach (Document doc in docs)
        {
            if (doc.Project.FilePath is { Length: > 0 } fp && File.Exists(fp) && seen.Add(fp))
                projects.Add(fp);
        }

        if (projects.Count > 0)
            return projects;

        string slnRoot = Path.TrimEndingDirectorySeparator(Path.GetFullPath(SolutionDirectory));
        string? dir = Path.GetDirectoryName(targetFullPath);
        while (!string.IsNullOrEmpty(dir) &&
               dir.StartsWith(slnRoot, StringComparison.OrdinalIgnoreCase))
        {
            foreach (string csproj in Directory.EnumerateFiles(dir, "*.csproj"))
            {
                if (seen.Add(csproj))
                    projects.Add(csproj);
            }
            if (string.Equals(Path.TrimEndingDirectorySeparator(dir), slnRoot, StringComparison.OrdinalIgnoreCase))
                break;
            dir = Path.GetDirectoryName(dir);
        }

        return projects;
    }

    private static string? TryRemoveExplicitProjectEntries(string csprojPath, string targetFullPath)
    {
        string rawXml = File.ReadAllText(csprojPath);
        string lineEnding = rawXml.Contains("\r\n", StringComparison.Ordinal) ? "\r\n" : "\n";
        bool hadTrailingNewline = rawXml.EndsWith('\n');

        XDocument doc;
        try
        {
            doc = XDocument.Parse(rawXml, LoadOptions.PreserveWhitespace);
        }
        catch (XmlException)
        {
            return null;
        }

        string projectDir = Path.GetDirectoryName(csprojPath)!;
        bool modified = false;
        XElement[] candidates = doc.Descendants()
            .Where(el => _removableProjectItemNames.Contains(el.Name.LocalName))
            .ToArray();

        foreach (XElement item in candidates)
        {
            if (StripMatchingAttributeEntries(item, projectDir, targetFullPath))
                modified = true;
        }

        if (!modified)
            return null;

        return SerializeXDocument(doc, lineEnding, hadTrailingNewline);
    }

    private static bool StripMatchingAttributeEntries(XElement item, string projectDir, string targetFullPath)
    {
        bool removedAll = false;
        bool changed = false;

        foreach (string attrName in (string[])["Include", "Update"])
        {
            XAttribute? attr = item.Attribute(attrName);
            if (attr is null || string.IsNullOrWhiteSpace(attr.Value))
                continue;
            if (attr.Value.Contains('*', StringComparison.Ordinal) ||
                attr.Value.Contains('?', StringComparison.Ordinal) ||
                attr.Value.Contains("$(", StringComparison.Ordinal))
            {
                continue;
            }

            string[] parts = attr.Value.Split(';', StringSplitOptions.RemoveEmptyEntries | StringSplitOptions.TrimEntries);
            List<string> kept = new(parts.Length);
            bool matchedAny = false;
            foreach (string part in parts)
            {
                if (ResolvesToTarget(projectDir, part, targetFullPath))
                    matchedAny = true;
                else
                    kept.Add(part);
            }

            if (!matchedAny)
                continue;

            changed = true;
            if (kept.Count == 0)
                removedAll = true;
            else
                attr.Value = string.Join(";", kept);
        }

        if (removedAll)
            RemoveElementPreservingFormatting(item);

        return changed;
    }

    private static bool ResolvesToTarget(string projectDir, string includeValue, string targetFullPath)
    {
        try
        {
            string normalizedRel = includeValue
                .Replace('\\', Path.DirectorySeparatorChar)
                .Replace('/', Path.DirectorySeparatorChar);
            string resolved = Path.GetFullPath(Path.Combine(projectDir, normalizedRel));
            return string.Equals(resolved, targetFullPath, StringComparison.OrdinalIgnoreCase);
        }
        catch (Exception ex) when (ex is ArgumentException or NotSupportedException or PathTooLongException)
        {
            return false;
        }
    }

    private static void RemoveElementPreservingFormatting(XElement element)
    {
        XElement? parent = element.Parent;
        if (element.PreviousNode is XText prevText && IsTrailingIndentOnly(prevText.Value, out string trimmed))
        {
            if (trimmed.Length == 0)
                prevText.Remove();
            else
                prevText.Value = trimmed;
        }
        else if (element.NextNode is XText nextText && IsLeadingWhitespaceLine(nextText.Value, out string remaining))
        {
            if (remaining.Length == 0)
                nextText.Remove();
            else
                nextText.Value = remaining;
        }

        element.Remove();
        if (parent is not null &&
            string.Equals(parent.Name.LocalName, "ItemGroup", StringComparison.OrdinalIgnoreCase) &&
            !parent.Elements().Any() &&
            !parent.Nodes().OfType<XComment>().Any())
        {
            RemoveElementPreservingFormatting(parent);
        }
    }

    private static bool IsTrailingIndentOnly(string value, out string trimmed)
    {
        int lastNewline = value.LastIndexOf('\n');
        if (lastNewline < 0)
        {
            trimmed = value;
            return false;
        }
        for (int i = lastNewline + 1; i < value.Length; i++)
        {
            if (value[i] is not (' ' or '\t'))
            {
                trimmed = value;
                return false;
            }
        }
        trimmed = value[..lastNewline];
        return true;
    }

    private static bool IsLeadingWhitespaceLine(string value, out string remaining)
    {
        int firstNewline = value.IndexOf('\n');
        if (firstNewline < 0)
        {
            remaining = value;
            return false;
        }
        for (int i = 0; i < firstNewline; i++)
        {
            if (value[i] is not (' ' or '\t' or '\r'))
            {
                remaining = value;
                return false;
            }
        }
        remaining = value[(firstNewline + 1)..];
        return true;
    }

    private static string SerializeXDocument(XDocument doc, string lineEnding, bool hadTrailingNewline)
    {
        var settings = new XmlWriterSettings
        {
            Encoding = _utf8NoBom,
            OmitXmlDeclaration = true,
            NewLineChars = lineEnding,
            NewLineHandling = NewLineHandling.Replace,
        };
        using var ms = new MemoryStream();
        using (var writer = XmlWriter.Create(ms, settings))
        {
            doc.Save(writer);
        }
        string body = _utf8NoBom.GetString(ms.ToArray());
        string full = doc.Declaration is null
            ? body
            : doc.Declaration.ToString() + lineEnding + body;
        if (hadTrailingNewline && !full.EndsWith('\n'))
            full += lineEnding;
        return full;
    }
}
