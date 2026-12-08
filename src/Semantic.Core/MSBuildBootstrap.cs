using Microsoft.Build.Locator;

namespace Semantic.Core;

/// <summary>
/// MSBuildLocator may be registered exactly once per process, and must run before any
/// Microsoft.Build / MSBuildWorkspace type is loaded. Every entry point (daemon, tests,
/// harness) funnels through here so the choice of MSBuild instance is made in one place.
///
/// We register by explicit SDK path rather than <c>QueryVisualStudioInstances()</c>: the
/// latter's hostfxr-based discovery returns nothing when the host app runs on the
/// Microsoft.AspNetCore.App shared framework (the daemon), even though it works from a plain
/// console. An explicit path is deterministic across host types.
/// </summary>
public static class MSBuildBootstrap
{
    private static readonly object _gate = new();
    private static bool _registered;
    private static string _description = "(not registered)";

    /// <summary>Registers the deterministic MSBuild instance and returns its description.</summary>
    public static string EnsureRegistered()
    {
        lock (_gate)
        {
            if (_registered) return _description;

            var sdkDir = FindNewestSdkWithMSBuild();
            if (sdkDir is not null)
            {
                MSBuildLocator.RegisterMSBuildPath(sdkDir);
                _description = $"SDK MSBuild @ {sdkDir}";
            }
            else
            {
                // Last resort: the flaky query. Prefer the .NET SDK instance if any surface.
                var instance = MSBuildLocator.QueryVisualStudioInstances()
                    .OrderByDescending(i => i.Version)
                    .FirstOrDefault(i => i.DiscoveryType == DiscoveryType.DotNetSdk)
                    ?? MSBuildLocator.QueryVisualStudioInstances().OrderByDescending(i => i.Version).First();
                MSBuildLocator.RegisterInstance(instance);
                _description = $"{instance.Name} {instance.Version} [{instance.DiscoveryType}]";
            }

            _registered = true;
            Console.Error.WriteLine($"[msbuild] registered {_description}");
            return _description;
        }
    }

    /// <summary>
    /// Newest <c>&lt;dotnetRoot&gt;/sdk/&lt;version&gt;</c> that actually contains MSBuild.dll.
    /// The newest installed .NET SDK loads multi-target net8/net8-windows configurations cleanly,
    /// so newest-wins is safe here.
    /// </summary>
    private static string? FindNewestSdkWithMSBuild()
    {
        foreach (var root in CandidateDotnetRoots())
        {
            var sdkRoot = Path.Combine(root, "sdk");
            if (!Directory.Exists(sdkRoot)) continue;

            var best = Directory.GetDirectories(sdkRoot)
                .Select(d => (dir: d, ver: ParseVersion(Path.GetFileName(d))))
                .Where(x => x.ver is not null && File.Exists(Path.Combine(x.dir, "MSBuild.dll")))
                .OrderByDescending(x => x.ver)
                .Select(x => x.dir)
                .FirstOrDefault();

            if (best is not null) return best;
        }
        return null;
    }

    private static IEnumerable<string> CandidateDotnetRoots()
    {
        if (Environment.GetEnvironmentVariable("DOTNET_ROOT") is { Length: > 0 } envRoot)
            yield return envRoot;

        // When launched via the muxer, the process is dotnet(.exe); its directory is the root.
        var proc = Environment.ProcessPath;
        if (proc is not null)
        {
            var name = Path.GetFileNameWithoutExtension(proc);
            if (string.Equals(name, "dotnet", StringComparison.OrdinalIgnoreCase))
                yield return Path.GetDirectoryName(proc)!;
        }

        yield return @"C:\Program Files\dotnet";
    }

    private static Version? ParseVersion(string name)
    {
        // SDK folder names may carry a prerelease suffix, e.g. "10.0.100-preview.1".
        var core = name.Split('-')[0];
        return Version.TryParse(core, out var v) ? v : null;
    }
}
