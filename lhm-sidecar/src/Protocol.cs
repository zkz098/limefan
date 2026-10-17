// SPDX-License-Identifier: GPL-3.0-or-later
//
// lhm-sidecar 的线协议。
//
// 与 Rust 侧（crates/limefan-ipc/src/protocol.rs）逐字段对应。改这里必须同时改那边，
// 并且**必须**同步更新 crates/limefan-ipc/tests/round_trip.rs —— 那份测试是这份契约
// 的可执行版本。协议版本不兼容时在握手阶段就会被拒绝。

using System.Buffers.Binary;
using System.Text.Json;
using System.Text.Json.Serialization;

namespace Limefan.LhmSidecar;

/// <summary>协议版本。任何不兼容改动都要 +1。</summary>
internal static class Protocol
{
    public const int Version = 1;
    public const string DefaultPipe = "limefan-lhm";
    public const int MaxFrameBytes = 8 * 1024 * 1024;

    public static readonly JsonSerializerOptions Json = new()
    {
        PropertyNamingPolicy = JsonNamingPolicy.CamelCase,
        PropertyNameCaseInsensitive = true,
        DefaultIgnoreCondition = JsonIgnoreCondition.WhenWritingNull,
    };
}

/// <summary>请求。用扁平 DTO 而不是多态类型，是为了不写自定义 JsonConverter。</summary>
internal sealed class Request
{
    public string? Op { get; set; }
    public int? Protocol { get; set; }
    public string? Client { get; set; }
    public string? Id { get; set; }
    public float? Percent { get; set; }
    public bool? Force { get; set; }
}

/// <summary>传感器描述。<c>Id</c> 是 LHM 原生的 identifier，一个字符都不能改。</summary>
internal sealed class SensorDto
{
    public required string Id { get; set; }
    public required string Name { get; set; }
    public required string Hardware { get; set; }

    /// <summary>LHM 的 <c>SensorType</c> 名字：Temperature / Fan / Control / …</summary>
    public required string Type { get; set; }

    /// <summary><c>sensor.Control != null</c>。</summary>
    public bool Controllable { get; set; }
}

/// <summary>响应。与请求一样是扁平结构。</summary>
internal sealed class Response
{
    public bool Ok { get; set; }
    public string? Error { get; set; }
    public string? ErrorKind { get; set; }
    public int? Protocol { get; set; }
    public string? Driver { get; set; }
    public List<SensorDto>? Sensors { get; set; }
    public Dictionary<string, float?>? Temps { get; set; }
    public Dictionary<string, float?>? Rpms { get; set; }
    public Dictionary<string, float?>? Duties { get; set; }
    public List<string>? Warnings { get; set; }
    public string? Report { get; set; }

    public static Response Succeed() => new() { Ok = true };

    public static Response Failure(string kind, string message) =>
        new() { Ok = false, Error = message, ErrorKind = kind };
}

/// <summary>错误分类。字符串必须与 Rust 侧 <c>ErrorKind</c> 一致。</summary>
internal static class ErrorKinds
{
    public const string UnknownSensor = "unknownSensor";
    public const string Unsupported = "unsupported";
    public const string InvalidRequest = "invalidRequest";
    public const string Driver = "driver";
    public const string Protocol = "protocol";
    public const string Internal = "internal";
}

/// <summary>「4 字节小端长度 + UTF-8 JSON」的帧编解码。</summary>
internal static class Framing
{
    /// <summary>读一帧；<c>null</c> 表示对面干净地关掉了连接。</summary>
    public static byte[]? ReadFrame(Stream stream)
    {
        byte[] header = new byte[4];
        int read = 0;
        while (read < header.Length)
        {
            int n = stream.Read(header, read, header.Length - read);
            if (n == 0)
            {
                if (read == 0)
                {
                    return null;
                }
                throw new EndOfStreamException("truncated frame header");
            }
            read += n;
        }

        uint length = BinaryPrimitives.ReadUInt32LittleEndian(header);
        if (length > Protocol.MaxFrameBytes)
        {
            throw new InvalidDataException(
                $"frame of {length} bytes exceeds the {Protocol.MaxFrameBytes} byte limit");
        }

        byte[] payload = new byte[length];
        stream.ReadExactly(payload);
        return payload;
    }

    public static void WriteFrame(Stream stream, ReadOnlySpan<byte> payload)
    {
        Span<byte> header = stackalloc byte[4];
        BinaryPrimitives.WriteUInt32LittleEndian(header, (uint)payload.Length);
        stream.Write(header);
        stream.Write(payload);
        stream.Flush();
    }

    public static void WriteResponse(Stream stream, Response response)
    {
        byte[] body = JsonSerializer.SerializeToUtf8Bytes(response, Protocol.Json);
        WriteFrame(stream, body);
    }
}
