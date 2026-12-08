#pragma warning disable CA1502, CA1506 // Solution edits intentionally combine symbol resolution, syntax rewrites, hierarchy, and invocation mapping.
namespace Semantic.Core;

public sealed partial class WorkspaceHost
{
    private async Task<(IReadOnlyDictionary<string, string> writes, string? error)> PrepareChangeSignatureAsync(
        string symbolId, string declaration, JsonElement arguments, CancellationToken ct)
    {
        var (resolved, node) = await ResolveAsync(symbolId, ct);
        if (resolved is not IMethodSymbol method || node is not BaseMethodDeclarationSyntax methodNode ||
            method.MethodKind != MethodKind.Ordinary)
            return (new Dictionary<string, string>(), "change_signature target must be an ordinary source method.");

        string normalizedDeclaration = declaration.Trim();
        if (!normalizedDeclaration.EndsWith(';') && !normalizedDeclaration.EndsWith('}'))
            normalizedDeclaration += ";";
        MemberDeclarationSyntax? parsed = SyntaxFactory.ParseMemberDeclaration(normalizedDeclaration);
        if (parsed is not MethodDeclarationSyntax newDeclaration || parsed.ContainsDiagnostics)
            return (new Dictionary<string, string>(), "change_signature.declaration must be a valid method declaration.");
        if (newDeclaration.ParameterList.Parameters.Any(parameter => parameter.Modifiers.Any(SyntaxKind.ParamsKeyword)) ||
            method.Parameters.Any(parameter => parameter.IsParams))
            return (new Dictionary<string, string>(), "change_signature refuses params-array methods.");

        var newParameters = newDeclaration.ParameterList.Parameters;
        if (newParameters.Select(parameter => parameter.Identifier.ValueText)
            .Distinct(StringComparer.Ordinal).Count() != newParameters.Count)
            return (new Dictionary<string, string>(), "change_signature requires unique parameter names.");

        bool allowRefKindChange = arguments.ValueKind == JsonValueKind.Object &&
            arguments.TryGetProperty("allowRefKindChange", out JsonElement allowRef) &&
            allowRef.ValueKind == JsonValueKind.True;
        var oldByName = method.Parameters.ToDictionary(parameter => parameter.Name, StringComparer.Ordinal);
        foreach (ParameterSyntax parameter in newParameters)
        {
            if (oldByName.TryGetValue(parameter.Identifier.ValueText, out IParameterSymbol? oldParameter) &&
                RefKindFromSyntax(parameter) != oldParameter.RefKind && !allowRefKindChange)
                return (new Dictionary<string, string>(), $"change_signature refuses ref/out change for '{oldParameter.Name}' without explicit allowRefKindChange.");
        }

        var defaults = ReadArgumentDefaults(arguments, out string? defaultsError);
        if (defaultsError is not null) return (new Dictionary<string, string>(), defaultsError);
        string[] added = newParameters.Select(parameter => parameter.Identifier.ValueText)
            .Where(name => !oldByName.ContainsKey(name)).ToArray();
        string[] missingDefaults = added.Where(name => !defaults.ContainsKey(name)).ToArray();
        if (missingDefaults.Length > 0)
            return (new Dictionary<string, string>(),
                $"change_signature requires arguments.argumentDefaults for added parameter(s): {string.Join(", ", missingDefaults)}.");

        var hierarchy = await CollectSignatureHierarchyAsync(method, ct);
        if (hierarchy.Error is not null) return (new Dictionary<string, string>(), hierarchy.Error);
        var solution = CurrentSolution;
        var edits = new Dictionary<DocumentId, Dictionary<SyntaxNode, Func<SyntaxNode, SyntaxNode>>>();
        foreach (IMethodSymbol hierarchyMethod in hierarchy.Symbols)
        {
            SyntaxReference? syntaxReference = hierarchyMethod.DeclaringSyntaxReferences.FirstOrDefault();
            if (syntaxReference is null)
                return (new Dictionary<string, string>(), "change_signature refuses a partial hierarchy with an unavailable declaration.");
            SyntaxNode hierarchyNode = await syntaxReference.GetSyntaxAsync(ct);
            if (hierarchyNode is not BaseMethodDeclarationSyntax hierarchyDeclaration)
                return (new Dictionary<string, string>(), "change_signature found an unsupported hierarchy declaration.");
            Document? hierarchyDocument = solution.GetDocument(hierarchyNode.SyntaxTree);
            if (hierarchyDocument is null) return (new Dictionary<string, string>(), "A hierarchy declaration is outside the active solution.");
            ParameterListSyntax oldParams = hierarchyDeclaration.ParameterList;
            ParameterListSyntax replacementParameters = newDeclaration.ParameterList
                .WithTriviaFrom(oldParams)
                .WithAdditionalAnnotations(Formatter.Annotation);
            AddEdit(hierarchyDocument.Id, oldParams, _ => replacementParameters);

            if (hierarchyDeclaration is MethodDeclarationSyntax methodDecl &&
                !string.Equals(methodDecl.ReturnType.ToString().Trim(), newDeclaration.ReturnType.ToString().Trim(), StringComparison.Ordinal))
            {
                TypeSyntax replacementReturnType = newDeclaration.ReturnType
                    .WithTriviaFrom(methodDecl.ReturnType)
                    .WithAdditionalAnnotations(Formatter.Annotation);
                AddEdit(hierarchyDocument.Id, methodDecl.ReturnType, _ => replacementReturnType);
            }
        }

        var seenCalls = new HashSet<string>(StringComparer.Ordinal);
        foreach (IMethodSymbol hierarchyMethod in hierarchy.Symbols)
        {
            IEnumerable<ReferencedSymbol> references = await SymbolFinder.FindReferencesAsync(hierarchyMethod, solution, ct);
            foreach (ReferenceLocation location in references.SelectMany(reference => reference.Locations)
                         .Where(location => location.Location.IsInSource))
            {
                Document? referenceDocument = solution.GetDocument(location.Document.Id);
                SyntaxNode? referenceRoot = referenceDocument is null ? null : await referenceDocument.GetSyntaxRootAsync(ct);
                if (referenceDocument is null || referenceRoot is null) continue;
                SyntaxNode referenceNode = referenceRoot.FindNode(location.Location.SourceSpan, getInnermostNodeForTie: true);
                InvocationExpressionSyntax? invocation = referenceNode.AncestorsAndSelf()
                    .OfType<InvocationExpressionSyntax>().FirstOrDefault();
                SemanticModel? semanticModel = await referenceDocument.GetSemanticModelAsync(ct);
                if (invocation is null)
                {
                    IOperation? operation = semanticModel?.GetOperation(referenceNode, ct);
                    if (operation is IMethodReferenceOperation || operation?.Parent is IMethodReferenceOperation)
                        return (new Dictionary<string, string>(),
                            "change_signature refuses method group usage; rewrite the delegate explicitly first.");
                    return (new Dictionary<string, string>(),
                        "change_signature found an unsupported method reference, likely a method group.");
                }
                string callKey = $"{referenceDocument.Id}:{invocation.SpanStart}:{invocation.Span.Length}";
                if (!seenCalls.Add(callKey)) continue;
                bool isReducedExtension = hierarchyMethod.IsExtensionMethod &&
                    semanticModel?.GetSymbolInfo(invocation, ct).Symbol is IMethodSymbol { ReducedFrom: not null };
                _ = RewriteSignatureInvocation(invocation, hierarchyMethod, newParameters, defaults,
                    isReducedExtension, out string? rewriteError);
                if (rewriteError is not null)
                    return (new Dictionary<string, string>(), rewriteError);
                IMethodSymbol capturedMethod = hierarchyMethod;
                AddEdit(referenceDocument.Id, invocation, current =>
                    RewriteSignatureInvocation((InvocationExpressionSyntax)current, capturedMethod,
                        newParameters, defaults, isReducedExtension, out _) ?? current);
            }
        }

        foreach (KeyValuePair<DocumentId, Dictionary<SyntaxNode, Func<SyntaxNode, SyntaxNode>>> group in edits)
        {
            Document? document = solution.GetDocument(group.Key);
            if (document is null) continue;
            SyntaxNode? root = await document.GetSyntaxRootAsync(ct);
            if (root is null) continue;
            // ReplaceNodes applies transformations bottom-up so nested calls like Wrap(Wrap(s))
            // and recursive invocations inside the edited method body are all preserved cleanly.
            SyntaxNode updatedRoot = root.ReplaceNodes(
                group.Value.Keys,
                (original, rewritten) => group.Value[original](rewritten));
            Document formatted = await Formatter.FormatAsync(document.WithSyntaxRoot(updatedRoot),
                Formatter.Annotation, cancellationToken: ct);
            solution = solution.WithDocumentText(group.Key, await formatted.GetTextAsync(ct));
        }

        var changes = await SolutionChangesAsync(CurrentSolution, solution, ct);
        return changes.Writes.Count == 0
            ? (changes.Writes, "change_signature produced no source changes.")
            : (changes.Writes, null);

        void AddEdit(DocumentId documentId, SyntaxNode targetNode, Func<SyntaxNode, SyntaxNode> transform)
        {
            if (!edits.TryGetValue(documentId, out Dictionary<SyntaxNode, Func<SyntaxNode, SyntaxNode>>? map))
                edits[documentId] = map = new Dictionary<SyntaxNode, Func<SyntaxNode, SyntaxNode>>();
            map[targetNode] = transform;
        }
    }

    private async Task<(IReadOnlyList<IMethodSymbol> Symbols, string? Error)> CollectSignatureHierarchyAsync(
        IMethodSymbol method, CancellationToken ct)
    {
        IMethodSymbol root = method;
        while (root.OverriddenMethod is IMethodSymbol overridden) root = overridden;
        var symbols = new List<IMethodSymbol> { method };
        if (!SymbolEqualityComparer.Default.Equals(root, method)) symbols.Add(root);
        if (root.IsVirtual || root.IsAbstract || root.ContainingType.TypeKind == TypeKind.Interface)
        {
            IEnumerable<ISymbol> implementations = await SymbolFinder.FindImplementationsAsync(root, CurrentSolution,
                cancellationToken: ct);
            symbols.AddRange(implementations.OfType<IMethodSymbol>());
            foreach (IMethodSymbol candidate in await SourceMethodsAsync(ct))
            {
                if (candidate.OverriddenMethod is not null &&
                    OverridesRoot(candidate, root) || ImplementsRoot(candidate, root))
                    symbols.Add(candidate);
            }
        }
        var distinct = symbols.Where(candidate => candidate.DeclaringSyntaxReferences.Any())
            .Distinct<IMethodSymbol>(SymbolEqualityComparer.Default).ToArray();
        if (symbols.Any(candidate => !candidate.DeclaringSyntaxReferences.Any()) &&
            (root.IsVirtual || root.IsAbstract || root.ContainingType.TypeKind == TypeKind.Interface))
            return (Array.Empty<IMethodSymbol>(), "change_signature refuses a partial hierarchy with an unavailable override or implementation.");
        return (distinct, null);

        bool OverridesRoot(IMethodSymbol candidate, IMethodSymbol baseMethod)
        {
            for (IMethodSymbol? current = candidate.OverriddenMethod; current is not null; current = current.OverriddenMethod)
                if (SymbolEqualityComparer.Default.Equals(current.OriginalDefinition, baseMethod.OriginalDefinition)) return true;
            return false;
        }

        bool ImplementsRoot(IMethodSymbol candidate, IMethodSymbol interfaceMethod) =>
            interfaceMethod.ContainingType.TypeKind == TypeKind.Interface &&
            candidate.ContainingType.FindImplementationForInterfaceMember(interfaceMethod) is IMethodSymbol implementation &&
            SymbolEqualityComparer.Default.Equals(implementation.OriginalDefinition, candidate.OriginalDefinition);
    }

    private async Task<IReadOnlyList<IMethodSymbol>> SourceMethodsAsync(CancellationToken ct)
    {
        var methods = new List<IMethodSymbol>();
        foreach (Project project in CurrentSolution.Projects)
            foreach (Document document in project.Documents)
            {
                SyntaxNode? root = await document.GetSyntaxRootAsync(ct);
                SemanticModel? model = await document.GetSemanticModelAsync(ct);
                if (root is null || model is null) continue;
                foreach (BaseMethodDeclarationSyntax declaration in root.DescendantNodes().OfType<BaseMethodDeclarationSyntax>())
                    if (model.GetDeclaredSymbol(declaration, ct) is IMethodSymbol method) methods.Add(method);
            }
        return methods;
    }

    private static Dictionary<string, ExpressionSyntax> ReadArgumentDefaults(JsonElement arguments, out string? error)
    {
        var defaults = new Dictionary<string, ExpressionSyntax>(StringComparer.Ordinal);
        error = null;
        if (arguments.ValueKind != JsonValueKind.Object || !arguments.TryGetProperty("argumentDefaults", out JsonElement value))
            return defaults;
        if (value.ValueKind != JsonValueKind.Object)
        {
            error = "arguments.argumentDefaults must be an object mapping parameter names to C# expressions.";
            return defaults;
        }
        foreach (JsonProperty property in value.EnumerateObject())
        {
            if (property.Value.ValueKind != JsonValueKind.String)
            {
                error = $"arguments.argumentDefaults['{property.Name}'] must be a C# expression string.";
                return defaults;
            }
            ExpressionSyntax expression = Microsoft.CodeAnalysis.CSharp.SyntaxFactory.ParseExpression(property.Value.GetString()!);
            if (expression.ContainsDiagnostics)
            {
                error = $"Default expression for added parameter '{property.Name}' is not valid C# syntax.";
                return defaults;
            }
            defaults[property.Name] = expression;
        }
        return defaults;
    }

    private static InvocationExpressionSyntax? RewriteSignatureInvocation(InvocationExpressionSyntax invocation,
        IMethodSymbol calledMethod, SeparatedSyntaxList<ParameterSyntax> newParameters,
        Dictionary<string, ExpressionSyntax> defaults, bool isReducedExtension, out string? error)
    {
        error = null;
        ImmutableArray<IParameterSymbol> oldParameters = isReducedExtension && calledMethod.Parameters.Length > 0
            ? calledMethod.Parameters.RemoveAt(0)
            : calledMethod.Parameters;
        ParameterSyntax[] targetParameters = isReducedExtension && newParameters.Count > 0 &&
            newParameters[0].Modifiers.Any(SyntaxKind.ThisKeyword)
            ? newParameters.Skip(1).ToArray()
            : newParameters.ToArray();

        var positional = new List<ArgumentSyntax?>();
        var named = new Dictionary<string, ArgumentSyntax>(StringComparer.Ordinal);
        int positionalIndex = 0;
        foreach (ArgumentSyntax argument in invocation.ArgumentList.Arguments)
        {
            if (argument.NameColon is not null)
            {
                string name = argument.NameColon.Name.Identifier.ValueText;
                if (!oldParameters.Any(parameter => parameter.Name == name))
                {
                    error = $"Named argument '{name}' cannot be mapped to the old signature.";
                    return null;
                }
                if (!named.TryAdd(name, argument))
                {
                    error = $"Duplicate named argument '{name}' cannot be mapped safely.";
                    return null;
                }
                continue;
            }
            if (positionalIndex >= oldParameters.Length)
            {
                error = "Invocation contains more positional arguments than the old signature.";
                return null;
            }
            while (positional.Count <= positionalIndex) positional.Add(null);
            positional[positionalIndex++] = argument;
        }

        var output = new List<ArgumentSyntax>();
        for (int newIndex = 0; newIndex < targetParameters.Length; newIndex++)
        {
            ParameterSyntax parameter = targetParameters[newIndex];
            string name = parameter.Identifier.ValueText;
            ArgumentSyntax? argument = named.GetValueOrDefault(name);
            if (argument is null && oldParameters.Select((item, index) => (item, index))
                    .FirstOrDefault(pair => pair.item.Name == name).item is IParameterSymbol old)
            {
                int oldIndex = Array.IndexOf(oldParameters.ToArray(), old);
                argument = oldIndex >= 0 && oldIndex < positional.Count ? positional[oldIndex] : null;
            }
            if (argument is null && defaults.TryGetValue(name, out ExpressionSyntax? defaultExpression))
                argument = SyntaxFactory.Argument(defaultExpression);
            if (argument is null && parameter.Default is null)
            {
                bool hasLaterArgument = targetParameters.Skip(newIndex + 1).Any(next =>
                    named.ContainsKey(next.Identifier.ValueText) ||
                    oldParameters.Any(old => old.Name == next.Identifier.ValueText &&
                        Array.IndexOf(oldParameters.ToArray(), old) < positional.Count));
                if (hasLaterArgument)
                {
                    error = $"Omitted argument for '{name}' cannot be reordered safely.";
                    return null;
                }
                continue;
            }
            if (argument is null && parameter.Default is not null)
                argument = SyntaxFactory.Argument(parameter.Default.Value);
            if (argument is null) continue;
            output.Add(argument);
        }
        return invocation.WithArgumentList(invocation.ArgumentList.WithArguments(SyntaxFactory.SeparatedList(output)))
            .WithAdditionalAnnotations(Formatter.Annotation);
    }

    private static RefKind RefKindFromSyntax(ParameterSyntax parameter) =>
        parameter.Modifiers.Any(SyntaxKind.OutKeyword) ? RefKind.Out :
        parameter.Modifiers.Any(SyntaxKind.RefKeyword) ? RefKind.Ref :
        parameter.Modifiers.Any(SyntaxKind.InKeyword) ? RefKind.In : RefKind.None;

    private sealed record SolutionChanges(IReadOnlyDictionary<string, string> Writes, IReadOnlyList<string> Deletes);

    private static async Task<SolutionChanges> SolutionChangesAsync(
        Solution oldSolution, Solution newSolution, CancellationToken ct)
    {
        var writes = new Dictionary<string, string>(StringComparer.OrdinalIgnoreCase);
        var deletes = new HashSet<string>(StringComparer.OrdinalIgnoreCase);
        foreach (var change in newSolution.GetChanges(oldSolution).GetProjectChanges())
        {
            foreach (var id in change.GetChangedDocuments().Concat(change.GetAddedDocuments()))
            {
                var document = newSolution.GetDocument(id);
                if (document?.FilePath is not null)
                    writes[document.FilePath] = (await document.GetTextAsync(ct)).ToString();
            }
            foreach (var id in change.GetRemovedDocuments())
            {
                var document = oldSolution.GetDocument(id);
                if (document?.FilePath is not null) deletes.Add(document.FilePath);
            }
        }
        return new SolutionChanges(writes, deletes.Order(StringComparer.OrdinalIgnoreCase).ToArray());
    }

    private static async Task<IReadOnlyDictionary<string, string>> SolutionWritesAsync(
        Solution oldSolution, Solution newSolution, CancellationToken ct)
    {
        return (await SolutionChangesAsync(oldSolution, newSolution, ct)).Writes;
    }

}
