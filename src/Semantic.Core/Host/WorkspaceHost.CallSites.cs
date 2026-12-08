namespace Semantic.Core;

public sealed partial class WorkspaceHost
{
    private const int MaxCallSitesPerCaller = 12;
    private const int MaxCallSiteText = 160;

    /// <summary>The lines inside a direct caller that reference one of <paramref name="targets"/>, as "line: code".
    /// Haiku bench h3: without them the agent re-read every caller's file range just to see the call, and could
    /// not tell that one method calls the target twice.</summary>
    private async Task<string[]?> CallSitesAsync(SyntaxNode caller, HashSet<string> targets, CancellationToken ct)
    {
        if (CurrentSolution.GetDocument(caller.SyntaxTree) is not { } document ||
            await document.GetSemanticModelAsync(ct) is not { } model) return null;
        SortedSet<int> lines = CallSiteLines(caller, model, targets, ct);
        if (lines.Count == 0) return null;
        SourceText text = await caller.SyntaxTree.GetTextAsync(ct);
        string[] shown = [.. lines.Take(MaxCallSitesPerCaller).Select(line =>
        {
            string code = text.Lines[line].ToString().Trim();
            return $"{line + 1}: {(code.Length > MaxCallSiteText ? code[..MaxCallSiteText] + "…" : code)}";
        })];
        // Haiku bench q9: a cap of five silently turned six call sites into five. A cut list says it was cut.
        return lines.Count <= MaxCallSitesPerCaller ? shown
            : [.. shown, $"+{lines.Count - MaxCallSitesPerCaller} more call sites (lines {string.Join(", ", lines.Skip(MaxCallSitesPerCaller).Select(line => line + 1))})"];
    }

    private static SortedSet<int> CallSiteLines(SyntaxNode caller, SemanticModel model, HashSet<string> targets,
        CancellationToken ct)
    {
        var lines = new SortedSet<int>();
        foreach (SimpleNameSyntax name in caller.DescendantNodes().OfType<SimpleNameSyntax>())
        {
            ISymbol? bound = model.GetSymbolInfo(name, ct).Symbol;
            if (bound is IMethodSymbol { ReducedFrom: { } reduced }) bound = reduced;
            if (bound?.OriginalDefinition.GetDocumentationCommentId() is { } boundId && targets.Contains(boundId))
                lines.Add(name.GetLocation().GetLineSpan().StartLinePosition.Line);
        }
        return lines;
    }

    /// <summary>A zero that says what was searched. Haiku bench h5 q4: "Semantic callers." with 0 items sent the
    /// agent to references and a 345-hit text search to confirm a correct zero.</summary>
    private static string EmptyGraphSummary(string view) =>
        $"No {view}: the symbol resolved and every project of this solution, tests included, was searched, so zero is " +
        "the exact answer here. Code in another unit (a TypeScript front end, another solution) is not compiled with it: " +
        "search kind=\"text\" there.";
}
