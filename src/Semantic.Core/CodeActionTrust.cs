namespace Semantic.Core;

/// <summary>Trust policy for applying analyzer code actions.</summary>
public static class CodeActionTrust
{
    private static readonly HashSet<string> _trusted = new(StringComparer.OrdinalIgnoreCase)
        { "CS8019", "IDE0005", "IDE0001", "IDE0049", "IDE0090" };
    private static readonly HashSet<string> _review = new(StringComparer.OrdinalIgnoreCase)
        { "CS0618", "CS0672", "IDE0060", "IDE0051", "IDE0052" };

    /// <summary>Classifies a diagnostic according to the code-action trust policy.</summary>
    /// <param name="diagnosticId">Diagnostic identifier.</param>
    public static string Classify(string diagnosticId) => _trusted.Contains(diagnosticId) ? "trusted"
        : _review.Contains(diagnosticId) ? "review"
        : diagnosticId.StartsWith("CS", StringComparison.OrdinalIgnoreCase) ? "review"
        : "experimental";

    /// <summary>Returns whether a diagnostic's action may be applied automatically.</summary>
    /// <param name="diagnosticId">Diagnostic identifier.</param>
    public static bool CanAutoApply(string diagnosticId) => _trusted.Contains(diagnosticId);
}
