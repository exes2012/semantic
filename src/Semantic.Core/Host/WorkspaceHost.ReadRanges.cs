namespace Semantic.Core;

public sealed partial class WorkspaceHost
{
    private static readonly Regex _fileLineTarget = new(@"^(?<file>.+\.[A-Za-z0-9]+):L?(?<start>\d+)(?:\s*-\s*L?(?<end>\d+))?$",
        RegexOptions.Compiled | RegexOptions.CultureInvariant);

    /// <summary>Agents ask for lines in every shape: "file.cs:40-80", view "40-80", or arguments startLine/endLine
    /// without view="range". Haiku bench h2: each shape fell through to the file outline, and the agent retried it
    /// three to six times before falling back to its own Read. Every shape becomes one explicit range view.</summary>
    private static AgentRequest NormalizeLineRange(AgentRequest request)
    {
        bool body = string.Equals(request.View?.Trim(), "body", StringComparison.OrdinalIgnoreCase);
        if (!body && !IsPlainFileView(request.View)) return request;
        if (!body && _fileLineTarget.Match(request.Target?.Trim() ?? string.Empty) is { Success: true } match)
        {
            int start = int.Parse(match.Groups["start"].Value, System.Globalization.CultureInfo.InvariantCulture);
            (int from, int to) = match.Groups["end"].Success
                ? (start, int.Parse(match.Groups["end"].Value, System.Globalization.CultureInfo.InvariantCulture))
                : (Math.Max(1, start - 10), start + 40);
            return request with { Target = match.Groups["file"].Value, View = $"{from}-{Math.Max(from, to)}" };
        }
        if (ParseLineRange(request.View).Start is null && ArgumentInt(request.Arguments, "startLine") is int startLine)
        {
            int endLine = ArgumentInt(request.Arguments, "endLine") ?? startLine + 59;
            return request with { View = $"{Math.Max(1, startLine)}-{Math.Max(startLine, endLine)}" };
        }
        return LinesFromOffset(request);
    }

    /// <summary>offset/limit on a file with no view are the native Read's line window ("offset 245, limit 20"):
    /// Haiku bench h8 q10 got the file outline for it.</summary>
    private static AgentRequest LinesFromOffset(AgentRequest request)
    {
        bool noView = string.IsNullOrWhiteSpace(request.View) || string.Equals(request.View.Trim(), "auto", StringComparison.OrdinalIgnoreCase);
        if (!noView || request.Offset is not (> 0 and var offset) || !Path.HasExtension(request.Target?.Trim() ?? string.Empty))
            return request;
        int count = request.Limit is > 0 and var limit ? limit : 60;
        return request with { View = $"{offset}-{offset + count - 1}", Offset = null, Limit = null };
    }

    /// <summary>A symbol view (callers, body...) aimed at "file.cs:15" means the symbol declared on that line.</summary>
    private async Task<AgentRequest> ResolveFileLineSymbolAsync(AgentRequest request, CancellationToken ct)
    {
        if (IsPlainFileView(request.View) || string.IsNullOrWhiteSpace(request.Target) ||
            !_fileLineTarget.IsMatch(request.Target.Trim())) return request;
        return await SymbolAtFileLineAsync(request.Target, ct) is { } symbolId ? request with { Target = symbolId } : request;
    }

    private static bool IsPlainFileView(string? view) =>
        string.IsNullOrWhiteSpace(view) || ParseLineRange(view).Start is not null ||
        view.Trim().ToLowerInvariant() is "auto" or "outline" or "range" or "content";
}
