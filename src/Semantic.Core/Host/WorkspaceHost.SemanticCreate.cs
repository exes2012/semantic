#pragma warning disable CA1502, CA1506 // Semantic file creation bridges project lookup, namespace inference, and Roslyn in-memory Solution documents.

namespace Semantic.Core;

public sealed partial class WorkspaceHost
{
    private (Document? Doc, Solution UpdatedSolution, string? Error) CreateSemanticDocumentInMemory(
        string rawTarget,
        string code,
        string? explicitNamespace,
        bool overwrite,
        Solution workingSolution)
    {
        if (string.IsNullOrWhiteSpace(rawTarget) || rawTarget.Contains("::", StringComparison.Ordinal))
            return (null, workingSolution, $"create requires a '.cs' file path, got '{rawTarget}'.");

        string trimmed = rawTarget.Trim();
        if (!trimmed.EndsWith(".cs", StringComparison.OrdinalIgnoreCase))
            return (null, workingSolution, $"create target '{rawTarget}' must end with '.cs'.");

        string fullPath = Path.IsPathRooted(trimmed)
            ? Path.GetFullPath(trimmed)
            : Path.GetFullPath(Path.Combine(SolutionDirectory, trimmed));

        string slnDirNorm = Path.TrimEndingDirectorySeparator(Path.GetFullPath(SolutionDirectory)) + Path.DirectorySeparatorChar;
        if (!fullPath.StartsWith(slnDirNorm, StringComparison.OrdinalIgnoreCase))
            return (null, workingSolution, $"Access denied: create target '{rawTarget}' is outside solution directory.");

        if (!overwrite && File.Exists(fullPath))
            return (null, workingSolution, $"File '{Relative(fullPath)}' already exists; omit create=true to edit it or pass overwrite=true.");

        // Pick the deepest project directory containing `fullPath` so AutoImportFixer & compile verification
        // use the exact target project's assembly/package references.
        Project? owner = workingSolution.Projects
            .Where(p => p.FilePath is not null)
            .Select(p => (Project: p, Dir: Path.TrimEndingDirectorySeparator(Path.GetDirectoryName(p.FilePath)!) + Path.DirectorySeparatorChar))
            .Where(x => fullPath.StartsWith(x.Dir, StringComparison.OrdinalIgnoreCase))
            .OrderByDescending(x => x.Dir.Length)
            .Select(x => x.Project)
            .FirstOrDefault();

        if (owner?.FilePath is null)
        {
            string dirs = string.Join(", ", workingSolution.Projects
                .Where(p => p.FilePath is not null)
                .Select(p => Relative(Path.GetDirectoryName(p.FilePath)!))
                .Distinct(StringComparer.OrdinalIgnoreCase)
                .Take(8));
            return (null, workingSolution, $"No loaded C# project owns '{Relative(fullPath)}'. Place the file under one of: {dirs}.");
        }

        string normalizedCode = code.Replace("\r\n", "\n", StringComparison.Ordinal).Replace("\n", Environment.NewLine, StringComparison.Ordinal);
        string initialText = EnsureNamespaceDeclaration(normalizedCode, owner, fullPath, explicitNamespace);
        if (!initialText.EndsWith('\n'))
            initialText += Environment.NewLine;

        Document? existing = owner.Documents.FirstOrDefault(d =>
            d.FilePath is not null && string.Equals(Path.GetFullPath(d.FilePath), fullPath, StringComparison.OrdinalIgnoreCase));
        if (existing is not null)
        {
            Solution updatedExisting = workingSolution.WithDocumentText(existing.Id, SourceText.From(initialText, _utf8NoBom));
            return (updatedExisting.GetDocument(existing.Id), updatedExisting, null);
        }

        string projectDir = Path.GetDirectoryName(owner.FilePath)!;
        string relFromProj = Path.GetRelativePath(projectDir, fullPath);
        string[] folders = Path.GetDirectoryName(relFromProj)?
            .Split([Path.DirectorySeparatorChar, Path.AltDirectorySeparatorChar], StringSplitOptions.RemoveEmptyEntries)
            ?? Array.Empty<string>();

        DocumentId docId = DocumentId.CreateNewId(owner.Id, Path.GetFileName(fullPath));
        Solution addedSolution = workingSolution.AddDocument(
            DocumentInfo.Create(
                docId,
                Path.GetFileName(fullPath),
                folders: folders,
                loader: TextLoader.From(TextAndVersion.Create(
                    SourceText.From(initialText, _utf8NoBom), Microsoft.CodeAnalysis.VersionStamp.Create())),
                filePath: fullPath));
        return (addedSolution.GetDocument(docId), addedSolution, null);
    }

    private static string EnsureNamespaceDeclaration(
        string code, Project owner, string fullPath, string? explicitNamespace)
    {
        SyntaxNode root = CSharpSyntaxTree.ParseText(code).GetRoot();
        if (root.DescendantNodes().OfType<BaseNamespaceDeclarationSyntax>().Any())
            return code;

        string ns = !string.IsNullOrWhiteSpace(explicitNamespace)
            ? explicitNamespace.Trim()
            : InferFileNamespace(owner, fullPath);
        if (string.IsNullOrWhiteSpace(ns))
            return code;

        string eol = code.Contains("\r\n", StringComparison.Ordinal) ? "\r\n" : "\n";
        string[] lines = code.Replace("\r\n", "\n", StringComparison.Ordinal).Split('\n');
        int insertLine = 0;
        while (insertLine < lines.Length)
        {
            string t = lines[insertLine].Trim();
            if (t.Length == 0 || t.StartsWith("#pragma", StringComparison.Ordinal) ||
                t.StartsWith("#nullable", StringComparison.Ordinal) ||
                t.StartsWith("using ", StringComparison.Ordinal) ||
                t.StartsWith("global using ", StringComparison.Ordinal) ||
                t.StartsWith("//", StringComparison.Ordinal))
            {
                // Stop before XML doc comments (`///`) so the doc comment stays attached to the type declaration.
                if (t.StartsWith("///", StringComparison.Ordinal))
                    break;
                insertLine++;
                continue;
            }
            break;
        }

        var prefix = lines[..insertLine].ToList();
        while (prefix.Count > 0 && string.IsNullOrWhiteSpace(prefix[^1]))
            prefix.RemoveAt(prefix.Count - 1);
        var suffix = lines[insertLine..].ToList();
        while (suffix.Count > 0 && string.IsNullOrWhiteSpace(suffix[0]))
            suffix.RemoveAt(0);

        var sb = new StringBuilder(code.Length + ns.Length + 32);
        if (prefix.Count > 0)
        {
            sb.Append(string.Join(eol, prefix)).Append(eol).Append(eol);
        }
        sb.Append("namespace ").Append(ns).Append(';').Append(eol);
        if (suffix.Count > 0)
        {
            sb.Append(eol).Append(string.Join(eol, suffix));
        }
        return sb.ToString();
    }

    private static string InferFileNamespace(Project owner, string fullPath)
    {
        string rootNs = ReadRootNamespaceFromCsproj(owner.FilePath)
            ?? owner.DefaultNamespace
            ?? owner.Name;
        if (owner.FilePath is null) return rootNs;

        string projectDir = Path.GetDirectoryName(owner.FilePath)!;
        string relDir = Path.GetDirectoryName(Path.GetRelativePath(projectDir, fullPath)) ?? string.Empty;
        string[] segments = relDir
            .Split([Path.DirectorySeparatorChar, Path.AltDirectorySeparatorChar], StringSplitOptions.RemoveEmptyEntries)
            .Select(SanitizeNamespaceSegment)
            .Where(s => s.Length > 0)
            .ToArray();

        return segments.Length == 0 ? rootNs : $"{rootNs}.{string.Join('.', segments)}";
    }

    private static string? ReadRootNamespaceFromCsproj(string? csprojPath)
    {
        if (string.IsNullOrWhiteSpace(csprojPath) || !File.Exists(csprojPath))
            return null;
        try
        {
            XDocument doc = XDocument.Load(csprojPath);
            string? val = doc.Descendants().FirstOrDefault(e =>
                string.Equals(e.Name.LocalName, "RootNamespace", StringComparison.OrdinalIgnoreCase))?.Value.Trim();
            return string.IsNullOrWhiteSpace(val) ? null : val;
        }
        catch (IOException)
        {
            return null;
        }
        catch (System.Xml.XmlException)
        {
            return null;
        }
    }

    private static string SanitizeNamespaceSegment(string raw)
    {
        var chars = raw.Where(c => char.IsLetterOrDigit(c) || c == '_').ToArray();
        if (chars.Length == 0) return string.Empty;
        string s = new(chars);
        return char.IsDigit(s[0]) ? "_" + s : s;
    }
}
