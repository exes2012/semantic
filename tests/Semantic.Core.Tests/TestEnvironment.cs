#pragma warning disable CS1591 // Test fixtures are executable contracts, not public library API.
using System.Runtime.CompilerServices;

namespace Semantic.Core.Tests;

internal static class TestEnvironment
{
    /// <summary>
    /// Redirects durable ratchet baselines into the test run. Without this the suite would write
    /// entries for throwaway temp solutions into the developer's real state directory.
    /// </summary>
    [ModuleInitializer]
    internal static void Initialize()
    {
        string directory = Path.Combine(Path.GetTempPath(), "semantic-test-baselines",
            Guid.NewGuid().ToString("N"));
        Environment.SetEnvironmentVariable("SEMANTIC_BASELINE_DIR", directory);
    }
}
