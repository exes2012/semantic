#pragma warning disable CA1502, CA1506 // Cleanup orchestrates formatting, import organization, auto-imports, and analyzer fixes.
using Semantic.Core.Operations;

namespace Semantic.Core;

public sealed partial class WorkspaceHost
{
    /// <summary>Previews or applies formatting, import cleanup, auto-imports, and analyzer code actions.</summary>
    /// <param name="request">Agent request.</param>
    /// <param name="ct">Cancellation token.</param>
    public async Task<AgentResult> CleanupAsync(AgentRequest request, CancellationToken ct = default)
    {
        await _mutationGate.WaitAsync(ct).ConfigureAwait(false);
        try
        {
            return await CleanupCoreAsync(request, ct).ConfigureAwait(false);
        }
        finally
        {
            _mutationGate.Release();
        }
    }

    private async Task<AgentResult> CleanupCoreAsync(AgentRequest request, CancellationToken ct)
    {
        FlushPendingDiskChanges();
        string profile = (request.Profile ?? request.Action)?.ToLowerInvariant() ?? "safe";
        string mode = request.Mode?.ToLowerInvariant() ?? "preview";
        if (mode is "apply" or "execute" or "write" or "run") mode = "commit";
        if (string.IsNullOrWhiteSpace(request.Target)) return AgentResult.Error("target file is required.");

        SyncDocumentIfChangedOnDisk(request.Target);

        if (profile == "code-actions")
        {
            IReadOnlyList<AvailableCodeAction> actions = await GetAvailableCodeActionsAsync(request.Target, ct).ConfigureAwait(false);
            return Ok($"Found {actions.Count} applicable Roslyn code action(s).", actions);
        }

        if (profile.StartsWith("analyzer-fix:", StringComparison.Ordinal))
        {
            string diagnosticId = profile["analyzer-fix:".Length..].ToUpperInvariant();
            string? actionTitle = Arg(request.Arguments ?? default, "title");
            if (!CodeActionTrust.CanAutoApply(diagnosticId) && mode != "commit")
                return AgentResult.Error($"{diagnosticId} is classified '{CodeActionTrust.Classify(diagnosticId)}'; use mode='commit' for explicit approval.");
            HashSet<string> before = (await GetDiagnosticsAsync("file", request.Target, ct: ct).ConfigureAwait(false)).ToHashSet();
            EditResult applied = await ApplyAnalyzerFixesAsync(request.Target, diagnosticId, actionTitle, ct).ConfigureAwait(false);
            HashSet<string> after = (await GetDiagnosticsAsync("file", request.Target, ct: ct).ConfigureAwait(false)).ToHashSet();
            return CleanupReceipt(applied, request.Target, profile, before, after);
        }

        if (profile is "auto_import" or "fix_imports" or "add_missing_usings")
        {
            Document? doc = FindDocument(request.Target);
            if (doc?.FilePath is null) return AgentResult.Error($"Document not found: {request.Target}");
            (string? updatedText, IReadOnlyList<string> addedNamespaces, string? error) =
                await AutoImportFixer.FixMissingUsingsAsync(doc, ct).ConfigureAwait(false);
            if (error is not null) return AgentResult.Error(error);
            if (updatedText is null || addedNamespaces.Count == 0)
                return Ok("No missing usings detected.", new { target = request.Target, addedNamespaces = Array.Empty<string>() });

            if (mode == "preview")
            {
                return Ok($"Missing usings preview: {addedNamespaces.Count} namespace(s) to add.", new
                {
                    target = request.Target,
                    addedNamespaces,
                });
            }

            WriteFileAtomic(doc.FilePath, updatedText);
            PublishDocument(doc.Id, updatedText);
            HashSet<string> after = (await GetDiagnosticsAsync("file", request.Target, ct: ct).ConfigureAwait(false)).ToHashSet();
            return Ok($"Auto-imported {addedNamespaces.Count} missing using directive(s).", new
            {
                target = request.Target,
                addedNamespaces,
                remainingDiagnostics = after.Take(10),
            });
        }

        if (mode == "preview")
        {
            (int changedLines, int beforeCount, int afterCount) = await PreviewCleanupAsync(request.Target, profile, ct).ConfigureAwait(false);
            return Ok("Cleanup preview; no files changed.", new
            {
                target = request.Target,
                profile,
                tasks = CleanupTasks(profile),
                changedLines,
                beforeDiagnostics = beforeCount,
                afterDiagnostics = afterCount,
            });
        }

        HashSet<string> beforeDiagnostics = (await GetDiagnosticsAsync("file", request.Target, ct: ct).ConfigureAwait(false)).ToHashSet();
        if (profile == "format")
        {
            EditResult edit = await FormatFileAsync(request.Target, ct).ConfigureAwait(false);
            HashSet<string> after = (await GetDiagnosticsAsync("file", request.Target, ct: ct).ConfigureAwait(false)).ToHashSet();
            return CleanupReceipt(edit, request.Target, profile, beforeDiagnostics, after);
        }

        EditResult imports = await RemoveUnusedUsingsAsync(request.Target, ct).ConfigureAwait(false);
        if (imports.Status == "Error") return Wrap(imports);
        EditResult formatted = await OrganizeAndSimplifyAsync(request.Target, ct).ConfigureAwait(false);
        EditResult fixes = profile is "full" or "analyzer-fix"
            ? await ApplyAnalyzerFixesAsync(request.Target, null, null, ct).ConfigureAwait(false)
            : new EditResult("Applied", null, "Analyzer fixes skipped by safe profile.", Array.Empty<string>());
        HashSet<string> afterDiagnostics = (await GetDiagnosticsAsync("file", request.Target, ct: ct).ConfigureAwait(false)).ToHashSet();
        return Ok("Cleanup applied.", new
        {
            imports = imports.Message,
            formatting = formatted.Message,
            analyzerFixes = fixes.Message,
            profile,
            receipt = new
            {
                file = request.Target,
                addedDiagnostics = afterDiagnostics.Except(beforeDiagnostics).Take(25),
                removedDiagnostics = beforeDiagnostics.Except(afterDiagnostics).Take(25),
                configuration = Configuration,
                solutionEpoch = SolutionEpoch,
            },
        });
    }

    private AgentResult CleanupReceipt(EditResult edit, string target, string profile,
        HashSet<string> before, HashSet<string> after) => new(edit.Status.ToLowerInvariant(), edit.Message ?? edit.Status,
        new
        {
            profile,
            receipt = new
            {
                file = target,
                addedDiagnostics = after.Except(before).Take(25),
                removedDiagnostics = before.Except(after).Take(25),
                configuration = Configuration,
                solutionEpoch = SolutionEpoch,
            },
        },
        new VersionStamp(SolutionEpoch));

    private SemanticReceipt CreateSemanticReceipt(IReadOnlyDictionary<string, string?> before,
        IReadOnlyDictionary<string, string> after, IReadOnlyList<string>? deletes = null)
    {
        static HashSet<string> Declarations(string source) => CSharpSyntaxTree.ParseText(source).GetRoot()
            .DescendantNodes().Where(IsDeclaration).Select(node => node switch
            {
                BaseTypeDeclarationSyntax type => $"type:{type.Identifier.ValueText}",
                MethodDeclarationSyntax method => $"method:{method.Identifier.ValueText}/{method.ParameterList.Parameters.Count}",
                PropertyDeclarationSyntax property => $"property:{property.Identifier.ValueText}",
                VariableDeclaratorSyntax field => $"field:{field.Identifier.ValueText}",
                _ => $"syntax:{node.RawKind}",
            }).ToHashSet(StringComparer.Ordinal);

        var added = new HashSet<string>(StringComparer.Ordinal);
        var removed = new HashSet<string>(StringComparer.Ordinal);
        int changedLines = 0;
        foreach (KeyValuePair<string, string> write in after)
        {
            string oldText = before.GetValueOrDefault(write.Key) ?? "";
            if (write.Key.EndsWith(".cs", StringComparison.OrdinalIgnoreCase))
            {
                HashSet<string> oldDeclarations = Declarations(oldText);
                HashSet<string> newDeclarations = Declarations(write.Value);
                added.UnionWith(newDeclarations.Except(oldDeclarations));
                removed.UnionWith(oldDeclarations.Except(newDeclarations));
            }
            changedLines += CountChangedLines(oldText, write.Value);
        }
        foreach (string path in deletes ?? Array.Empty<string>())
        {
            string oldText = before.GetValueOrDefault(path) ?? "";
            if (path.EndsWith(".cs", StringComparison.OrdinalIgnoreCase))
                removed.UnionWith(Declarations(oldText));
            changedLines += CountChangedLines(oldText, "");
        }
        return new SemanticReceipt(changedLines, added.Order().Take(50).ToArray(),
            removed.Order().Take(50).ToArray(),
            after.Keys.Concat(deletes ?? Array.Empty<string>()).Select(Relative).Order().Take(100).ToArray());
    }

    private async Task<(int changedLines, int beforeDiagnostics, int afterDiagnostics)> PreviewCleanupAsync(
        string filePath, string profile, CancellationToken ct)
    {
        Document? document = FindDocument(filePath);
        if (document is null) return (0, 0, 0);
        string original = (await document.GetTextAsync(ct).ConfigureAwait(false)).ToString();
        int before = (await CollectDiagnosticsAsync(document.Id, ct).ConfigureAwait(false)).Count;
        Document candidate = document;
        if (profile != "format")
        {
            SemanticModel? model = await candidate.GetSemanticModelAsync(ct).ConfigureAwait(false);
            if (model is not null && await candidate.GetSyntaxRootAsync(ct).ConfigureAwait(false) is CompilationUnitSyntax root)
            {
                HashSet<TextSpan> unused = model.GetDiagnostics(cancellationToken: ct)
                    .Where(d => d.Id == "CS8019")
                    .Select(d => d.Location.SourceSpan)
                    .ToHashSet();
                candidate = candidate.WithSyntaxRoot(root.WithUsings(
                    SyntaxFactory.List(root.Usings.Where(u => !unused.Contains(u.Span)))));
            }
            candidate = await Simplifier.ReduceAsync(candidate, cancellationToken: ct).ConfigureAwait(false);
            candidate = await Formatter.OrganizeImportsAsync(candidate, ct).ConfigureAwait(false);
        }
        candidate = await Formatter.FormatAsync(candidate, cancellationToken: ct).ConfigureAwait(false);
        string changedText = (await candidate.GetTextAsync(ct).ConfigureAwait(false)).ToString();
        SemanticModel? modelAfter = await candidate.GetSemanticModelAsync(ct).ConfigureAwait(false);
        int after = modelAfter?.GetDiagnostics(cancellationToken: ct)
            .Count(d => !d.IsSuppressed && d.Severity is DiagnosticSeverity.Error or DiagnosticSeverity.Warning) ?? 0;
        return (CountChangedLines(original, changedText), before, after);
    }
}
