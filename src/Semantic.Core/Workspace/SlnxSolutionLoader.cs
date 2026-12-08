using System.Xml;

namespace Semantic.Core.Workspace;

/// <summary>
/// Loads <c>.slnx</c> solutions that Roslyn 4.11 cannot open through
/// <c>MSBuildWorkspace.OpenSolutionAsync</c> (the text-based .sln parser rejects XML with MSB5010).
/// The XML is parsed for <c>&lt;Project Path="…" /&gt;</c> entries and every project is opened through
/// <c>MSBuildWorkspace.OpenProjectAsync</c>, which accumulates projects (and their transitive
/// project references) into one workspace solution (spec §7.1).
/// </summary>
public static class SlnxSolutionLoader
{
    /// <summary>Outcome of an <c>.slnx</c> load.</summary>
    /// <param name="Solution">The merged workspace solution (possibly empty when nothing loaded).</param>
    /// <param name="Warnings">Non-fatal load diagnostics; one line per unloadable project.</param>
    public sealed record Result(Solution Solution, IReadOnlyList<string> Warnings);

    /// <summary>Reads the deduplicated project paths declared by an <c>.slnx</c> file.</summary>
    /// <param name="slnxPath">Full path to the <c>.slnx</c> file.</param>
    /// <param name="warnings">Optional sink for malformed-XML diagnostics.</param>
    /// <returns>Absolute project paths in declaration order, deduplicated by normalized path.</returns>
    public static IReadOnlyList<string> ReadProjectPaths(string slnxPath, ICollection<string>? warnings = null)
    {
        string fullPath = Path.GetFullPath(slnxPath);
        string directory = Path.GetDirectoryName(fullPath)!;
        XDocument document;
        try
        {
            document = XDocument.Load(fullPath);
        }
        catch (XmlException ex)
        {
            warnings?.Add($"{fullPath}: .slnx file is not valid XML ({ex.Message}).");
            return [];
        }
        catch (Exception ex) when (ex is IOException or UnauthorizedAccessException)
        {
            warnings?.Add($"{fullPath}: .slnx file could not be read ({ex.GetType().Name}: {ex.Message}).");
            return [];
        }

        List<string> projects = [];
        HashSet<string> seen = new(StringComparer.OrdinalIgnoreCase);
        foreach (XElement element in document.Descendants().Where(node => node.Name.LocalName == "Project"))
        {
            string? path = element.Attribute("Path")?.Value;
            if (string.IsNullOrWhiteSpace(path)) continue;
            string projectPath;
            try
            {
                projectPath = Path.GetFullPath(Path.Combine(directory, path.Replace('\\', Path.DirectorySeparatorChar)));
            }
            catch (Exception ex) when (ex is ArgumentException or NotSupportedException or PathTooLongException)
            {
                warnings?.Add($"{fullPath}: invalid project path '{path}' ({ex.GetType().Name}: {ex.Message}).");
                continue;
            }
            if (seen.Add(NormalizeKey(projectPath))) projects.Add(projectPath);
        }
        return projects;
    }

    /// <summary>Opens every project declared by an <c>.slnx</c> file into one accumulated solution.</summary>
    /// <param name="workspace">Workspace that accumulates the loaded projects.</param>
    /// <param name="slnxPath">Full path to the <c>.slnx</c> file.</param>
    /// <param name="ct">Cancellation token.</param>
    /// <returns>The merged solution plus per-project load warnings.</returns>
    public static async Task<Result> LoadAsync(MSBuildWorkspace workspace, string slnxPath,
        CancellationToken ct = default)
    {
        string fullPath = Path.GetFullPath(slnxPath);
        List<string> warnings = [];
        IReadOnlyList<string> projectPaths = ReadProjectPaths(fullPath, warnings);
        if (projectPaths.Count == 0)
        {
            warnings.Add($"{fullPath}: .slnx file declares no loadable projects.");
            return new(workspace.CurrentSolution, warnings);
        }

        Solution? batched = await TryOpenThroughSolutionFileAsync(workspace, fullPath, projectPaths, warnings, ct)
            .ConfigureAwait(false);
        if (batched is not null) return new(batched, warnings);

        bool loadedAny = false;
        foreach (string projectPath in projectPaths)
        {
            if (!File.Exists(projectPath))
            {
                warnings.Add($"{fullPath}: project '{projectPath}' declared by the .slnx file does not exist.");
                continue;
            }
            try
            {
                // OpenProjectAsync reuses already-loaded projects and adds the project plus its
                // transitive project references to the running solution, so iteration accumulates.
                await workspace.OpenProjectAsync(projectPath, cancellationToken: ct).ConfigureAwait(false);
                loadedAny = true;
            }
            catch (OperationCanceledException) when (ct.IsCancellationRequested)
            {
                throw;
            }
            catch (Exception ex) when (ex is InvalidOperationException or IOException or UnauthorizedAccessException
                                           or ArgumentException or NotSupportedException or AggregateException
                                           or IndexOutOfRangeException)
            {
                warnings.Add($"{fullPath}: project '{projectPath}' could not be loaded ({ex.GetType().Name}: {ex.Message}).");
            }
        }

        Solution solution = workspace.CurrentSolution;
        if (!loadedAny && solution.ProjectIds.Count == 0)
            warnings.Add($"{fullPath}: no project from the .slnx file could be loaded.");
        return new(solution, warnings);
    }

    /// <summary>Opens the projects through a transient classic <c>.sln</c> beside the <c>.slnx</c>.
    /// <c>OpenSolutionAsync</c> evaluates projects as a batch, while one <c>OpenProjectAsync</c> per
    /// project is sequential: 22 projects took 30-36 s one by one and 9 s as a batch. The file sits
    /// in the .slnx directory so <c>$(SolutionDir)</c> and <c>Solution.FilePath</c>'s directory stay
    /// right, and it is deleted as soon as MSBuild has parsed it. Any failure returns null and the
    /// caller falls back to the sequential path.</summary>
    private static async Task<Solution?> TryOpenThroughSolutionFileAsync(MSBuildWorkspace workspace, string slnxPath,
        IReadOnlyList<string> projectPaths, List<string> warnings, CancellationToken ct)
    {
        string directory = Path.GetDirectoryName(slnxPath)!;
        List<string> existing = projectPaths.Where(File.Exists).ToList();
        if (existing.Count == 0) return null;
        RemoveStaleTransients(directory, warnings);
        string transient = Path.Combine(directory, $"{TransientPrefix}{Environment.ProcessId}.sln");
        try
        {
            await File.WriteAllTextAsync(transient, ClassicSolutionWriter.Write(directory, existing), ct).ConfigureAwait(false);
            Solution solution = await workspace.OpenSolutionAsync(transient, cancellationToken: ct).ConfigureAwait(false);
            warnings.AddRange(projectPaths.Except(existing).Select(missing =>
                $"{slnxPath}: project '{missing}' declared by the .slnx file does not exist."));
            return solution;
        }
        catch (OperationCanceledException) when (ct.IsCancellationRequested)
        {
            throw;
        }
#pragma warning disable CA1031 // Any failure of the fast path must fall back to the per-project loader, never fail the load.
        catch (Exception ex)
#pragma warning restore CA1031
        {
            warnings.Add($"{slnxPath}: batched load failed, loading projects one by one ({ex.GetType().Name}: {ex.Message}).");
            return null;
        }
        finally
        {
            try { File.Delete(transient); }
            catch (Exception ex) when (ex is IOException or UnauthorizedAccessException)
            {
                warnings.Add($"{slnxPath}: transient solution '{transient}' could not be deleted ({ex.Message}).");
            }
        }
    }

    /// <summary>File-name prefix of the transient solution; workspace discovery must not treat
    /// such a file as a solution of its own.</summary>
    public const string TransientPrefix = ".semantic-load-";

    /// <summary>True for a transient solution written by a loader (possibly one that was killed).</summary>
    /// <param name="fileName">File name without directory.</param>
    public static bool IsTransientSolution(string fileName) =>
        fileName.StartsWith(TransientPrefix, StringComparison.OrdinalIgnoreCase);

    /// <summary>A daemon killed while MSBuild parsed its transient solution never reached the
    /// <c>finally</c> that deletes it; files of processes that no longer run are removed here.</summary>
    private static void RemoveStaleTransients(string directory, List<string> warnings)
    {
        foreach (string file in Directory.EnumerateFiles(directory, TransientPrefix + "*.sln"))
        {
            string pidText = Path.GetFileNameWithoutExtension(file)[TransientPrefix.Length..];
            if (int.TryParse(pidText, out int pid) && pid != Environment.ProcessId && IsRunning(pid)) continue;
            try { File.Delete(file); }
            catch (Exception ex) when (ex is IOException or UnauthorizedAccessException)
            {
                warnings.Add($"stale transient solution '{file}' could not be deleted ({ex.Message}).");
            }
        }
    }

    private static bool IsRunning(int pid)
    {
        try
        {
            using System.Diagnostics.Process process = System.Diagnostics.Process.GetProcessById(pid);
            return !process.HasExited;
        }
        catch (ArgumentException)
        {
            return false;
        }
    }

    private static string NormalizeKey(string path) =>
        Path.GetFullPath(path).TrimEnd(Path.DirectorySeparatorChar).ToLowerInvariant();
}
