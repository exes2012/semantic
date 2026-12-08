namespace Semantic.Core;

public sealed partial class WorkspaceHost
{
    /// <summary>The dotnet target and test filter for a build/test request. A target that is neither a file nor a
    /// directory is read as a project name, then (for test) as a test class or method name run through the test
    /// project that declares it. Haiku bench h5 e2: target "QaAccessGateTests" failed with MSB1009 and the agent
    /// globbed for the csproj and retried.</summary>
    private (string Target, string? Filter) ResolveDotnetTarget(AgentRequest request, string verb, string resolvedPath)
    {
        string? filter = Arg(request.Arguments ?? default, "filter");
        string? name = request.Target?.Trim();
        if (string.IsNullOrEmpty(name) || File.Exists(resolvedPath) || Directory.Exists(resolvedPath))
            return (resolvedPath, filter);
        Solution solution = CurrentSolution;
        Project? named = solution.Projects.FirstOrDefault(project => project.FilePath is not null &&
            (project.Name.Equals(name, StringComparison.OrdinalIgnoreCase) ||
             Path.GetFileNameWithoutExtension(project.FilePath).Equals(name, StringComparison.OrdinalIgnoreCase)));
        if (named?.FilePath is not null) return (named.FilePath, filter);
        if (verb != "test") return (resolvedPath, filter);
        string[] parts = name.Split('.', StringSplitOptions.RemoveEmptyEntries);
        Project? owner = solution.Projects.Where(IsTestProject).FirstOrDefault(project => project.Documents.Any(document =>
            parts.Any(part => string.Equals(Path.GetFileNameWithoutExtension(document.FilePath), part, StringComparison.OrdinalIgnoreCase))));
        return (owner?.FilePath ?? SolutionPath, filter ?? $"FullyQualifiedName~{name}");
    }
}
