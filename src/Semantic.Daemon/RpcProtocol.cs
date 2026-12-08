using System.Text.Json;
using System.Text.Json.Serialization;
using Semantic.Core;

namespace Semantic.Daemon;

/// <summary>Inbound NDJSON RPC request frame.</summary>
internal sealed record RpcRequest(
    [property: JsonPropertyName("id")] JsonElement? Id,
    [property: JsonPropertyName("method")] string? Method,
    [property: JsonPropertyName("params")] JsonElement? Params);

/// <summary>Outbound NDJSON RPC response frame.</summary>
internal sealed record RpcResponse(
    [property: JsonPropertyName("id")] JsonElement? Id,
    [property: JsonPropertyName("result")] AgentResult? Result = null,
    [property: JsonPropertyName("error")] RpcError? Error = null);

/// <summary>Protocol-level JSON-RPC error payload.</summary>
internal sealed record RpcError(
    [property: JsonPropertyName("code")] int Code,
    [property: JsonPropertyName("message")] string Message);

internal static class RpcJson
{
    public static JsonSerializerOptions Options => ToolJson.WireOptions;

    public static bool TryParseRequest(string line, out RpcRequest? request, out string? error)
    {
        try
        {
            request = JsonSerializer.Deserialize<RpcRequest>(line, Options);
            if (request is null)
            {
                error = "Empty RPC request.";
                return false;
            }
            error = null;
            return true;
        }
        catch (JsonException ex)
        {
            request = null;
            error = $"Invalid JSON: {ex.Message}";
            return false;
        }
    }

    public static string SerializeResponse(RpcResponse response) =>
        JsonSerializer.Serialize(response, Options);
}
