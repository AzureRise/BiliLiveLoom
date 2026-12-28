using System;
using System.Buffers;
using System.Collections.Generic;
using System.Globalization;
using System.IO;
using System.Text;
using System.Text.Json;
using System.Xml;
using System.Xml.Schema;
using System.Xml.Serialization;
using BililiveRecorder.Flv.Parser;

namespace BililiveRecorder.Flv.Amf
{
    public class ScriptTagBody : IXmlSerializable
    {
        // BiliLiveLoom patch: the JSON entry points previously used Newtonsoft.Json +
        // JsonSubtypes, which are reflection-based and produce AOT/trim warnings. They are
        // on real recording paths: HandleNewScriptRule calls ToJson() to build diagnostic
        // messages for duplicate onMetaData and non-onMetaData script tags. This file now
        // converts script data with System.Text.Json's low-level reader/writer only
        // (no serializer reflection, no source-generated metadata needed).
        //
        // JSON shape (unchanged): an array of {"Type":"<ScriptDataType>","Value":...}
        // objects. Value is omitted for Null/Undefined and is itself an array of tagged
        // objects (StrictArray) or an object whose property values are tagged objects
        // (Object/EcmaArray). Depth is capped at 64; deeper values are replaced by the
        // string "<max-depth>" in the diagnostic output instead of recursing forever.
        private const int MaxJsonDepth = 64;

        public ScriptTagBody()
        {
            this.Values = new List<IScriptDataValue>();
        }

        public ScriptTagBody(List<IScriptDataValue> values)
        {
            this.Values = values ?? throw new ArgumentNullException(nameof(values));
        }

        public List<IScriptDataValue> Values { get; set; }

        public static ScriptTagBody Parse(string json)
        {
            using var document = JsonDocument.Parse(json);
            return new ScriptTagBody(ReadJsonValues(document.RootElement, 0));
        }

        public string ToJson()
        {
            var buffer = new ArrayBufferWriter<byte>();
            using (var writer = new Utf8JsonWriter(buffer))
            {
                writer.WriteStartArray();
                foreach (var value in this.Values)
                    WriteJsonValue(writer, value, 0);
                writer.WriteEndArray();
            }

            return Encoding.UTF8.GetString(buffer.WrittenSpan);
        }

        private static List<IScriptDataValue> ReadJsonValues(JsonElement element, int depth)
        {
            if (element.ValueKind != JsonValueKind.Array)
                throw new FormatException("ScriptTagBody JSON must be an array of tagged script values.");

            var values = new List<IScriptDataValue>();
            foreach (var item in element.EnumerateArray())
                values.Add(ReadJsonValue(item, depth));
            return values;
        }

        private static IScriptDataValue ReadJsonValue(JsonElement element, int depth)
        {
            if (depth > MaxJsonDepth)
                throw new FormatException("ScriptTagBody JSON nesting is too deep.");
            if (element.ValueKind != JsonValueKind.Object
                || !element.TryGetProperty("Type", out var typeElement)
                || typeElement.ValueKind != JsonValueKind.String
                || !Enum.TryParse<ScriptDataType>(typeElement.GetString(), ignoreCase: false, out var type))
            {
                throw new FormatException("ScriptTagBody JSON value must be an object with a string Type.");
            }

            var hasValue = element.TryGetProperty("Value", out var value);
            switch (type)
            {
                case ScriptDataType.Number:
                    return new ScriptDataNumber { Value = RequireValue(value, hasValue, type).GetDouble() };
                case ScriptDataType.Boolean:
                    return new ScriptDataBoolean { Value = RequireValue(value, hasValue, type).GetBoolean() };
                case ScriptDataType.String:
                    return new ScriptDataString { Value = RequireValue(value, hasValue, type).GetString() ?? string.Empty };
                case ScriptDataType.LongString:
                    return new ScriptDataLongString { Value = RequireValue(value, hasValue, type).GetString() ?? string.Empty };
                case ScriptDataType.Object:
                    return new ScriptDataObject { Value = ReadJsonMap(RequireValue(value, hasValue, type), depth + 1) };
                case ScriptDataType.EcmaArray:
                    return new ScriptDataEcmaArray { Value = ReadJsonMap(RequireValue(value, hasValue, type), depth + 1) };
                case ScriptDataType.StrictArray:
                    return new ScriptDataStrictArray { Value = ReadJsonValues(RequireValue(value, hasValue, type), depth + 1) };
                case ScriptDataType.Null:
                    return new ScriptDataNull();
                case ScriptDataType.Undefined:
                    return new ScriptDataUndefined();
                case ScriptDataType.Reference:
                    return new ScriptDataReference { Value = RequireValue(value, hasValue, type).GetUInt16() };
                case ScriptDataType.Date:
                    return new ScriptDataDate(DateTimeOffset.Parse(
                        RequireValue(value, hasValue, type).GetString() ?? string.Empty,
                        CultureInfo.InvariantCulture,
                        DateTimeStyles.RoundtripKind));
                default:
                    throw new FormatException($"Unsupported ScriptDataType '{type}'.");
            }
        }

        private static Dictionary<string, IScriptDataValue> ReadJsonMap(JsonElement element, int depth)
        {
            if (element.ValueKind != JsonValueKind.Object)
                throw new FormatException("ScriptTagBody JSON Object/EcmaArray value must be an object.");

            var map = new Dictionary<string, IScriptDataValue>();
            foreach (var property in element.EnumerateObject())
                map[property.Name] = ReadJsonValue(property.Value, depth);
            return map;
        }

        private static JsonElement RequireValue(JsonElement value, bool hasValue, ScriptDataType type) =>
            hasValue ? value : throw new FormatException($"ScriptDataValue '{type}' is missing Value.");

        private static void WriteJsonValue(Utf8JsonWriter writer, IScriptDataValue? value, int depth)
        {
            if (value is null || depth > MaxJsonDepth)
            {
                writer.WriteStringValue(value is null ? "<null>" : "<max-depth>");
                return;
            }

            writer.WriteStartObject();
            writer.WriteString("Type", value.Type.ToString());
            switch (value)
            {
                case ScriptDataNumber number:
                    // JSON numbers cannot represent NaN/Infinity. The previous
                    // Newtonsoft conversion wrote them as strings; keep that
                    // diagnostic fallback so damaged metadata cannot throw.
                    if (double.IsFinite(number.Value))
                        writer.WriteNumber("Value", number.Value);
                    else
                        writer.WriteString("Value", number.Value.ToString(CultureInfo.InvariantCulture));
                    break;
                case ScriptDataBoolean boolean:
                    writer.WriteBoolean("Value", boolean.Value);
                    break;
                case ScriptDataString str:
                    writer.WriteString("Value", str.Value);
                    break;
                case ScriptDataLongString longString:
                    writer.WriteString("Value", longString.Value);
                    break;
                case ScriptDataObject obj:
                    writer.WritePropertyName("Value");
                    if (obj.Value is null)
                        writer.WriteNullValue();
                    else
                        WriteJsonMap(writer, obj.Value, depth + 1);
                    break;
                case ScriptDataEcmaArray ecma:
                    writer.WritePropertyName("Value");
                    if (ecma.Value is null)
                        writer.WriteNullValue();
                    else
                        WriteJsonMap(writer, ecma.Value, depth + 1);
                    break;
                case ScriptDataStrictArray array:
                    writer.WritePropertyName("Value");
                    if (array.Value is null)
                    {
                        writer.WriteNullValue();
                    }
                    else
                    {
                        writer.WriteStartArray();
                        foreach (var item in array.Value)
                            WriteJsonValue(writer, item, depth + 1);
                        writer.WriteEndArray();
                    }
                    break;
                case ScriptDataNull:
                case ScriptDataUndefined:
                    break;
                case ScriptDataReference reference:
                    writer.WriteNumber("Value", reference.Value);
                    break;
                case ScriptDataDate date:
                    writer.WriteString("Value", date.Value.ToString("o", CultureInfo.InvariantCulture));
                    break;
                default:
                    // Unknown implementation: keep the diagnostic valid JSON instead of failing.
                    writer.WriteString("Value", value.ToString());
                    break;
            }
            writer.WriteEndObject();
        }

        private static void WriteJsonMap(Utf8JsonWriter writer, Dictionary<string, IScriptDataValue> map, int depth)
        {
            writer.WriteStartObject();
            foreach (var item in map)
            {
                writer.WritePropertyName(item.Key);
                WriteJsonValue(writer, item.Value, depth);
            }
            writer.WriteEndObject();
        }

        public static ScriptTagBody Parse(byte[] bytes)
        {
            using var ms = new MemoryStream(bytes);
            return Parse(ms);
        }

        public static ScriptTagBody Parse(Stream stream) => Parse(new BigEndianBinaryReader(stream, Encoding.UTF8, true));

        public static ScriptTagBody Parse(BigEndianBinaryReader binaryReader)
        {
            var list = new List<IScriptDataValue>();

            while (binaryReader.BaseStream.Position < binaryReader.BaseStream.Length)
                list.Add(ParseValue(binaryReader));

            return new ScriptTagBody(list);
        }

        public byte[] ToBytes()
        {
            using var ms = new MemoryStream();
            this.WriteTo(ms);
            return ms.ToArray();
        }

        public void WriteTo(Stream stream)
        {
            foreach (var value in this.Values)
            {
                value.WriteTo(stream);
            }
        }

        public static IScriptDataValue ParseValue(BigEndianBinaryReader binaryReader)
        {
            var type = (ScriptDataType)binaryReader.ReadByte();
            switch (type)
            {
                case ScriptDataType.Number:
                    return (ScriptDataNumber)binaryReader.ReadDouble();
                case ScriptDataType.Boolean:
                    return (ScriptDataBoolean)binaryReader.ReadBoolean();
                case ScriptDataType.String:
                    return ReadScriptDataString(binaryReader, false) ?? string.Empty;
                case ScriptDataType.Object:
                    {
                        var result = new ScriptDataObject();
                        while (true)
                        {
                            var propertyName = ReadScriptDataString(binaryReader, true);
                            if (propertyName is null)
                                break;

                            var propertyData = ParseValue(binaryReader);

                            result[propertyName] = propertyData;
                        }
                        return result;
                    }
                case ScriptDataType.MovieClip:
                    throw new AmfException("MovieClip is not supported");
                case ScriptDataType.Null:
                    return new ScriptDataNull();
                case ScriptDataType.Undefined:
                    return new ScriptDataUndefined();
                case ScriptDataType.Reference:
                    return (ScriptDataReference)binaryReader.ReadUInt16();
                case ScriptDataType.EcmaArray:
                    {
                        binaryReader.ReadUInt32();
                        var result = new ScriptDataEcmaArray();
                        while (true)
                        {
                            var propertyName = ReadScriptDataString(binaryReader, true);
                            if (propertyName is null)
                                break;

                            var propertyData = ParseValue(binaryReader);

                            result[propertyName] = propertyData;
                        }
                        return result;
                    }
                case ScriptDataType.ObjectEndMarker:
                    throw new AmfException("Read ObjectEndMarker");
                case ScriptDataType.StrictArray:
                    {
                        var length = binaryReader.ReadUInt32();
                        var result = new ScriptDataStrictArray();
                        for (var i = 0; i < length; i++)
                        {
                            var value = ParseValue(binaryReader);
                            result.Add(value);
                        }
                        return result;
                    }
                case ScriptDataType.Date:
                    {
                        var dateTime = binaryReader.ReadDouble();
                        var offset = binaryReader.ReadInt16();
                        return new ScriptDataDate(dateTime, offset);
                    }
                case ScriptDataType.LongString:
                    {
                        var length = binaryReader.ReadUInt32();
                        if (length > int.MaxValue)
                            throw new AmfException($"LongString larger than {int.MaxValue} is not supported.");
                        else
                        {
                            var bytes = binaryReader.ReadBytes((int)length);
                            var str = Encoding.UTF8.GetString(bytes);
                            str = str.Replace("\0", "");
                            return (ScriptDataLongString)str;
                        }
                    }
                default:
                    throw new AmfException("Unknown ScriptDataValueType");
            }

            static ScriptDataString? ReadScriptDataString(BigEndianBinaryReader binaryReader, bool expectObjectEndMarker)
            {
                var length = binaryReader.ReadUInt16();
                if (length == 0)
                {
                    if (expectObjectEndMarker && binaryReader.ReadByte() != 9)
                        throw new AmfException("ObjectEndMarker not matched.");
                    return null;
                }
                return Encoding.UTF8.GetString(binaryReader.ReadBytes(length)).Replace("\0", ""); ;
            }
        }

        XmlSchema IXmlSerializable.GetSchema() => null!;

        // Used only by XmlFlvFile, which is itself annotated as unreferenced/dynamic-code
        // dependent and is not part of the engine. These methods now call the AOT-safe
        // JSON implementation above, so they need no annotations of their own.
        void IXmlSerializable.ReadXml(XmlReader reader)
        {
            var str = reader.ReadElementContentAsString();
            var obj = Parse(str);
            this.Values = obj.Values;
        }

        void IXmlSerializable.WriteXml(XmlWriter writer) => writer.WriteString(this.ToJson());
    }
}
