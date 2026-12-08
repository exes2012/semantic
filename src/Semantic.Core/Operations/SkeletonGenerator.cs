#pragma warning disable CA1502, CA1506, IDE0005, IDE0055
using System.Globalization;
using System.Text;
using Semantic.Core.Workspace;
using Microsoft.CodeAnalysis;
using Microsoft.CodeAnalysis.CSharp;
using Microsoft.CodeAnalysis.CSharp.Syntax;
using Microsoft.CodeAnalysis.Text;

namespace Semantic.Core.Operations;

/// <summary>
/// Generates ultra-compact semantic skeletons of C# files for token-efficient AI understanding.
/// Modern C# constructs (primary constructors, attributes) are preserved; type-level skeletons merge
/// every <c>partial</c> declaration of a type, and tool-generated files collapse to one metadata line.
/// </summary>
public static class SkeletonGenerator
{
    /// <summary>Compact metadata marker used instead of a generated file's body (spec §3).</summary>
    private const string GeneratedMarker = "[generated]";

    /// <summary>Comment appended when a skeleton is clipped to a caller-provided character budget.</summary>
    private const string TruncationMarker = "\n// … skeleton clipped to budget";

    /// <summary>
    /// Generates a compact C# skeleton showing type hierarchy, fields, and member signatures with line counts.
    /// </summary>
    /// <param name="document">Document to summarize.</param>
    /// <param name="ct">Cancellation token.</param>
    public static Task<string> GenerateSkeletonAsync(Document document, CancellationToken ct = default)
        => GenerateSkeletonAsync(document, maxChars: null, ct);

    /// <summary>
    /// Generates a compact C# skeleton capped to <paramref name="maxChars"/> characters.
    /// Generated files collapse to a single <c>[generated]</c> metadata line.
    /// </summary>
    /// <param name="document">Document to summarize.</param>
    /// <param name="maxChars">Optional hard character budget; clipped output ends with a marker comment.</param>
    /// <param name="ct">Cancellation token.</param>
    public static async Task<string> GenerateSkeletonAsync(Document document, int? maxChars,
        CancellationToken ct = default)
    {
        if (document is null) return string.Empty;
        SourceText text = await document.GetTextAsync(ct);
        string filePath = document.FilePath ?? document.Name;
        if (WorkspacePathPolicy.ClassifyOrigin(filePath, text.ToString()) == CodeOrigin.Generated)
            return Clip(GeneratedFileHeader(filePath, text.Lines.Count), maxChars);

        SyntaxNode? root = await document.GetSyntaxRootAsync(ct);
        if (root is null) return string.Empty;

        var sb = new StringBuilder();
        sb.AppendLine(CultureInfo.InvariantCulture, $"// {Path.GetFileName(filePath)} ({text.Lines.Count} lines)");
        int usingCount = root.DescendantNodes().OfType<UsingDirectiveSyntax>().Count();
        if (usingCount > 0)
            sb.AppendLine(CultureInfo.InvariantCulture, $"// usings: {usingCount} directives");

        BaseNamespaceDeclarationSyntax? namespaceDecl = root.DescendantNodes()
            .OfType<BaseNamespaceDeclarationSyntax>().FirstOrDefault();
        if (namespaceDecl is not null)
        {
            sb.AppendLine(CultureInfo.InvariantCulture, $"namespace {namespaceDecl.Name};");
            sb.AppendLine();
        }

        foreach (TypeDeclarationSyntax typeDecl in root.DescendantNodes().OfType<TypeDeclarationSyntax>())
            AppendTypeSkeleton(sb, typeDecl);

        return Clip(sb.ToString().TrimEnd(), maxChars);
    }

    /// <summary>
    /// Generates one merged skeleton for a type that may be split across several <c>partial</c> declarations:
    /// members from every part are unioned once, attributes are deduplicated, and generated parts
    /// contribute only a <c>[generated]</c> metadata line.
    /// </summary>
    /// <param name="type">Named type symbol to summarize.</param>
    /// <param name="ct">Cancellation token.</param>
    public static Task<string> GenerateTypeSkeletonAsync(INamedTypeSymbol type, CancellationToken ct = default)
        => GenerateTypeSkeletonAsync(type, maxChars: null, ct);

    /// <summary>
    /// Generates one merged skeleton for a type capped to <paramref name="maxChars"/> characters.
    /// </summary>
    /// <param name="type">Named type symbol to summarize.</param>
    /// <param name="maxChars">Optional hard character budget; clipped output ends with a marker comment.</param>
    /// <param name="ct">Cancellation token.</param>
    public static async Task<string> GenerateTypeSkeletonAsync(INamedTypeSymbol type, int? maxChars,
        CancellationToken ct = default)
    {
        if (type is null) return string.Empty;
        List<TypePart> parts = await CollectTypePartsAsync(type, ct);
        if (parts.Count == 0) return string.Empty;

        List<TypePart> sourceParts = parts.Where(part => part.Origin == CodeOrigin.Source).ToList();
        List<TypePart> generatedParts = parts.Where(part => part.Origin == CodeOrigin.Generated).ToList();
        if (sourceParts.Count == 0)
            return Clip(RenderGeneratedType(type, generatedParts), maxChars);

        var sb = new StringBuilder();
        string displayName = type.ToDisplayString(SymbolDisplayFormat.MinimallyQualifiedFormat);
        sb.AppendLine(CultureInfo.InvariantCulture,
            $"// type {displayName} ({parts.Count} parts: {sourceParts.Count} source, {generatedParts.Count} generated)");
        foreach (TypePart generated in generatedParts)
        {
            sb.AppendLine(CultureInfo.InvariantCulture,
                $"// {GeneratedMarker} {Path.GetFileName(generated.FilePath)} ({generated.LineCount} lines)");
        }

        TypePart primary = sourceParts.FirstOrDefault(part => part.Declaration.ParameterList is not null)
            ?? sourceParts[0];
        BaseListSyntax? baseList = sourceParts.Select(part => part.Declaration.BaseList)
            .FirstOrDefault(list => list is not null);
        AppendMergedAttributes(sb, sourceParts);
        sb.AppendLine(CultureInfo.InvariantCulture,
            $"{RenderTypeHeader(primary.Declaration, type.Name, baseList)} // {sourceParts.Count} part(s), {parts.Sum(part => part.LineCount)} lines");
        sb.AppendLine("{");
        AppendMergedMembers(sb, sourceParts, type.Name);
        sb.AppendLine("}");
        return Clip(sb.ToString().TrimEnd(), maxChars);
    }

    private static void AppendTypeSkeleton(StringBuilder sb, TypeDeclarationSyntax typeDecl)
    {
        FileLinePositionSpan span = typeDecl.GetLocation().GetLineSpan();
        int startLine = span.StartLinePosition.Line + 1;
        int endLine = span.EndLinePosition.Line + 1;
        int lineCount = endLine - startLine + 1;

        AppendAttributes(sb, typeDecl.AttributeLists, "");
        sb.AppendLine(CultureInfo.InvariantCulture,
            $"{RenderTypeHeader(typeDecl, typeDecl.Identifier.Text, typeDecl.BaseList)} // lines {startLine}-{endLine} ({lineCount} lines)");
        sb.AppendLine("{");

        List<FieldDeclarationSyntax> fields = typeDecl.Members.OfType<FieldDeclarationSyntax>().ToList();
        foreach (FieldDeclarationSyntax field in fields)
        {
            AppendAttributes(sb, field.AttributeLists, "    ");
            sb.AppendLine(CultureInfo.InvariantCulture, $"    {RenderField(field)}");
        }

        if (fields.Count > 0) sb.AppendLine();

        List<PropertyDeclarationSyntax> properties = typeDecl.Members.OfType<PropertyDeclarationSyntax>().ToList();
        foreach (PropertyDeclarationSyntax property in properties)
        {
            AppendAttributes(sb, property.AttributeLists, "    ");
            sb.AppendLine(CultureInfo.InvariantCulture,
                $"    {RenderProperty(property)}{PropertyLineComment(property)}");
        }

        if (properties.Count > 0) sb.AppendLine();

        foreach (BaseMethodDeclarationSyntax method in typeDecl.Members.OfType<BaseMethodDeclarationSyntax>())
        {
            AppendAttributes(sb, method.AttributeLists, "    ");
            sb.AppendLine(CultureInfo.InvariantCulture,
                $"    {RenderMethod(method, typeDecl.Identifier.Text)}{MethodLineComment(method)}");
        }

        sb.AppendLine("}");
        sb.AppendLine();
    }

    private static async Task<List<TypePart>> CollectTypePartsAsync(INamedTypeSymbol type, CancellationToken ct)
    {
        var parts = new List<TypePart>();
        foreach (SyntaxReference reference in type.DeclaringSyntaxReferences)
        {
            if (await reference.GetSyntaxAsync(ct) is not TypeDeclarationSyntax declaration) continue;
            SourceText text = await reference.SyntaxTree.GetTextAsync(ct);
            string filePath = reference.SyntaxTree.FilePath;
            parts.Add(new TypePart(
                declaration,
                filePath,
                WorkspacePathPolicy.ClassifyOrigin(filePath, text.ToString()),
                text.Lines.Count));
        }

        return parts;
    }

    private static void AppendMergedAttributes(StringBuilder sb, List<TypePart> sourceParts)
    {
        var seen = new HashSet<string>(StringComparer.Ordinal);
        foreach (TypePart part in sourceParts)
        {
            foreach (string line in AttributeLines(part.Declaration.AttributeLists, ""))
            {
                if (seen.Add(line)) sb.AppendLine(line);
            }
        }
    }

    private static void AppendMergedMembers(StringBuilder sb, List<TypePart> sourceParts, string fallbackName)
    {
        AppendMergedFields(sb, sourceParts);
        AppendMergedProperties(sb, sourceParts);
        AppendMergedMethods(sb, sourceParts, fallbackName);
    }

    private static void AppendMergedFields(StringBuilder sb, List<TypePart> sourceParts)
    {
        var lines = new List<string>();
        var seen = new HashSet<string>(StringComparer.Ordinal);
        foreach (TypePart part in sourceParts)
        {
            foreach (FieldDeclarationSyntax field in part.Declaration.Members.OfType<FieldDeclarationSyntax>())
            {
                if (seen.Add(MemberKey(field))) CollectMember(lines, field.AttributeLists, RenderField(field));
            }
        }

        FlushSection(sb, lines);
    }

    private static void AppendMergedProperties(StringBuilder sb, List<TypePart> sourceParts)
    {
        var lines = new List<string>();
        var seen = new HashSet<string>(StringComparer.Ordinal);
        foreach (TypePart part in sourceParts)
        {
            foreach (PropertyDeclarationSyntax property in part.Declaration.Members
                         .OfType<PropertyDeclarationSyntax>())
            {
                if (seen.Add(MemberKey(property)))
                    CollectMember(lines, property.AttributeLists, RenderProperty(property));
            }
        }

        FlushSection(sb, lines);
    }

    private static void AppendMergedMethods(StringBuilder sb, List<TypePart> sourceParts, string fallbackName)
    {
        var lines = new List<string>();
        var seen = new HashSet<string>(StringComparer.Ordinal);
        foreach (TypePart part in sourceParts)
        {
            foreach (BaseMethodDeclarationSyntax method in part.Declaration.Members
                         .OfType<BaseMethodDeclarationSyntax>())
            {
                if (seen.Add(MemberKey(method)))
                    CollectMember(lines, method.AttributeLists, RenderMethod(method, fallbackName));
            }
        }

        FlushSection(sb, lines);
    }

    private static void CollectMember(List<string> lines, SyntaxList<AttributeListSyntax> attributes,
        string declaration)
    {
        lines.AddRange(AttributeLines(attributes, "    "));
        lines.Add("    " + declaration);
    }

    private static void FlushSection(StringBuilder sb, List<string> lines)
    {
        if (lines.Count == 0) return;
        foreach (string line in lines) sb.AppendLine(line);
        sb.AppendLine();
    }

    private static string RenderTypeHeader(TypeDeclarationSyntax declaration, string name, BaseListSyntax? baseList)
    {
        string modifiers = declaration.Modifiers.ToString();
        string kind = TypeKindKeyword(declaration);
        string typeParameters = declaration.TypeParameterList is null
            ? ""
            : Compact(declaration.TypeParameterList.ToString());
        string primaryParameters = declaration.ParameterList is null
            ? ""
            : "(" + string.Join(", ", declaration.ParameterList.Parameters.Select(RenderParameter)) + ")";
        string bases = baseList is null
            ? ""
            : $" : {string.Join(", ", baseList.Types.Select(type => Compact(type.ToString())))}";
        return $"{modifiers} {kind} {name}{typeParameters}{primaryParameters}{bases}";
    }

    private static string TypeKindKeyword(TypeDeclarationSyntax declaration) => declaration.Kind() switch
    {
        SyntaxKind.ClassDeclaration => "class",
        SyntaxKind.InterfaceDeclaration => "interface",
        SyntaxKind.StructDeclaration => "struct",
        SyntaxKind.RecordDeclaration => "record",
        SyntaxKind.RecordStructDeclaration => "record struct",
        _ => "type",
    };

    private static string RenderField(FieldDeclarationSyntax field)
    {
        string modifiers = field.Modifiers.ToString();
        string type = Compact(field.Declaration.Type.ToString());
        string names = string.Join(", ", field.Declaration.Variables.Select(variable => variable.Identifier.Text));
        return $"{modifiers} {type} {names};";
    }

    private static string RenderProperty(PropertyDeclarationSyntax property)
    {
        string modifiers = property.Modifiers.ToString();
        string type = Compact(property.Type.ToString());
        return $"{modifiers} {type} {property.Identifier.Text} {{ get; set; }}";
    }

    private static string RenderMethod(BaseMethodDeclarationSyntax method, string fallbackName)
    {
        string parameters = string.Join(", ", method.ParameterList.Parameters.Select(RenderParameter));
        string name = method switch
        {
            MethodDeclarationSyntax declaration =>
                $"{Compact(declaration.ReturnType.ToString())} {declaration.Identifier.Text}",
            ConstructorDeclarationSyntax declaration => declaration.Identifier.Text,
            DestructorDeclarationSyntax declaration => $"~{declaration.Identifier.Text}",
            OperatorDeclarationSyntax declaration =>
                $"{Compact(declaration.ReturnType.ToString())} operator {declaration.OperatorToken.Text}",
            ConversionOperatorDeclarationSyntax declaration => $"operator {Compact(declaration.Type.ToString())}",
            _ => fallbackName,
        };
        return $"{method.Modifiers} {name}({parameters});";
    }

    private static string RenderParameter(ParameterSyntax parameter)
    {
        var sb = new StringBuilder();
        if (parameter.Modifiers.Count > 0) sb.Append(parameter.Modifiers.ToString()).Append(' ');
        if (parameter.Type is not null) sb.Append(Compact(parameter.Type.ToString())).Append(' ');
        sb.Append(parameter.Identifier.Text);
        if (parameter.Default is not null) sb.Append(" = ").Append(Compact(parameter.Default.Value.ToString()));
        return sb.ToString();
    }

    private static void AppendAttributes(StringBuilder sb, SyntaxList<AttributeListSyntax> attributeLists,
        string indent)
    {
        foreach (string line in AttributeLines(attributeLists, indent)) sb.AppendLine(line);
    }

    private static List<string> AttributeLines(SyntaxList<AttributeListSyntax> attributeLists, string indent)
    {
        var lines = new List<string>();
        foreach (AttributeListSyntax attributeList in attributeLists)
        {
            string target = attributeList.Target is null ? "" : Compact(attributeList.Target.ToString()) + " ";
            foreach (AttributeSyntax attribute in attributeList.Attributes)
            {
                string name = Compact(attribute.Name.ToString());
                string arguments = attribute.ArgumentList is null
                    ? ""
                    : Compact(attribute.ArgumentList.ToString());
                lines.Add($"{indent}[{target}{name}{arguments}]");
            }
        }

        return lines;
    }

    private static string MemberKey(MemberDeclarationSyntax member) => member switch
    {
        FieldDeclarationSyntax field => "F:" + Compact($"{field.Modifiers} {field.Declaration}"),
        PropertyDeclarationSyntax property => "P:" + Compact(
            $"{property.Modifiers} {property.Type} {property.Identifier.Text}"),
        BaseMethodDeclarationSyntax method => "M:" + Compact(method switch
        {
            MethodDeclarationSyntax declaration =>
                $"{declaration.Modifiers} {declaration.ReturnType} {declaration.Identifier.Text}{declaration.ParameterList}",
            ConstructorDeclarationSyntax declaration =>
                $"{declaration.Modifiers} {declaration.Identifier.Text}{declaration.ParameterList}",
            _ => method.ToString(),
        }),
        _ => member.Kind() + ":" + Compact(member.ToString()),
    };

    private static string PropertyLineComment(PropertyDeclarationSyntax property)
    {
        (int startLine, int endLine, int lineCount) = LineSpan(property);
        return lineCount > 5 ? $" // lines {startLine}-{endLine} ({lineCount} lines)" : "";
    }

    private static string MethodLineComment(BaseMethodDeclarationSyntax method)
    {
        (int startLine, int endLine, int lineCount) = LineSpan(method);
        string sizeWarning = lineCount > 100 ? " ⚠️ MONOLITH" : lineCount > 50 ? " ⚠️ large" : "";
        return $" // lines {startLine}-{endLine} ({lineCount} lines{sizeWarning})";
    }

    private static (int StartLine, int EndLine, int LineCount) LineSpan(SyntaxNode node)
    {
        FileLinePositionSpan span = node.GetLocation().GetLineSpan();
        int startLine = span.StartLinePosition.Line + 1;
        int endLine = span.EndLinePosition.Line + 1;
        return (startLine, endLine, endLine - startLine + 1);
    }

    private static string GeneratedFileHeader(string filePath, int lineCount) =>
        $"// {GeneratedMarker} {Path.GetFileName(filePath)} ({lineCount} lines)";

    private static string RenderGeneratedType(INamedTypeSymbol type, List<TypePart> generatedParts)
    {
        string fileNames = string.Join(", ", generatedParts.Select(part => Path.GetFileName(part.FilePath))
            .Distinct(StringComparer.OrdinalIgnoreCase));
        int lineCount = generatedParts.Sum(part => part.LineCount);
        return $"// {GeneratedMarker} {type.Name} in {fileNames} ({lineCount} lines)";
    }

    private static string Compact(string value)
    {
        if (string.IsNullOrWhiteSpace(value)) return string.Empty;
        var sb = new StringBuilder(value.Length);
        bool pendingSpace = false;
        foreach (char character in value)
        {
            if (char.IsWhiteSpace(character))
            {
                pendingSpace = sb.Length > 0;
                continue;
            }

            if (pendingSpace) sb.Append(' ');
            pendingSpace = false;
            sb.Append(character);
        }

        return sb.ToString();
    }

    private static string Clip(string value, int? maxChars)
    {
        if (maxChars is not { } budget || budget <= 0 || value.Length <= budget) return value;
        if (budget <= TruncationMarker.Length) return value[..budget];
        int keep = budget - TruncationMarker.Length;
        return value[..keep] + TruncationMarker;
    }

    /// <summary>One partial declaration of a type plus its origin classification and file metrics.</summary>
    private sealed record TypePart(
        TypeDeclarationSyntax Declaration,
        string FilePath,
        CodeOrigin Origin,
        int LineCount);
}
