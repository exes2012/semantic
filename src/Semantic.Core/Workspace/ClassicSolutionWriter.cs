using System.Globalization;

namespace Semantic.Core.Workspace;

/// <summary>Writes a minimal classic <c>.sln</c> for a list of projects, so a <c>.slnx</c> can be
/// opened through the batched <c>MSBuildWorkspace.OpenSolutionAsync</c> path.</summary>
public static class ClassicSolutionWriter
{
    /// <summary>Minimal classic solution text. Display names are made unique because the classic
    /// format rejects two projects with one name (MSB5004), which .slnx allows.</summary>
    /// <param name="directory">Directory the project paths are made relative to.</param>
    /// <param name="projectPaths">Absolute project paths.</param>
    public static string Write(string directory, IReadOnlyList<string> projectPaths)
    {
        var text = new StringBuilder();
        text.Append("\r\nMicrosoft Visual Studio Solution File, Format Version 12.00\r\n# Visual Studio Version 17\r\n");
        Dictionary<string, int> names = new(StringComparer.OrdinalIgnoreCase);
        foreach (string projectPath in projectPaths)
        {
            string name = Path.GetFileNameWithoutExtension(projectPath);
            int count = names[name] = names.GetValueOrDefault(name) + 1;
            if (count > 1) name += "." + count.ToString(CultureInfo.InvariantCulture);
            string relative = Path.GetRelativePath(directory, projectPath).Replace('/', '\\');
            text.Append(CultureInfo.InvariantCulture,
                $"Project(\"{ProjectTypeGuid(projectPath)}\") = \"{name}\", \"{relative}\", \"{StableGuid(projectPath)}\"\r\nEndProject\r\n");
        }
        text.Append("Global\r\nEndGlobal\r\n");
        return text.ToString();
    }

    private static string ProjectTypeGuid(string projectPath) => Path.GetExtension(projectPath).ToLowerInvariant() switch
    {
        ".vbproj" => "{778DAE3C-4631-46EA-AA77-85C1314464D9}",
        ".fsproj" => "{F2A71F9B-5D33-465A-A702-920D77279786}",
        _ => "{9A19103F-16F7-4668-BE54-9A1E7A4F7556}",
    };

    private static string StableGuid(string projectPath) =>
        new Guid(SHA256.HashData(Encoding.UTF8.GetBytes(Path.GetFullPath(projectPath).ToLowerInvariant()))[..16]).ToString("B").ToUpperInvariant();
}
