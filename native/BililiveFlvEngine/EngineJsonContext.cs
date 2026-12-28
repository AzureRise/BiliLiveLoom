using System.Text.Json.Serialization;

namespace BililiveFlvEngine
{
    // Source-generated JSON keeps the native ABI friendly to trimming/NativeAOT
    // (no reflection-based serializer is required for these types).
    [JsonSourceGenerationOptions(
        PropertyNamingPolicy = JsonKnownNamingPolicy.CamelCase,
        PropertyNameCaseInsensitive = true,
        DefaultIgnoreCondition = JsonIgnoreCondition.WhenWritingNull)]
    [JsonSerializable(typeof(EngineEvent))]
    [JsonSerializable(typeof(RecordingOptions))]
    [JsonSerializable(typeof(FixResult))]
    internal partial class EngineJsonContext : JsonSerializerContext
    {
    }
}
