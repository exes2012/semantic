using Semantic.Core.Text;

namespace Semantic.Core;

public sealed partial class WorkspaceHost
{
    private async Task<(ResultPage<object>? Page, string? Error, bool Grouped)> SearchTextAsync(string query, string kind,
        JsonElement? arguments, int offset, int limit, CancellationToken ct)
    {
        TextQuery? search = TextQuery.Parse(query, kind == "regex", arguments, out string? error);
        if (search is null) return (null, error, false);
        var hits = new List<TextHit>();
        int pathMatches = 0;
        await foreach ((string File, string? Project, string Text) source in SearchSourcesAsync(search, ct))
        {
            if (search.Project is not null && !string.Equals(source.Project, search.Project, StringComparison.OrdinalIgnoreCase)) continue;
            if (!search.AcceptsPath(source.File)) continue;
            pathMatches++;
            if (source.Project is null && source.File.EndsWith(".cs", StringComparison.OrdinalIgnoreCase))
                search.NotCompiled.Add(source.File);
            hits.AddRange(search.Scan(source.File, source.Text));
            if (hits.Count >= (offset + limit) * 4) break;
        }
        if (pathMatches == 0 && (search.PathFilter is not null || search.Project is not null))
            return (null, NoFileMatched(search), search.Grouped);
        return (search.Page(hits, offset, limit), null, search.Grouped);
    }

    private string NoFileMatched(TextQuery search)
    {
        string projects = string.Join(", ", CurrentSolution.Projects.Select(project => project.Name).Distinct().Order());
        return search.Project is not null && !CurrentSolution.Projects.Any(project =>
                string.Equals(project.Name, search.Project, StringComparison.OrdinalIgnoreCase))
            ? $"No project named '{search.Project}'. Projects: {projects}."
            : $"The path filter '{search.PathFilter}' matched no searchable file. Paths are relative to {Path.GetDirectoryName(SolutionPath)}; " +
              "a plain path names a file or a whole directory, '*' and '**' are wildcards.";
    }

    private async IAsyncEnumerable<(string File, string? Project, string Text)> SearchSourcesAsync(
        TextQuery search,
        [System.Runtime.CompilerServices.EnumeratorCancellation] CancellationToken ct)
    {
        var known = new HashSet<string>(StringComparer.OrdinalIgnoreCase);
        foreach (Project project in CurrentSolution.Projects)
            foreach (Document document in project.Documents)
            {
                if (document.FilePath is null || !search.AcceptsExtension(document.FilePath) || TextQuery.IsExcludedPath(Relative(document.FilePath)))
                    continue;
                string file = Relative(document.FilePath);
                if (!known.Add(file)) continue;
                yield return (file, project.Name, (await document.GetTextAsync(ct)).ToString());
            }
        if (search.Project is not null) yield break;
        foreach (string filePath in search.EnumerateFiles(Path.GetDirectoryName(SolutionPath)!))
        {
            string file = Relative(filePath);
            if (!known.Add(file) || !search.AcceptsPath(file)) continue;
            string? text = await TextQuery.ReadAsync(filePath, ct);
            if (text is not null) yield return (file, null, text);
        }
    }
}
