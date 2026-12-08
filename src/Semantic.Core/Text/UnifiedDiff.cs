#pragma warning disable CA1502 // Unified diff counting intentionally handles multiple patch-line and hunk edge cases.
namespace Semantic.Core.Text;

internal static class UnifiedDiff
{
    private const int DiffContextLines = 2;
    private const int MaxEditDistance = 4000;
    private const long MaxTraceMemoryBytes = 16L * 1024 * 1024;

    public static int CountChangedLines(string before, string after)
    {
        string[] left = before.Replace("\r\n", "\n").Split('\n');
        string[] right = after.Replace("\r\n", "\n").Split('\n');
        var prefix = 0;
        while (prefix < left.Length && prefix < right.Length && left[prefix] == right[prefix]) prefix++;
        var leftEnd = left.Length - 1;
        var rightEnd = right.Length - 1;
        while (leftEnd >= prefix && rightEnd >= prefix && left[leftEnd] == right[rightEnd])
        {
            leftEnd--;
            rightEnd--;
        }
        var n = leftEnd - prefix + 1;
        var m = rightEnd - prefix + 1;
        if (n <= 0) return Math.Max(0, m);
        if (m <= 0) return n;

        // Myers insert/delete distance keeps an insertion from shifting every following line.
        var max = n + m;
        var offset = max;
        var v = Enumerable.Repeat(-1, 2 * max + 1).ToArray();
        v[offset + 1] = 0;
        for (var d = 0; d <= max; d++)
        {
            for (var k = -d; k <= d; k += 2)
            {
                var index = offset + k;
                var x = k == -d || k != d && v[index - 1] < v[index + 1]
                    ? v[index + 1] : v[index - 1] + 1;
                var y = x - k;
                while (x < n && y < m && left[prefix + x] == right[prefix + y])
                {
                    x++;
                    y++;
                }
                v[index] = x;
                if (x >= n && y >= m) return d;
            }
        }
        return max;
    }

    /// <summary>
    /// Produces a minimal edit script with Myers' algorithm, keeping a trace so the path can be
    /// walked back. Returns null when the edit distance would exceed <paramref name="maxDistance"/>,
    /// so a pathological input degrades to a reported fallback instead of quadratic memory.
    /// </summary>
    internal static List<DiffOp>? TryDiff(string[] left, string[] right, int maxDistance)
    {
        int n = left.Length;
        int m = right.Length;
        if (maxDistance < 0) return null;
        if (n == 0 && m == 0) return new List<DiffOp>();

        int max = (int)Math.Min((long)n + m, (long)maxDistance);
        long vectorLength = 2L * max + 3;
        long vectorBytes = vectorLength * sizeof(int);
        if (vectorLength > int.MaxValue || vectorBytes > MaxTraceMemoryBytes)
            return null;

        int offset = checked(max + 1);
        var v = new int[checked((int)vectorLength)];
        Array.Fill(v, -1);
        v[offset + 1] = 0;
        var trace = new List<int[]>(max + 1);

        for (int d = 0; d <= max; d++)
        {
            if ((long)(trace.Count + 1) * vectorBytes > MaxTraceMemoryBytes)
                return null;
            trace.Add((int[])v.Clone());
            for (int k = -d; k <= d; k += 2)
            {
                int index = offset + k;
                int x = k == -d || k != d && v[index - 1] < v[index + 1]
                    ? v[index + 1]
                    : v[index - 1] + 1;
                int y = x - k;
                while (x < n && y < m && left[x] == right[y])
                {
                    x++;
                    y++;
                }
                v[index] = x;
                if (x >= n && y >= m) return Backtrack(trace, left, right, d, offset);
            }
        }

        return null;
    }

    private static List<DiffOp> Backtrack(List<int[]> trace, string[] left, string[] right,
        int distance, int offset)
    {
        var ops = new List<DiffOp>();
        int x = left.Length;
        int y = right.Length;

        for (int step = distance; step > 0; step--)
        {
            int[] v = trace[step];
            int k = x - y;
            int index = offset + k;
            bool insert = k == -step || k != step && v[index - 1] < v[index + 1];
            int previousK = insert ? k + 1 : k - 1;
            int previousX = v[offset + previousK];
            int previousY = previousX - previousK;

            while (x > previousX && y > previousY)
            {
                x--;
                y--;
                ops.Add(new DiffOp(DiffKind.Equal, left[x]));
            }

            if (insert)
            {
                y--;
                ops.Add(new DiffOp(DiffKind.Insert, right[y]));
            }
            else
            {
                x--;
                ops.Add(new DiffOp(DiffKind.Delete, left[x]));
            }
        }

        while (x > 0 && y > 0)
        {
            x--;
            y--;
            ops.Add(new DiffOp(DiffKind.Equal, left[x]));
        }

        ops.Reverse();
        return ops;
    }

    private static IEnumerable<string> ToHunks(List<DiffOp> ops, int context)
    {
        var changed = new List<int>();
        for (int i = 0; i < ops.Count; i++)
            if (ops[i].Kind != DiffKind.Equal) changed.Add(i);
        if (changed.Count == 0) yield break;

        int cursor = 0;
        while (cursor < changed.Count)
        {
            int start = Math.Max(0, changed[cursor] - context);
            int probe = cursor;
            while (probe + 1 < changed.Count && changed[probe + 1] - changed[probe] <= context * 2 + 1)
                probe++;
            int end = Math.Min(ops.Count - 1, changed[probe] + context);

            int oldStart = 1;
            int newStart = 1;
            for (int i = 0; i < start; i++)
            {
                if (ops[i].Kind != DiffKind.Insert) oldStart++;
                if (ops[i].Kind != DiffKind.Delete) newStart++;
            }

            int oldCount = 0;
            int newCount = 0;
            for (int i = start; i <= end; i++)
            {
                if (ops[i].Kind != DiffKind.Insert) oldCount++;
                if (ops[i].Kind != DiffKind.Delete) newCount++;
            }

            yield return $"@@ -{oldStart},{oldCount} +{newStart},{newCount} @@";
            for (int i = start; i <= end; i++)
            {
                yield return ops[i].Kind switch
                {
                    DiffKind.Delete => "-" + ops[i].Line,
                    DiffKind.Insert => "+" + ops[i].Line,
                    _ => " " + ops[i].Line,
                };
            }

            cursor = probe + 1;
        }
    }

    public static string[] Build(IReadOnlyDictionary<string, string?> before,
        IReadOnlyDictionary<string, string> after, IReadOnlyList<string>? deletes,
        int maxLines, Func<string, string> relative, Func<string, string, string> storeArtifact)
    {
        var full = new List<string>();
        var changes = after.Select(item => (Key: item.Key, Content: item.Value)).Concat(
            (deletes ?? Array.Empty<string>()).Where(path => !after.ContainsKey(path))
                .Select(path => (Key: path, Content: "")));
        foreach (var write in changes.OrderBy(item => item.Key, StringComparer.OrdinalIgnoreCase))
        {
            string[] oldLines = (before.GetValueOrDefault(write.Key) ?? "").Replace("\r\n", "\n").Split('\n');
            string[] newLines = write.Content.Replace("\r\n", "\n").Split('\n');
            string[] body = DiffLines(oldLines, newLines).ToArray();
            if (body.Length == 0) continue;

            full.Add($"--- a/{relative(write.Key)}");
            full.Add($"+++ b/{relative(write.Key)}");
            full.AddRange(body);
        }

        int returnedCount = Math.Max(0, maxLines);
        if (full.Count <= returnedCount) return full.ToArray();

        string artifact = storeArtifact("diff", string.Join(Environment.NewLine, full));
        var result = full.Take(returnedCount).ToList();
        result.Add($"... {full.Count - returnedCount} of {full.Count} diff lines omitted; full diff: {artifact}");
        return result.ToArray();
    }

    private static IEnumerable<string> DiffLines(string[] left, string[] right)
    {
        List<DiffOp>? ops = TryDiff(left, right, MaxEditDistance);
        if (ops is null)
        {
            // Pathological input: report the degradation rather than emitting a misleading small diff.
            yield return $"@@ -1,{left.Length} +1,{right.Length} @@";
            yield return $"... edit distance exceeds {MaxEditDistance} or trace memory budget " +
                $"{MaxTraceMemoryBytes} bytes; file replaced wholesale";
            foreach (string line in left) yield return "-" + line;
            foreach (string line in right) yield return "+" + line;
            yield break;
        }

        foreach (string line in ToHunks(ops, DiffContextLines)) yield return line;
    }

    internal static string[] BuildForTest(string before, string after) =>
        DiffLines(before.Replace("\r\n", "\n").Split('\n'),
            after.Replace("\r\n", "\n").Split('\n')).ToArray();
}
