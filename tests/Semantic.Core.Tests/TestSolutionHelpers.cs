#pragma warning disable CS1591 // Test helpers are executable test support, not public library API.
using System.Diagnostics;

namespace Semantic.Core.Tests;

internal static class TestSolutionHelpers
{
    private const string OfflineClearNuGetConfig = """
        <?xml version="1.0" encoding="utf-8"?>
        <configuration>
          <packageSources>
            <clear />
          </packageSources>
        </configuration>
        """;

    internal static void WriteOfflineClearNuGetConfig(string directory) =>
        File.WriteAllText(Path.Combine(directory, "nuget.config"), OfflineClearNuGetConfig);

    internal static Task WriteOfflineClearNuGetConfigAsync(string directory) =>
        File.WriteAllTextAsync(Path.Combine(directory, "nuget.config"), OfflineClearNuGetConfig);

    internal static async Task TryWriteLocalPackageNuGetConfigAsync(string directory, string packageId, string version)
    {
        string? globalPackages = Environment.GetEnvironmentVariable("NUGET_PACKAGES");
        if (string.IsNullOrWhiteSpace(globalPackages))
        {
            string userProfile = Environment.GetFolderPath(Environment.SpecialFolder.UserProfile);
            if (!string.IsNullOrWhiteSpace(userProfile))
                globalPackages = Path.Combine(userProfile, ".nuget", "packages");
        }

        if (string.IsNullOrWhiteSpace(globalPackages))
            return;

        string pkgDir = Path.Combine(globalPackages, packageId.ToLowerInvariant(), version);
        if (!Directory.Exists(pkgDir) || !Directory.EnumerateFiles(pkgDir, "*.nupkg").Any())
            return;

        string escapedDir = pkgDir
            .Replace("&", "&amp;", StringComparison.Ordinal)
            .Replace("\"", "&quot;", StringComparison.Ordinal)
            .Replace("<", "&lt;", StringComparison.Ordinal);

        string config = $"""
            <?xml version="1.0" encoding="utf-8"?>
            <configuration>
              <packageSources>
                <clear />
                <add key="local-cache" value="{escapedDir}" />
              </packageSources>
            </configuration>
            """;
        await File.WriteAllTextAsync(Path.Combine(directory, "nuget.config"), config);
    }

    internal static void TryDeleteDirectory(string path)
    {
        try
        {
            if (Directory.Exists(path))
                Directory.Delete(path, recursive: true);
        }
        catch (Exception ex) when (ex is IOException or UnauthorizedAccessException)
        {
            Trace.TraceWarning($"Ignoring temp directory cleanup failure for '{path}': {ex.Message}");
        }
    }

    internal static void TryDeleteFile(string path)
    {
        try
        {
            if (File.Exists(path))
                File.Delete(path);
        }
        catch (Exception ex) when (ex is IOException or UnauthorizedAccessException)
        {
            Trace.TraceWarning($"Ignoring temp file cleanup failure for '{path}': {ex.Message}");
        }
    }
}

#pragma warning restore CS1591
