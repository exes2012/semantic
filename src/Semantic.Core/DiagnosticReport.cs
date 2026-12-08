namespace Semantic.Core;

/// <summary>Diagnostics returned for a scope, including intentionally suppressed entries.</summary>
public sealed record DiagnosticReport(IReadOnlyList<string> Items, int Suppressed);
