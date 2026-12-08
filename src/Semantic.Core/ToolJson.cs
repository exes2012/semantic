using System.Text.Encodings.Web;
using System.Text.Json.Serialization;

namespace Semantic.Core;

/// <summary>
/// Shared JSON options for NDJSON RPC responses: camelCase, null properties omitted, and relaxed escaping
/// so C# generics like <c>Task&lt;T&gt;</c> are not inflated into unicode escapes.
/// </summary>
public static class ToolJson
{
    /// <summary>Shared default wire serializer options.</summary>
    public static JsonSerializerOptions WireOptions { get; } = new()
    {
        PropertyNamingPolicy = JsonNamingPolicy.CamelCase,
        PropertyNameCaseInsensitive = true,
        DefaultIgnoreCondition = JsonIgnoreCondition.WhenWritingNull,
        Encoder = JavaScriptEncoder.UnsafeRelaxedJsonEscaping,
    };

    /// <summary>Copies the base options and switches the encoder to relaxed JSON escaping.</summary>
    /// <param name="baseOptions">Options to copy.</param>
    /// <returns>A new options instance; <paramref name="baseOptions"/> is left unchanged.</returns>
    public static JsonSerializerOptions Relaxed(JsonSerializerOptions baseOptions) =>
        new(baseOptions) { Encoder = JavaScriptEncoder.UnsafeRelaxedJsonEscaping };
}
