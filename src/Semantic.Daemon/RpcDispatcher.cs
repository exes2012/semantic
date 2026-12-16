#pragma warning disable CA1502, CA1506 // RPC dispatcher maps JSON params onto the 8 WorkspaceHost tools plus health/shutdown.
using System.Text.Json;
using System.Text.Json.Nodes;
using Semantic.Core;
using Semantic.Core.Process;

namespace Semantic.Daemon;

/// <summary>Routes NDJSON RPC methods to <see cref="WorkspaceHost"/> tools.</summary>
internal sealed class RpcDispatcher
{
    private static readonly string[] _searchExtraKeys =
    [
        "name", "symbolKinds", "project", "path", "implements", "inherits", "withAttribute",
        "accessibility", "modifiers", "returns", "hasParameterOfType", "area", "include",
        "extensions", "wholeWord", "ignoreCase", "maxPerFile", "contextLines",
    ];
    private static readonly string[] _readExtraKeys =
        ["to", "severity", "code", "startLine", "endLine", "depth", "include", "contextLines", "maxLines"];
    private static readonly string[] _refactorExtraKeys =
    [
        "newName", "declaration", "argumentDefaults", "allowRefKindChange", "renameFile",
        "transaction", "token", "diagnosticId", "code", "title", "mode",
        "position", "action", "oldText", "old_text", "newText", "new_text", "content",
        "autoImport", "format", "verify", "edits", "create", "overwrite", "namespace", "force",
    ];
    private static readonly string[] _cleanupExtraKeys = ["title", "diagnosticId", "code"];
    private static readonly string[] _verifyExtraKeys = ["severity", "code", "targets"];
    private static readonly string[] _buildExtraKeys = ["filter", "noRestore", "noBuild", "fmt", "timeoutSec"];
    private static readonly string[] _workspaceExtraKeys = ["since"];

    private readonly WorkspaceHost _host;
    private readonly Action _onActivity;
    private readonly DaemonLeaseManager _leases;
    private int _inFlight;

    public RpcDispatcher(WorkspaceHost host, Action onActivity, DaemonLeaseManager? leases = null)
    {
        _host = host;
        _onActivity = onActivity;
        _leases = leases ?? new DaemonLeaseManager(TimeSpan.FromSeconds(90), TimeSpan.FromMinutes(30));
    }

    public int InFlightCount => Volatile.Read(ref _inFlight);

    public async Task<(RpcResponse Response, bool ShutdownRequested)> DispatchAsync(RpcRequest request, CancellationToken ct)
    {
        Interlocked.Increment(ref _inFlight);
        try
        {
            _onActivity();
            string? method = request.Method?.Trim().ToLowerInvariant();
            if (string.IsNullOrEmpty(method))
                return (new RpcResponse(request.Id, Error: new RpcError(-32600, "Missing RPC method.")), false);

            JsonElement p = UnwrapParams(request.Params);

            if (TryDispatchControl(request.Id, method, p, out var controlResult))
                return controlResult;

            try
            {
                if (_host.DeferredAutoRestore && !IsPreviewCall(method, p))
                {
                    await _host.EnsureAutoRestoredIfDeferredAsync(ct).ConfigureAwait(false);
                }

                AgentResult? result = method switch
                {
                    "workspace" => await _host.WorkspaceAsync(BuildWorkspaceRequest(p), ct).ConfigureAwait(false),
                    "search" => await _host.SearchAsync(BuildSearchRequest(p), ct).ConfigureAwait(false),
                    "read" => await _host.ReadAsync(BuildReadRequest(p), ct).ConfigureAwait(false),
                    "context" => await _host.ContextAsync(BuildContextRequest(p), ct).ConfigureAwait(false),
                    "refactor" => await _host.RefactorAsync(BuildRefactorRequest(p), ct).ConfigureAwait(false),
                    "cleanup" => await _host.CleanupAsync(BuildCleanupRequest(p), ct).ConfigureAwait(false),
                    "verify" => await _host.VerifyAsync(BuildVerifyRequest(p), ct).ConfigureAwait(false),
                    "build" => await _host.BuildAsync(BuildBuildRequest(p), ct).ConfigureAwait(false),
                    _ => null,
                };

                if (result is null)
                    return (new RpcResponse(request.Id, Error: new RpcError(-32601, $"Unknown method '{request.Method}'.")), false);

                return (new RpcResponse(request.Id, Result: AttachCompletedBackgroundBuilds(result)), false);
            }
#pragma warning disable CA1031 // RPC boundary converts unhandled exceptions into JSON-RPC error responses without killing the daemon.
            catch (Exception ex) when (ex is not OperationCanceledException)
            {
                await Console.Error.WriteLineAsync($"[rpc] {method} failed: {ex.GetType().Name}: {ex.Message}").ConfigureAwait(false);
                return (new RpcResponse(request.Id, Result: AgentResult.Error($"{method} failed: {ex.Message}")), false);
            }
#pragma warning restore CA1031
        }
        finally
        {
            Interlocked.Decrement(ref _inFlight);
        }
    }

    private bool TryDispatchControl(
        JsonElement? requestId,
        string method,
        JsonElement p,
        out (RpcResponse Response, bool ShutdownRequested) controlResult)
    {
        if (method == "health")
        {
            var health = AttachCompletedBackgroundBuilds(new AgentResult("ok", "Daemon is warm.", new
            {
                status = "warm",
                ready = true,
                warm = true,
                isWarm = true,
                indexesWarm = _host.IndexesWarm,
                solutionPath = _host.SolutionPath,
                configuration = _host.Configuration,
                loadSeconds = _host.LoadSeconds,
                warnings = _host.LoadWarnings.Count,
                unresolvedProjects = _host.UnresolvedProjects,
                degraded = _host.Degraded,
                autoRestore = _host.AutoRestore,
                activeBgBuilds = _host.ActiveBackgroundBuildCount,
                leases = _leases.ActiveHubCount,
                pid = Environment.ProcessId,
                projects = _host.ProjectCount,
                epoch = _host.SolutionEpoch,
            }, new VersionStamp(_host.SolutionEpoch), Degraded: _host.Degraded));
            controlResult = (new RpcResponse(requestId, Result: health), false);
            return true;
        }
        if (method == "lease")
        {
            if (!TryParseHubPid(p, out int hubPid, out string? error))
            {
                controlResult = (new RpcResponse(requestId, Result: AgentResult.Error(error!)), false);
                return true;
            }
            int count = _leases.AcquireHub(hubPid);
            var ack = new AgentResult("ok", $"Registered lease for hub PID {hubPid} (leases={count}).",
                new { ok = true, leases = count },
                new VersionStamp(_host.SolutionEpoch), Degraded: _host.Degraded);
            controlResult = (new RpcResponse(requestId, Result: ack), false);
            return true;
        }
        if (method == "release")
        {
            if (!TryParseHubPid(p, out int hubPid, out string? error))
            {
                controlResult = (new RpcResponse(requestId, Result: AgentResult.Error(error!)), false);
                return true;
            }
            int count = _leases.ReleaseHub(hubPid);
            var ack = new AgentResult("ok", $"Released lease for hub PID {hubPid} (leases={count}).",
                new { ok = true },
                new VersionStamp(_host.SolutionEpoch), Degraded: _host.Degraded);
            controlResult = (new RpcResponse(requestId, Result: ack), false);
            return true;
        }
        if (method == "shutdown")
        {
            var ack = new AgentResult("ok", "Daemon shutting down.",
                new { solutionPath = _host.SolutionPath, pid = Environment.ProcessId },
                new VersionStamp(_host.SolutionEpoch), Degraded: _host.Degraded);
            controlResult = (new RpcResponse(requestId, Result: ack), true);
            return true;
        }
        controlResult = default;
        return false;
    }

    private static bool TryParseHubPid(JsonElement obj, out int hubPid, out string? error)
    {
        hubPid = 0;
        if (obj.ValueKind == JsonValueKind.Object)
        {
            foreach (JsonProperty prop in obj.EnumerateObject())
            {
                if (!string.Equals(prop.Name, "hubPid", StringComparison.OrdinalIgnoreCase)) continue;
                if (prop.Value.ValueKind == JsonValueKind.Number && prop.Value.TryGetInt64(out long raw))
                {
                    if (raw <= 0 || raw > int.MaxValue)
                    {
                        error = "lease/release 'hubPid' must be a positive 32-bit process ID.";
                        return false;
                    }
                    hubPid = (int)raw;
                    error = null;
                    return true;
                }
                error = "lease/release requires numeric 'hubPid'.";
                return false;
            }
        }
        error = "lease/release requires numeric 'hubPid'.";
        return false;
    }

    private AgentResult AttachCompletedBackgroundBuilds(AgentResult result)
    {
        IReadOnlyList<BackgroundBuildReport> completed = _host.DrainCompletedBackgroundBuilds();
        if (completed.Count == 0)
        {
            return result;
        }
        JsonNode? bgNode = JsonSerializer.SerializeToNode(completed, ToolJson.WireOptions);
        if (result.Data is null)
        {
            return result with { Data = new { bgBuilds = completed } };
        }
        JsonNode? dataNode = JsonSerializer.SerializeToNode(result.Data, ToolJson.WireOptions);
        if (dataNode is JsonObject obj)
        {
            obj["bgBuilds"] = bgNode;
            return result with { Data = obj };
        }
        return result;
    }

    private static bool IsPreviewCall(string method, JsonElement p)
    {
        if (method is not ("refactor" or "cleanup"))
        {
            return false;
        }
        string? op = (Str(p, "operation") ?? Str(p, "action"))?.Trim().ToLowerInvariant();
        if (op is "commit" or "undo")
        {
            return false;
        }
        string? mode = Str(p, "mode")?.Trim().ToLowerInvariant();
        return mode is not ("apply" or "commit");
    }

    private static JsonElement UnwrapParams(JsonElement? raw)
    {
        if (raw is not JsonElement value || value.ValueKind != JsonValueKind.Object)
            return default;
        if (value.TryGetProperty("request", out JsonElement nested) && nested.ValueKind == JsonValueKind.Object)
            return nested;
        return value;
    }

    private static AgentRequest BuildWorkspaceRequest(JsonElement p) => new(
        Action: Str(p, "action"),
        Target: Str(p, "target"),
        Configuration: Str(p, "configuration"),
        Depth: Int(p, "depth"),
        Budget: Int(p, "budget"),
        Arguments: MergeArguments(p, _workspaceExtraKeys));

    private static AgentRequest BuildSearchRequest(JsonElement p) => new(
        Query: Str(p, "query") ?? Str(p, "target") ?? string.Empty,
        Kind: Str(p, "kind"),
        Scope: Str(p, "scope"),
        Limit: Int(p, "limit"),
        Offset: Int(p, "offset"),
        Arguments: MergeArguments(p, _searchExtraKeys));

    private static AgentRequest BuildReadRequest(JsonElement p)
    {
        string target = ReadRequest.WithLines(Str(p, "target"), Int(p, "startLine"), Int(p, "endLine"));
        return new AgentRequest(
            Target: target,
            View: Str(p, "view"),
            Budget: Int(p, "budget"),
            SinceVersion: Str(p, "sinceVersion"),
            Limit: Int(p, "limit"),
            Offset: Int(p, "offset"),
            Depth: Int(p, "depth"),
            Arguments: MergeArguments(p, _readExtraKeys));
    }

    private static AgentRequest BuildContextRequest(JsonElement p) => new(
        Query: Str(p, "task") ?? Str(p, "query") ?? Str(p, "target") ?? string.Empty,
        Budget: Int(p, "budget"),
        Scope: Str(p, "scope"));

    private static AgentRequest BuildRefactorRequest(JsonElement p) => new(
        Operation: Str(p, "operation") ?? Str(p, "action"),
        Target: Str(p, "target"),
        Mode: Str(p, "mode"),
        Arguments: MergeArguments(p, _refactorExtraKeys));

    private static AgentRequest BuildCleanupRequest(JsonElement p) => new(
        Target: Str(p, "target"),
        Profile: Str(p, "profile") ?? Str(p, "action") ?? Str(p, "operation"),
        Mode: Str(p, "mode"),
        Arguments: MergeArguments(p, _cleanupExtraKeys));

    private static AgentRequest BuildVerifyRequest(JsonElement p) => new(
        Target: Str(p, "target"),
        Scope: Str(p, "scope"),
        View: Str(p, "level") ?? Str(p, "view") ?? Str(p, "action"),
        Limit: Int(p, "limit"),
        Offset: Int(p, "offset"),
        Collection: Str(p, "collection"),
        Arguments: MergeArguments(p, _verifyExtraKeys));

    private static AgentRequest BuildBuildRequest(JsonElement p) => new(
        Action: Str(p, "action"),
        Target: Str(p, "target"),
        Configuration: Str(p, "configuration"),
        Arguments: MergeArguments(p, _buildExtraKeys));

    private static string? Str(JsonElement obj, string name)
    {
        if (obj.ValueKind != JsonValueKind.Object) return null;
        foreach (JsonProperty prop in obj.EnumerateObject())
        {
            if (string.Equals(prop.Name, name, StringComparison.OrdinalIgnoreCase))
                return prop.Value.ValueKind == JsonValueKind.String ? prop.Value.GetString() : null;
        }
        return null;
    }

    private static int? Int(JsonElement obj, string name)
    {
        if (obj.ValueKind != JsonValueKind.Object) return null;
        foreach (JsonProperty prop in obj.EnumerateObject())
        {
            if (!string.Equals(prop.Name, name, StringComparison.OrdinalIgnoreCase)) continue;
            if (prop.Value.ValueKind == JsonValueKind.Number && prop.Value.TryGetInt32(out int num)) return num;
            if (prop.Value.ValueKind == JsonValueKind.String &&
                int.TryParse(prop.Value.GetString(), System.Globalization.NumberStyles.Integer,
                    System.Globalization.CultureInfo.InvariantCulture, out int parsed))
                return parsed;
            return null;
        }
        return null;
    }

    private static JsonElement? MergeArguments(JsonElement obj, string[] extraKeys)
    {
        if (obj.ValueKind != JsonValueKind.Object) return null;
        JsonElement? explicitArgs = null;
        foreach (JsonProperty prop in obj.EnumerateObject())
        {
            if (string.Equals(prop.Name, "arguments", StringComparison.OrdinalIgnoreCase) &&
                prop.Value.ValueKind == JsonValueKind.Object)
            {
                explicitArgs = prop.Value;
                break;
            }
        }

        Dictionary<string, JsonElement>? merged = null;
        foreach (string key in extraKeys)
        {
            foreach (JsonProperty prop in obj.EnumerateObject())
            {
                if (!string.Equals(prop.Name, key, StringComparison.OrdinalIgnoreCase)) continue;
                if (prop.Value.ValueKind is JsonValueKind.Null or JsonValueKind.Undefined) continue;
                merged ??= SeedDictionary(explicitArgs);
                if (!merged.ContainsKey(key)) merged[key] = prop.Value.Clone();
                break;
            }
        }

        if (merged is null) return explicitArgs?.Clone();
        return JsonSerializer.SerializeToElement(merged);
    }

    private static Dictionary<string, JsonElement> SeedDictionary(JsonElement? explicitArgs)
    {
        var dict = new Dictionary<string, JsonElement>(StringComparer.OrdinalIgnoreCase);
        if (explicitArgs is JsonElement value && value.ValueKind == JsonValueKind.Object)
        {
            foreach (JsonProperty prop in value.EnumerateObject())
                dict[prop.Name] = prop.Value.Clone();
        }
        return dict;
    }
}
