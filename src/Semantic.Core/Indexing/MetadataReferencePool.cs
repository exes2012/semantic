namespace Semantic.Core.Indexing;

/// <summary>
/// Thread-safe pool of <see cref="PortableExecutableReference"/> instances shared across projects and
/// solution reloads, keyed by canonical assembly path, last-write timestamp, and reference properties.
/// </summary>
internal static class MetadataReferencePool
{
    private readonly record struct PoolKey(string FullPath, long LastWriteTimeUtcTicks, MetadataReferenceProperties Properties);

    private static readonly ConcurrentDictionary<PoolKey, PortableExecutableReference> _pool = new();
    private static long _hits;
    private static long _misses;

    /// <summary>Total cached reference instances currently held in the pool.</summary>
    public static int Count => _pool.Count;

    /// <summary>Cumulative number of pool hits.</summary>
    public static long HitCount => Interlocked.Read(ref _hits);

    /// <summary>Cumulative number of pool misses (new PE references created).</summary>
    public static long MissCount => Interlocked.Read(ref _misses);

    /// <summary>Clears the pool and resets counters (used by tests).</summary>
    public static void Clear()
    {
        _pool.Clear();
        Interlocked.Exchange(ref _hits, 0);
        Interlocked.Exchange(ref _misses, 0);
    }

    /// <summary>Gets or creates a shared <see cref="PortableExecutableReference"/> for an assembly on disk.</summary>
    public static PortableExecutableReference GetOrAdd(string filePath, MetadataReferenceProperties properties)
    {
        string normalized = NormalizeKeyPath(filePath);
        long ticks = File.GetLastWriteTimeUtc(normalized).Ticks;
        var key = new PoolKey(normalized, ticks, properties);

        if (_pool.TryGetValue(key, out PortableExecutableReference? existing))
        {
            Interlocked.Increment(ref _hits);
            return existing;
        }

        Interlocked.Increment(ref _misses);
        PortableExecutableReference created = MetadataReference.CreateFromFile(normalized, properties);
        return _pool.GetOrAdd(key, created);
    }

    /// <summary>
    /// Replaces duplicate <see cref="PortableExecutableReference"/> instances across all projects in
    /// <paramref name="solution"/> with shared pooled references so PE metadata is not duplicated per project or reload.
    /// </summary>
    public static Solution DeduplicateReferences(Solution solution)
    {
        Solution current = solution;
        foreach (ProjectId projectId in solution.ProjectIds)
        {
            Project? project = current.GetProject(projectId);
            if (project is null || project.MetadataReferences.Count == 0) continue;

            List<MetadataReference>? updated = null;
            for (int index = 0; index < project.MetadataReferences.Count; index++)
            {
                MetadataReference original = project.MetadataReferences[index];
                if (original is not PortableExecutableReference peRef || string.IsNullOrWhiteSpace(peRef.FilePath))
                    continue;

                PortableExecutableReference? pooled = TryPoolReference(peRef);
                if (pooled is null || ReferenceEquals(pooled, original)) continue;

                updated ??= [.. project.MetadataReferences];
                updated[index] = pooled;
            }

            if (updated is not null)
                current = current.WithProjectMetadataReferences(projectId, updated);
        }

        return current;
    }

    private static PortableExecutableReference? TryPoolReference(PortableExecutableReference reference)
    {
        try
        {
            string fullPath = NormalizeKeyPath(reference.FilePath!);
            if (!File.Exists(fullPath)) return null;
            long ticks = File.GetLastWriteTimeUtc(fullPath).Ticks;
            var key = new PoolKey(fullPath, ticks, reference.Properties);
            if (_pool.TryGetValue(key, out PortableExecutableReference? existing))
            {
                Interlocked.Increment(ref _hits);
                return existing;
            }

            Interlocked.Increment(ref _misses);
            // Reuse the already-constructed MSBuild reference as the canonical pooled instance
            // so we avoid even an extra CreateFromFile allocation on the first sight of an assembly.
            return _pool.GetOrAdd(key, reference);
        }
        catch (Exception ex) when (ex is IOException or UnauthorizedAccessException or ArgumentException)
        {
            Console.Error.WriteLine($"[ref-pool] skipped '{reference.FilePath}': {ex.Message}");
            return null;
        }
    }

    private static string NormalizeKeyPath(string path) =>
        Path.GetFullPath(path).Replace('/', '\\').ToLowerInvariant();
}
