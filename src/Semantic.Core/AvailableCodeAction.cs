namespace Semantic.Core;

/// <summary>Code action exposed by the diagnostic read contract.</summary>
/// <param name="DiagnosticId">Diagnostic identifier.</param>
/// <param name="Title">Action title.</param>
/// <param name="Trust">Action trust classification.</param>
/// <param name="File">Containing file.</param>
/// <param name="Line">Optional source line.</param>
public sealed record AvailableCodeAction(string DiagnosticId, string Title, string Trust, string File, int? Line);
