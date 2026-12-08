#pragma warning disable CA1502, CA1506, IDE0005, IDE0055
using Microsoft.CodeAnalysis;
using Microsoft.CodeAnalysis.CSharp;
using Microsoft.CodeAnalysis.CSharp.Syntax;
using Microsoft.CodeAnalysis.Formatting;

namespace Semantic.Core.Operations;

/// <summary>Outcome of one additive automatic-import pass over a document.</summary>
/// <param name="UpdatedText">Document text with unambiguous usings inserted, or null when nothing changed.</param>
/// <param name="AddedNamespaces">Namespaces that were inserted into the sorted usings block.</param>
/// <param name="AmbiguousCandidates">Fully qualified types that live in two or more namespaces; nothing was injected for them.</param>
/// <param name="UnresolvedIdentifiers">Identifiers that have no accessible type candidate at all.</param>
/// <param name="Error">Fatal analysis failure, or null.</param>
internal sealed record AutoImportOutcome(
    string? UpdatedText,
    IReadOnlyList<string> AddedNamespaces,
    IReadOnlyList<string> AmbiguousCandidates,
    IReadOnlyList<string> UnresolvedIdentifiers,
    string? Error);

/// <summary>
/// Fixes unresolved types (CS0246, CS0103) by resolving symbols in the solution/metadata and adding
/// missing using directives. A using is only injected when exactly one namespace offers the type
/// (or every candidate overload lives in one namespace); ambiguous names are reported instead of
/// guessed, so the fixer can never inject a using that produces CS0104.
/// </summary>
public static class AutoImportFixer
{
    /// <summary>
    /// Analyzes a document for missing type diagnostics and injects corresponding using directives.
    /// </summary>
    /// <param name="document">Document to analyze.</param>
    /// <param name="ct">Cancellation token.</param>
    /// <returns>Updated text, inserted namespaces, and an optional fatal error.</returns>
    public static async Task<(string? UpdatedText, IReadOnlyList<string> AddedNamespaces, string? Error)> FixMissingUsingsAsync(
        Document document,
        CancellationToken ct = default)
    {
        AutoImportOutcome outcome = await AnalyzeAsync(document, ct);
        return (outcome.UpdatedText, outcome.AddedNamespaces, outcome.Error);
    }

    /// <summary>
    /// Analyzes a document and reports ambiguity instead of blindly choosing the first candidate.
    /// </summary>
    /// <param name="document">Document to analyze.</param>
    /// <param name="ct">Cancellation token.</param>
    /// <returns>Additive result carrying unambiguous imports plus ambiguity diagnostics.</returns>
    internal static async Task<AutoImportOutcome> AnalyzeAsync(Document document, CancellationToken ct = default)
    {
        var semanticModel = await document.GetSemanticModelAsync(ct);
        var root = await document.GetSyntaxRootAsync(ct);
        if (semanticModel is null || root is not CompilationUnitSyntax compUnit)
        {
            return new AutoImportOutcome(null, Array.Empty<string>(), Array.Empty<string>(),
                Array.Empty<string>(), "Could not retrieve syntax tree or semantic model for document.");
        }

        var compilation = semanticModel.Compilation;
        var diagnostics = semanticModel.GetDiagnostics(cancellationToken: ct)
            .Where(d => d.Id is "CS0246" or "CS0103")
            .ToList();
        if (diagnostics.Count == 0)
            return new AutoImportOutcome(null, Array.Empty<string>(), Array.Empty<string>(),
                Array.Empty<string>(), null);

        var existingUsings = new HashSet<string>(compUnit.Usings
            .Where(directive => directive.Alias is null &&
                !directive.StaticKeyword.IsKind(SyntaxKind.StaticKeyword))
            .Select(directive => directive.Name?.ToString() ?? "")
            .Where(name => !string.IsNullOrWhiteSpace(name)), StringComparer.Ordinal);

        var addedNamespaces = new SortedSet<string>(StringComparer.Ordinal);
        var ambiguousCandidates = new SortedSet<string>(StringComparer.Ordinal);
        var unresolvedIdentifiers = new SortedSet<string>(StringComparer.Ordinal);
        var candidateCache = new Dictionary<(string Name, int Arity), IReadOnlyList<INamedTypeSymbol>>();

        foreach (var diagnostic in diagnostics)
        {
            SyntaxNode node = root.FindNode(diagnostic.Location.SourceSpan);
            (string identifier, int arity) = DescribeIdentifier(node);
            if (string.IsNullOrWhiteSpace(identifier)) continue;

            var key = (identifier, arity);
            if (!candidateCache.TryGetValue(key, out IReadOnlyList<INamedTypeSymbol>? candidates))
            {
                candidates = FindTypeCandidates(compilation, identifier, arity, ct);
                candidateCache[key] = candidates;
            }

            List<string> namespaces = candidates
                .Select(candidate => candidate.ContainingNamespace)
                .Where(container => container is { IsGlobalNamespace: false })
                .Select(container => container.ToDisplayString())
                .Distinct(StringComparer.Ordinal)
                .ToList();

            if (namespaces.Count == 0)
            {
                unresolvedIdentifiers.Add(identifier);
                continue;
            }

            if (namespaces.Count > 1)
            {
                // Prefer a unique in-solution source type over unrelated metadata/BCL collisions
                // (e.g. project's own `Demo.Helpers.Formatter` vs `System.Runtime.Serialization.Formatter`),
                // provided none of the conflicting metadata namespaces are already imported in this file.
                List<string> sourceNamespaces = candidates
                    .Where(c => c.Locations.Any(l => l.IsInSource) && c.ContainingNamespace is { IsGlobalNamespace: false })
                    .Select(c => c.ContainingNamespace.ToDisplayString())
                    .Distinct(StringComparer.Ordinal)
                    .ToList();
                bool conflictingAlreadyImported = namespaces
                    .Any(ns => !sourceNamespaces.Contains(ns) && existingUsings.Contains(ns));

                if (sourceNamespaces.Count == 1 && !conflictingAlreadyImported)
                {
                    string chosenSourceNs = sourceNamespaces[0];
                    if (!existingUsings.Contains(chosenSourceNs) && !addedNamespaces.Contains(chosenSourceNs))
                        addedNamespaces.Add(chosenSourceNs);
                    continue;
                }

                foreach (INamedTypeSymbol candidate in candidates)
                    ambiguousCandidates.Add(candidate.ToDisplayString());
                continue;
            }

            string namespaceName = namespaces[0];
            if (!existingUsings.Contains(namespaceName) && !addedNamespaces.Contains(namespaceName))
                addedNamespaces.Add(namespaceName);
        }

        if (addedNamespaces.Count == 0)
        {
            return new AutoImportOutcome(null, Array.Empty<string>(), ambiguousCandidates.ToList(),
                unresolvedIdentifiers.ToList(), null);
        }

        SourceText originalSource = await document.GetTextAsync(ct);
        string lineEnding = originalSource.ToString().Contains("\r\n", StringComparison.Ordinal) ? "\r\n" : "\n";
        SyntaxTrivia eolTrivia = SyntaxFactory.EndOfLine(lineEnding);

        CompilationUnitSyntax updatedCompUnit = InsertUsingsPreservingHeaderTrivia(compUnit, addedNamespaces, eolTrivia);
        Document formattedDocument = await Formatter.FormatAsync(document.WithSyntaxRoot(updatedCompUnit),
            Formatter.Annotation, cancellationToken: ct);
        string updatedText = (await formattedDocument.GetTextAsync(ct)).ToString();

        return new AutoImportOutcome(updatedText, addedNamespaces.ToList(), ambiguousCandidates.ToList(),
            unresolvedIdentifiers.ToList(), null);
    }

    private static CompilationUnitSyntax InsertUsingsPreservingHeaderTrivia(
        CompilationUnitSyntax compUnit,
        SortedSet<string> addedNamespaces,
        SyntaxTrivia eolTrivia)
    {
        SyntaxList<UsingDirectiveSyntax> updatedUsings = compUnit.Usings;
        bool systemFirst = ShouldSortSystemFirst(updatedUsings);
        SyntaxTriviaList extractedHeaderTrivia = SyntaxTriviaList.Empty;

        // When the file has no existing usings, lift file-header trivia (#pragma, #nullable, license comments)
        // off the first top-level member/attribute so new usings land BELOW #pragma instead of above line 1.
        if (updatedUsings.Count == 0)
        {
            (compUnit, extractedHeaderTrivia) = LiftLeadingFileHeaderTrivia(compUnit);
        }

        foreach (string namespaceName in addedNamespaces)
        {
            UsingDirectiveSyntax usingDirective = SyntaxFactory.UsingDirective(SyntaxFactory.ParseName(namespaceName))
                .WithTrailingTrivia(eolTrivia)
                .WithAdditionalAnnotations(Formatter.Annotation);

            int insertIdx = InsertionIndex(updatedUsings, namespaceName, systemFirst);
            if (insertIdx == 0 && updatedUsings.Count > 0)
            {
                // Preserve #pragma / #nullable / file-header comments attached to the displaced first using.
                SyntaxTriviaList firstLeading = updatedUsings[0].GetLeadingTrivia();
                if (firstLeading.Count > 0)
                {
                    usingDirective = usingDirective.WithLeadingTrivia(firstLeading);
                    updatedUsings = updatedUsings.Replace(updatedUsings[0], updatedUsings[0].WithoutLeadingTrivia());
                }
            }
            else if (insertIdx == 0 && extractedHeaderTrivia.Count > 0)
            {
                usingDirective = usingDirective.WithLeadingTrivia(extractedHeaderTrivia);
                extractedHeaderTrivia = SyntaxTriviaList.Empty;
            }

            updatedUsings = updatedUsings.Insert(insertIdx, usingDirective);
        }

        // If the file originally had no usings and now has usings before a declaration, ensure a blank line separates them.
        if (compUnit.Usings.Count == 0 && updatedUsings.Count > 0 && compUnit.Members.Count > 0)
        {
            UsingDirectiveSyntax lastUsing = updatedUsings[^1];
            updatedUsings = updatedUsings.Replace(lastUsing,
                lastUsing.WithTrailingTrivia(lastUsing.GetTrailingTrivia().Add(eolTrivia)));
        }

        return compUnit.WithUsings(updatedUsings);
    }

    private static (CompilationUnitSyntax Updated, SyntaxTriviaList HeaderTrivia) LiftLeadingFileHeaderTrivia(
        CompilationUnitSyntax compUnit)
    {
        SyntaxNode? firstNode = compUnit.AttributeLists.Count > 0
            ? compUnit.AttributeLists[0]
            : compUnit.Members.FirstOrDefault();
        if (firstNode is null)
            return (compUnit, SyntaxTriviaList.Empty);

        SyntaxTriviaList leading = firstNode.GetLeadingTrivia();
        int splitIdx = FindFileHeaderSplitIndex(leading);
        if (splitIdx <= 0)
            return (compUnit, SyntaxTriviaList.Empty);

        var headerList = SyntaxFactory.TriviaList(leading.Take(splitIdx));
        var remainingList = SyntaxFactory.TriviaList(leading.Skip(splitIdx));
        CompilationUnitSyntax updated = compUnit.ReplaceNode(firstNode, firstNode.WithLeadingTrivia(remainingList));
        return (updated, headerList);
    }

    private static int FindFileHeaderSplitIndex(SyntaxTriviaList leading)
    {
        int lastHeaderEnd = 0;
        for (int i = 0; i < leading.Count; i++)
        {
            SyntaxKind kind = leading[i].Kind();
            if (kind is SyntaxKind.SingleLineDocumentationCommentTrivia or SyntaxKind.MultiLineDocumentationCommentTrivia)
                break;

            if (kind is SyntaxKind.PragmaWarningDirectiveTrivia
                or SyntaxKind.NullableDirectiveTrivia
                or SyntaxKind.SingleLineCommentTrivia
                or SyntaxKind.MultiLineCommentTrivia)
            {
                int end = i + 1;
                if (end < leading.Count && leading[end].IsKind(SyntaxKind.EndOfLineTrivia))
                    end++;
                lastHeaderEnd = end;
            }
            else if (kind is not (SyntaxKind.WhitespaceTrivia or SyntaxKind.EndOfLineTrivia))
            {
                break;
            }
        }
        return lastHeaderEnd;
    }

    private static bool ShouldSortSystemFirst(SyntaxList<UsingDirectiveSyntax> usings)
    {
        bool seenNonSystem = false;
        foreach (UsingDirectiveSyntax u in usings)
        {
            if (u.Alias is not null || u.StaticKeyword.IsKind(SyntaxKind.StaticKeyword)) break;
            string name = u.Name?.ToString() ?? "";
            if (name.Length == 0) continue;
            if (IsSystemNamespace(name))
            {
                if (seenNonSystem) return false;
            }
            else
            {
                seenNonSystem = true;
            }
        }
        return true;
    }

    private static bool IsSystemNamespace(string name) =>
        string.Equals(name, "System", StringComparison.Ordinal) ||
        name.StartsWith("System.", StringComparison.Ordinal);

    private static (string Identifier, int Arity) DescribeIdentifier(SyntaxNode node) => node switch
    {
        GenericNameSyntax generic => (generic.Identifier.ValueText, generic.TypeArgumentList.Arguments.Count),
        IdentifierNameSyntax identifier => (identifier.Identifier.ValueText, 0),
        QualifiedNameSyntax { Right: GenericNameSyntax generic } => (generic.Identifier.ValueText,
            generic.TypeArgumentList.Arguments.Count),
        QualifiedNameSyntax qualified => (qualified.Right.Identifier.ValueText, 0),
        _ => (node.ToString().Split(['<', '(', '.', ' '], StringSplitOptions.RemoveEmptyEntries)
            .FirstOrDefault() ?? "", 0),
    };

    private static List<INamedTypeSymbol> FindTypeCandidates(Compilation compilation, string name,
        int arity, CancellationToken ct)
    {
        var seen = new HashSet<string>(StringComparer.Ordinal);
        var candidates = new List<INamedTypeSymbol>();

        void Consider(INamedTypeSymbol candidate)
        {
            if (candidate.Arity != arity) return;
            if (candidate.ContainingType is not null) return;
            if (!IsAccessible(candidate, compilation)) return;
            if (!seen.Add(candidate.ToDisplayString())) return;
            candidates.Add(candidate);
        }

        foreach (INamedTypeSymbol symbol in compilation
                     .GetSymbolsWithName(candidate => string.Equals(candidate, name, StringComparison.Ordinal),
                         SymbolFilter.Type, ct)
                     .OfType<INamedTypeSymbol>())
        {
            Consider(symbol);
        }

        foreach (MetadataReference reference in compilation.References)
        {
            if (compilation.GetAssemblyOrModuleSymbol(reference) is not IAssemblySymbol assembly) continue;
            foreach (INamespaceSymbol container in GetAllNamespaces(assembly.GlobalNamespace))
                foreach (INamedTypeSymbol type in container.GetTypeMembers(name))
                    Consider(type);
        }

        return candidates;
    }

    private static bool IsAccessible(INamedTypeSymbol candidate, Compilation compilation) =>
        candidate.DeclaredAccessibility switch
        {
            Accessibility.Public => true,
            Accessibility.Internal => SymbolEqualityComparer.Default.Equals(
                candidate.ContainingAssembly, compilation.Assembly),
            _ => false,
        };

    private static int InsertionIndex(SyntaxList<UsingDirectiveSyntax> usings, string namespaceName, bool systemFirst)
    {
        bool targetIsSystem = systemFirst && IsSystemNamespace(namespaceName);
        int index = 0;
        for (int position = 0; position < usings.Count; position++)
        {
            UsingDirectiveSyntax candidate = usings[position];
            if (candidate.Alias is not null || candidate.StaticKeyword.IsKind(SyntaxKind.StaticKeyword)) break;
            string name = candidate.Name?.ToString() ?? "";
            if (name.Length > 0)
            {
                bool candIsSystem = systemFirst && IsSystemNamespace(name);
                if (targetIsSystem != candIsSystem)
                {
                    if (targetIsSystem) return position;
                    index = position + 1;
                    continue;
                }
                if (string.Compare(name, namespaceName, StringComparison.OrdinalIgnoreCase) > 0)
                    return position;
            }
            index = position + 1;
        }

        return index;
    }

    private static IEnumerable<INamespaceSymbol> GetAllNamespaces(INamespaceSymbol root)
    {
        yield return root;
        foreach (INamespaceSymbol child in root.GetNamespaceMembers())
            foreach (INamespaceSymbol nested in GetAllNamespaces(child))
                yield return nested;
    }
}
