#pragma warning disable CA1502, CA1506 // Degraded workspace creation intentionally bridges syntax-only Roslyn and repository diagnostics.
namespace Semantic.Core;

public sealed partial class WorkspaceHost
{
    /// <summary>
    /// Lists non-test projects that declare package references but have no usable restore output.
    /// </summary>
    /// <remarks>
    /// A single unrestored project is a warning about that project. Only a solution where every
    /// package-consuming project is unrestored is genuinely unusable, and callers decide that.
    /// </remarks>
    /// <param name="solution">Loaded solution.</param>
    /// <returns>One diagnostic line per unrestored project, in solution order.</returns>
    private static List<string> GetUnrestoredProjects(Solution solution)
    {
        var result = new List<string>();
        foreach (Project project in solution.Projects)
        {
            if (IsTestProject(project)) continue;
            if (project.FilePath is null || !File.Exists(project.FilePath)) continue;
            try
            {
                string projectDirectory = Path.GetDirectoryName(project.FilePath)!;
                XElement[] packageReferences = XDocument.Load(project.FilePath).Descendants()
                    .Where(element => element.Name.LocalName == "PackageReference").ToArray();
                if (packageReferences.Length == 0) continue;
                string? assetsPath = FindProjectAssetsFile(projectDirectory);
                if (assetsPath is null)
                {
                    result.Add($"Project '{project.Name}' has package references but no " +
                        $"project.assets.json was found under '{Path.Combine(projectDirectory, "obj")}'.");
                    continue;
                }
                using JsonDocument assets = JsonDocument.Parse(File.ReadAllText(assetsPath));
                if (!assets.RootElement.TryGetProperty("libraries", out JsonElement libraries) ||
                    libraries.ValueKind != JsonValueKind.Object)
                    result.Add($"Project '{project.Name}' has package references but its assets " +
                        $"file has no libraries object: {assetsPath}");
            }
            catch (System.Xml.XmlException ex)
            {
                result.Add($"Project '{project.Name}' project file could not be parsed while checking packages: {ex.Message}");
            }
            catch (IOException ex)
            {
                result.Add($"Project '{project.Name}' package assets could not be read: {ex.Message}");
            }
            catch (JsonException ex)
            {
                result.Add($"Project '{project.Name}' package assets are invalid JSON: {ex.Message}");
            }
            catch (UnauthorizedAccessException ex)
            {
                result.Add($"Project '{project.Name}' package assets could not be accessed: {ex.Message}");
            }
        }
        return result;
    }

    /// <summary>Counts non-test projects that declare at least one package reference.</summary>
    /// <param name="solution">Loaded solution.</param>
    private static int CountPackageConsumingProjects(Solution solution) =>
        solution.Projects.Count(project => !IsTestProject(project) && project.FilePath is not null &&
            File.Exists(project.FilePath) && SafeHasPackageReference(project.FilePath));

    private static bool SafeHasPackageReference(string projectFilePath)
    {
        try
        {
            return XDocument.Load(projectFilePath).Descendants()
                .Any(element => element.Name.LocalName == "PackageReference");
        }
        catch (System.Xml.XmlException)
        {
            // An unparseable project file cannot prove it consumes packages; the per-project
            // diagnostic above already reports it.
            return false;
        }
        catch (IOException)
        {
            // A file-system race means this pass cannot prove that the project consumes packages.
            // Failing open keeps one unreadable project from forcing the whole loaded solution into
            // degraded mode; GetUnrestoredProjects records a diagnostic when its own read succeeds.
            return false;
        }
        catch (UnauthorizedAccessException)
        {
            // Access denial likewise cannot prove that every package-consuming project is
            // unrestored, so do not let this aggregate count trigger whole-solution degradation.
            return false;
        }
    }

    /// <summary>
    /// Locates the NuGet assets file for a project directory.
    /// </summary>
    /// <remarks>
    /// Repositories that build one solution against several SDK or host versions redirect
    /// <c>BaseIntermediateOutputPath</c> to <c>obj/$(Configuration)/</c>. Probing only the default
    /// location reports every project in such a repository as unrestored, which no amount of
    /// restoring can fix.
    /// </remarks>
    /// <param name="projectDirectory">Directory containing the project file.</param>
    /// <returns>Full path to the assets file, or <see langword="null"/> when none exists.</returns>
    public static string? FindProjectAssetsFile(string projectDirectory)
    {
        string objDirectory = Path.Combine(projectDirectory, "obj");
        if (!Directory.Exists(objDirectory)) return null;
        string direct = Path.Combine(objDirectory, "project.assets.json");
        if (File.Exists(direct)) return direct;
        return Directory.EnumerateFiles(objDirectory, "project.assets.json", SearchOption.AllDirectories)
            .OrderBy(path => path.Length)
            .ThenBy(path => path, StringComparer.OrdinalIgnoreCase)
            .ThenBy(path => path, StringComparer.Ordinal)
            .FirstOrDefault();
    }

    /// <summary>
    /// Finds the configuration a per-configuration layout (<c>obj/$(Configuration)/</c>) was restored for
    /// when the active configuration was never restored.
    /// </summary>
    /// <remarks>
    /// <see cref="FindProjectAssetsFile"/> accepts any configuration's assets, so such a project looks
    /// restored, yet MSBuild resolves no package for the active configuration: every type from a
    /// package (a host API, WebView2) becomes an error type and the load answers wrongly instead of failing.
    /// </remarks>
    /// <param name="projectDirectory">Directory containing the project file.</param>
    /// <param name="configuration">Active build configuration.</param>
    /// <returns>The restored configuration's folder name, or <see langword="null"/> when the active
    /// configuration is restored, nothing is, or the layout is not per-configuration.</returns>
    public static string? FindOtherConfigurationRestore(string projectDirectory, string configuration)
    {
        string objDirectory = Path.Combine(projectDirectory, "obj");
        if (File.Exists(Path.Combine(objDirectory, "project.assets.json")) ||
            File.Exists(Path.Combine(objDirectory, configuration, "project.assets.json")))
            return null;
        string? assets = FindProjectAssetsFile(projectDirectory);
        string? folder = assets is null ? null : Path.GetDirectoryName(assets);
        return folder is not null && string.Equals(Path.GetDirectoryName(folder), objDirectory, StringComparison.OrdinalIgnoreCase)
            ? Path.GetFileName(folder)
            : null;
    }

    /// <summary>One diagnostic per package-consuming project restored only for another configuration.</summary>
    /// <remarks>Kept apart from <see cref="GetUnrestoredProjects"/>: the project still compiles its own
    /// code, so it must not count toward degrading the whole solution to syntax-only.</remarks>
    private static List<string> GetOtherConfigurationRestores(Solution solution, string configuration)
    {
        var result = new List<string>();
        foreach (Project project in solution.Projects)
        {
            if (IsTestProject(project) || project.FilePath is null || !File.Exists(project.FilePath) ||
                !SafeHasPackageReference(project.FilePath))
                continue;
            try
            {
                if (FindOtherConfigurationRestore(Path.GetDirectoryName(project.FilePath)!, configuration) is string restored)
                    result.Add($"Project '{project.Name}' is restored only for configuration '{restored}', not the active " +
                        $"'{configuration}', so its package references are unresolved. Run: dotnet restore " +
                        $"-p:Configuration=\"{configuration}\" and reload the workspace.");
            }
            catch (IOException ex)
            {
                result.Add($"Project '{project.Name}' restore layout could not be read: {ex.Message}");
            }
            catch (UnauthorizedAccessException ex)
            {
                result.Add($"Project '{project.Name}' restore layout could not be accessed: {ex.Message}");
            }
        }
        return result;
    }

    /// <summary>
    /// Turns NETSDK1005 into an actionable recovery step. A repository whose target framework is derived from the
    /// build configuration restores per configuration, so assets restored for another one silently degrade the load.
    /// </summary>
    private static void AddRestoreHint(List<string> warnings, string configuration)
    {
        if (!warnings.Any(warning => warning.Contains("NETSDK1005", StringComparison.Ordinal))) return;
        warnings.Add($"Assets were restored for a different target framework than configuration '{configuration}' " +
            $"selects. Run: dotnet restore -p:Configuration=\"{configuration}\" and reload the workspace.");
    }

    private static (AdhocWorkspace Workspace, Solution Solution) CreateDegradedWorkspace(string solutionPath,
        List<string> warnings)
    {
        string root = Path.GetDirectoryName(solutionPath)!;
        var workspace = new AdhocWorkspace();
        ProjectId projectId = ProjectId.CreateNewId("Degraded");
        ProjectInfo projectInfo = ProjectInfo.Create(projectId, Microsoft.CodeAnalysis.VersionStamp.Create(), "Degraded", "Degraded",
            LanguageNames.CSharp, filePath: Path.Combine(root, "degraded.csproj"),
            compilationOptions: new CSharpCompilationOptions(OutputKind.DynamicallyLinkedLibrary));
        Solution solution = workspace.CurrentSolution.AddProject(projectInfo);
        IEnumerable<string> files;
        try
        {
            files = Directory.EnumerateFiles(root, "*.cs", SearchOption.AllDirectories)
                .Where(file => WorkspaceFileFilter.ShouldObserve(file, root))
                .Order(StringComparer.OrdinalIgnoreCase)
                .ToArray();
        }
        catch (IOException ex)
        {
            warnings.Add($"Degraded source enumeration failed: {ex.Message}");
            files = Array.Empty<string>();
        }
        catch (UnauthorizedAccessException ex)
        {
            warnings.Add($"Degraded source enumeration was partially denied: {ex.Message}");
            files = Array.Empty<string>();
        }

        foreach (string file in files)
        {
            try
            {
                SourceText source = SourceText.From(File.ReadAllText(file), _utf8NoBom);
                solution = solution.AddDocument(DocumentId.CreateNewId(projectId), Path.GetFileName(file), source,
                    filePath: file);
            }
            catch (IOException ex)
            {
                warnings.Add($"Degraded source read failed for {Path.GetFileName(file)}: {ex.Message}");
            }
            catch (UnauthorizedAccessException ex)
            {
                warnings.Add($"Degraded source read was denied for {Path.GetFileName(file)}: {ex.Message}");
            }
        }

        if (!workspace.TryApplyChanges(solution))
            warnings.Add("Degraded workspace could not apply its in-memory solution snapshot.");
        return (workspace, workspace.CurrentSolution);
    }

    internal string DegradedMessage()
    {
        if (AutoRestore is { Attempted: true, Succeeded: false } ar)
        {
            string reason = !string.IsNullOrWhiteSpace(ar.Error) ? ar.Error : ar.Summary;
            return $"degraded: restore failed ({reason})";
        }
        return "degraded workspace: semantic operations are unavailable until the solution loads.";
    }

    internal string[]? DegradedReasons()
    {
        if (!Degraded) return null;
        if (AutoRestore is { Attempted: true, Succeeded: false })
            return [DegradedMessage()];
        return LoadWarnings.Count > 0
            ? [LoadWarnings[0]]
            : ["MSBuild solution failed to load; using degraded syntax-only workspace."];
    }
}
