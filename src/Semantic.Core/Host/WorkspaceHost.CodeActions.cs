#pragma warning disable CA1502, CA1506 // Roslyn code-action adapters normalize provider, trust, and formatting branches.
namespace Semantic.Core;

public sealed partial class WorkspaceHost
{
    /// <summary>Formats a source file transactionally.</summary>
    /// <param name="filePath">File path.</param>
    /// <param name="ct">Cancellation token.</param>
    public async Task<EditResult> FormatFileAsync(string filePath, CancellationToken ct = default)
    {
        Document? document = FindDocument(filePath);
        if (document?.FilePath is null) return EditResult.Error($"No document matches '{filePath}'.");
        SemaphoreSlim gate = _fileLocks.GetOrAdd(Path.GetFullPath(document.FilePath), _ => new SemaphoreSlim(1, 1));
        await gate.WaitAsync(ct).ConfigureAwait(false);
        try
        {
            document = FindDocument(filePath)!;
            Document formatted = await Formatter.FormatAsync(document, cancellationToken: ct).ConfigureAwait(false);
            string text = (await formatted.GetTextAsync(ct).ConfigureAwait(false)).ToString();
            WriteFileAtomic(document.FilePath!, text);
            PublishDocuments(FindDocuments(document.FilePath!).Select(d => d.Id).ToArray(), text);
            return new EditResult("Applied", null, "File formatted.", Array.Empty<string>());
        }
        finally { gate.Release(); }
    }

    /// <summary>Removes unused using directives from a file.</summary>
    /// <param name="filePath">File path.</param>
    /// <param name="ct">Cancellation token.</param>
    public async Task<EditResult> RemoveUnusedUsingsAsync(string filePath, CancellationToken ct = default)
    {
        Document? document = FindDocument(filePath);
        if (document?.FilePath is null) return EditResult.Error($"No document matches '{filePath}'.");
        string resolvedPath = document.FilePath;

        SemaphoreSlim gate = _fileLocks.GetOrAdd(Path.GetFullPath(resolvedPath), _ => new SemaphoreSlim(1, 1));
        await gate.WaitAsync(ct).ConfigureAwait(false);
        try
        {
            document = FindDocument(filePath)!;
            SemanticModel? model = await document.GetSemanticModelAsync(ct).ConfigureAwait(false);
            SyntaxNode? root = await document.GetSyntaxRootAsync(ct).ConfigureAwait(false);
            if (model is null || root is null) return EditResult.Error("No semantic model.");
            if (root is not CompilationUnitSyntax compUnit) return EditResult.Error("Not a compilation unit.");

            HashSet<TextSpan> unusedSpans = model.GetDiagnostics(cancellationToken: ct)
                .Where(diagnostic => diagnostic.Id == "CS8019")
                .Select(diagnostic => diagnostic.Location.SourceSpan)
                .ToHashSet();
            if (unusedSpans.Count == 0)
                return new EditResult("Applied", null, "No unused usings.", Array.Empty<string>());

            var newUsings = new List<UsingDirectiveSyntax>();
            SyntaxTriviaList leadingTriviaToPreserve = SyntaxTriviaList.Empty;
            foreach (UsingDirectiveSyntax usingDirective in compUnit.Usings)
            {
                if (unusedSpans.Contains(usingDirective.Span))
                {
                    leadingTriviaToPreserve = leadingTriviaToPreserve.AddRange(
                        usingDirective.GetLeadingTrivia().Where(trivia =>
                            trivia.Kind() is not (SyntaxKind.WhitespaceTrivia or SyntaxKind.EndOfLineTrivia)));
                }
                else if (leadingTriviaToPreserve.Count > 0)
                {
                    newUsings.Add(usingDirective.WithLeadingTrivia(
                        leadingTriviaToPreserve.AddRange(usingDirective.GetLeadingTrivia())));
                    leadingTriviaToPreserve = SyntaxTriviaList.Empty;
                }
                else
                {
                    newUsings.Add(usingDirective);
                }
            }

            SyntaxNode newRoot;
            if (newUsings.Count == 0 && leadingTriviaToPreserve.Count > 0)
            {
                if (compUnit.Members.Count > 0)
                {
                    MemberDeclarationSyntax firstMember = compUnit.Members[0];
                    MemberDeclarationSyntax newFirstMember = firstMember.WithLeadingTrivia(
                        leadingTriviaToPreserve.AddRange(firstMember.GetLeadingTrivia()));
                    newRoot = compUnit.WithUsings(SyntaxFactory.List<UsingDirectiveSyntax>())
                        .WithMembers(compUnit.Members.Replace(firstMember, newFirstMember));
                }
                else
                {
                    newRoot = compUnit.WithUsings(SyntaxFactory.List<UsingDirectiveSyntax>())
                        .WithTrailingTrivia(compUnit.GetTrailingTrivia().InsertRange(0, leadingTriviaToPreserve));
                }
            }
            else
            {
                newRoot = compUnit.WithUsings(SyntaxFactory.List(newUsings));
            }

            Document newDocument = await Formatter.FormatAsync(document.WithSyntaxRoot(newRoot),
                cancellationToken: ct).ConfigureAwait(false);
            string newText = (await newDocument.GetTextAsync(ct).ConfigureAwait(false)).ToString();
            WriteFileAtomic(resolvedPath, newText);
            PublishDocuments(FindDocuments(resolvedPath).Select(d => d.Id).ToArray(), newText);
            return new EditResult("Applied", null, $"Removed {unusedSpans.Count} unused using(s).", Array.Empty<string>());
        }
        finally { gate.Release(); }
    }

    /// <summary>Organizes and simplifies a source file.</summary>
    /// <param name="filePath">File path.</param>
    /// <param name="ct">Cancellation token.</param>
    public async Task<EditResult> OrganizeAndSimplifyAsync(string filePath, CancellationToken ct = default)
    {
        Document? document = FindDocument(filePath);
        if (document?.FilePath is null) return EditResult.Error($"No document matches '{filePath}'.");
        string resolvedPath = Path.GetFullPath(document.FilePath);
        SemaphoreSlim gate = _fileLocks.GetOrAdd(resolvedPath, _ => new SemaphoreSlim(1, 1));
        await gate.WaitAsync(ct).ConfigureAwait(false);
        try
        {
            document = FindDocument(filePath)!;
            Document imported = await ImportAdder.AddImportsAsync(document,
                document.Project.Solution.Options, ct).ConfigureAwait(false);
            Document simplified = await Simplifier.ReduceAsync(imported, cancellationToken: ct).ConfigureAwait(false);
            Document organized = await Formatter.OrganizeImportsAsync(simplified, ct).ConfigureAwait(false);
            Document formatted = await Formatter.FormatAsync(organized, cancellationToken: ct).ConfigureAwait(false);
            string text = (await formatted.GetTextAsync(ct).ConfigureAwait(false)).ToString();
            WriteFileAtomic(resolvedPath, text);
            PublishDocuments(FindDocuments(resolvedPath).Select(d => d.Id).ToArray(), text);
            IReadOnlyList<string> diagnostics = await CollectDiagnosticsAsync(document.Id, ct).ConfigureAwait(false);
            return new EditResult("Applied", null,
                "Names simplified, imports organized, and .editorconfig formatting applied.", diagnostics);
        }
        finally { gate.Release(); }
    }

    /// <summary>Gets available code actions for a file.</summary>
    /// <param name="filePath">File path.</param>
    /// <param name="ct">Cancellation token.</param>
    public async Task<IReadOnlyList<AvailableCodeAction>> GetAvailableCodeActionsAsync(
        string filePath, CancellationToken ct = default)
    {
        Document? document = FindDocument(filePath);
        if (document?.FilePath is null) return Array.Empty<AvailableCodeAction>();
        SemanticModel? model = await document.GetSemanticModelAsync(ct).ConfigureAwait(false);
        if (model is null) return Array.Empty<AvailableCodeAction>();

        var result = new List<AvailableCodeAction>();
        foreach (CodeFixProvider provider in LoadCodeFixProviders(document.Project))
        {
            foreach (Diagnostic diagnostic in model.GetDiagnostics(cancellationToken: ct)
                         .Where(diagnostic => provider.FixableDiagnosticIds.Contains(diagnostic.Id))
                         .Take(100))
            {
                var actions = new List<CodeAction>();
                await provider.RegisterCodeFixesAsync(new CodeFixContext(document, diagnostic,
                    (action, _) => actions.Add(action), ct)).ConfigureAwait(false);
                int? line = diagnostic.Location.IsInSource
                    ? diagnostic.Location.GetLineSpan().StartLinePosition.Line + 1
                    : null;
                result.AddRange(actions.Select(action => new AvailableCodeAction(diagnostic.Id,
                    action.Title, CodeActionTrust.Classify(diagnostic.Id),
                    Relative(document.FilePath), line)));
            }
        }
        return result.DistinctBy(action => (action.DiagnosticId, action.Title, action.File, action.Line)).ToArray();
    }

    /// <summary>Applies analyzer fixes selected by diagnostic or title.</summary>
    /// <param name="filePath">File path.</param>
    /// <param name="diagnosticId">Optional diagnostic identifier.</param>
    /// <param name="actionTitle">Optional action title.</param>
    /// <param name="ct">Cancellation token.</param>
    public async Task<EditResult> ApplyAnalyzerFixesAsync(string filePath,
        string? diagnosticId = null, string? actionTitle = null, CancellationToken ct = default)
    {
        Document? document = FindDocument(filePath);
        if (document?.FilePath is null) return EditResult.Error($"No document matches '{filePath}'.");
        string originalPath = document.FilePath;
        IReadOnlyList<CodeFixProvider> providers = LoadCodeFixProviders(document.Project);
        if (providers.Count == 0)
            return new EditResult("Applied", null, "No analyzer code-fix providers are configured.", Array.Empty<string>());

        int applied = 0;
        foreach (CodeFixProvider provider in providers)
        {
            for (int attempts = 0; attempts < 100; attempts++)
            {
                document = FindDocument(originalPath)!;
                SemanticModel? model = await document.GetSemanticModelAsync(ct).ConfigureAwait(false);
                if (model is null) break;
                Diagnostic? diagnostic = model.GetDiagnostics(cancellationToken: ct)
                    .FirstOrDefault(candidate => provider.FixableDiagnosticIds.Contains(candidate.Id) &&
                        ((diagnosticId is null && CodeActionTrust.CanAutoApply(candidate.Id)) ||
                         (diagnosticId is not null && candidate.Id.Equals(diagnosticId, StringComparison.OrdinalIgnoreCase))));
                if (diagnostic is null) break;

                var actions = new List<CodeAction>();
                await provider.RegisterCodeFixesAsync(new CodeFixContext(document, diagnostic,
                    (action, _) => actions.Add(action), ct)).ConfigureAwait(false);
                CodeAction? action = actionTitle is null
                    ? actions.FirstOrDefault()
                    : actions.FirstOrDefault(candidate =>
                        candidate.Title.Equals(actionTitle, StringComparison.OrdinalIgnoreCase));
                if (actionTitle is not null && action is null)
                    return EditResult.Error($"Code action '{actionTitle}' is not available for {diagnostic.Id}.");
                if (action is null) break;

                ImmutableArray<CodeActionOperation> operations = await action.GetOperationsAsync(ct).ConfigureAwait(false);
                Solution? changed = operations.OfType<ApplyChangesOperation>().LastOrDefault()?.ChangedSolution;
                Document? changedDocument = changed?.GetDocument(document.Id);
                if (changedDocument?.FilePath is null) break;
                string text = (await changedDocument.GetTextAsync(ct).ConfigureAwait(false)).ToString();
                if (text == (await document.GetTextAsync(ct).ConfigureAwait(false)).ToString()) break;
                WriteFileAtomic(changedDocument.FilePath, text);
                PublishDocuments(FindDocuments(changedDocument.FilePath).Select(d => d.Id).ToArray(), text);
                applied++;
            }
        }
        return new EditResult("Applied", null, $"Applied {applied} analyzer code fix(es).",
            await CollectDiagnosticsAsync(document.Id, ct).ConfigureAwait(false));
    }
}
