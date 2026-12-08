namespace Semantic.Core;

/// <summary>One entry in a file outline: a type or member, signature only, no body.</summary>
/// <param name="Id">Roslyn documentation comment identifier.</param>
/// <param name="Kind">Symbol kind.</param>
/// <param name="Signature">Formatted declaration signature.</param>
/// <param name="StartLine">One-based start line.</param>
/// <param name="EndLine">One-based end line.</param>
public sealed record SymbolOutlineEntry(
    string Id,
    string Kind,
    string Signature,
    int StartLine,
    int EndLine);

/// <summary>Detail of a single symbol. <see cref="Version"/> is the concurrency token.</summary>
/// <param name="Id">Roslyn documentation comment identifier.</param>
/// <param name="Kind">Symbol kind.</param>
/// <param name="Signature">Formatted declaration signature.</param>
/// <param name="FilePath">Absolute source path.</param>
/// <param name="StartLine">One-based start line.</param>
/// <param name="EndLine">One-based end line.</param>
/// <param name="Version">Member content hash.</param>
/// <param name="Body">Optional source body or merged type skeleton.</param>
public sealed record SymbolDetail(
    string Id,
    string Kind,
    string Signature,
    string FilePath,
    int StartLine,
    int EndLine,
    string Version,
    string? Body);

/// <summary>Result of a write. Status is one of: Applied, Rebased, Conflict, Error.</summary>
/// <param name="Status">Write status.</param>
/// <param name="NewVersion">Optional updated version token.</param>
/// <param name="Message">Optional status message.</param>
/// <param name="Diagnostics">Post-edit diagnostics.</param>
public sealed record EditResult(
    string Status,
    string? NewVersion,
    string? Message,
    IReadOnlyList<string> Diagnostics)
{
    /// <summary>Creates an error edit result.</summary>
    /// <param name="message">Error message.</param>
    public static EditResult Error(string message) =>
        new("Error", null, message, Array.Empty<string>());

    /// <summary>Creates a conflict edit result.</summary>
    /// <param name="message">Conflict message.</param>
    public static EditResult Conflict(string message) =>
        new("Conflict", null, message, Array.Empty<string>());
}
