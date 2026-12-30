// Control-pipe implementation for the PrismaDesk IDD driver.
//
// Implements line-oriented JSON request parsing, response serialization and the duplex named
// pipe server declared in ControlPipe.h. BuildControlResponseJson is stateless; ParseControlLine
// retains only the current thread's parsed lease for its immediate handler. ControlPipeServer owns
// one worker thread that accepts connections, serves them serially and keeps a standby listening instance ready for the next client. The installed
// Handler is invoked only on that worker thread, so commands execute in line order. All
// file-local JSON parser types and helpers stay confined to this translation unit.

#ifndef NOMINMAX
#define NOMINMAX
#endif

#include <windows.h>
#include <sddl.h>

#include "ControlPipe.h"
#include "Log.h"

#include <algorithm>
#include <cctype>
#include <cstdint>
#include <cstring>
#include <string>
#include <utility>
#include <vector>

namespace
{
/// Size in bytes requested for the named pipe's input and output buffers.
constexpr DWORD kPipeBufferSize = 4096;
/// Time an overlapped read or write may stay pending before the client is treated as gone.
constexpr DWORD kReadIdleTimeoutMs = 1500;
/// Largest unterminated line kept in memory; one more byte triggers line_too_long.
constexpr size_t kMaxPendingLineBytes = 4096;
/// Largest accepted opaque session lease, in ASCII bytes.
constexpr size_t kMaxOwnerTokenBytes = 128;

/// Out-of-band lease storage required because the public ControlCommand layout stays compatible.
/// The pipe parses and dispatches on the same worker thread, and the command pointer prevents a
/// later request from inheriting an earlier token.
struct ParsedOwnerToken
{
    const ControlCommand* command = nullptr;
    std::string value;
};
thread_local ParsedOwnerToken g_parsedOwnerToken;

/// Accepts only non-empty bounded ASCII tokens so leases cannot confuse logs or the JSON protocol.
bool IsValidOwnerToken(const std::string& token)
{
    if (token.empty() || token.size() > kMaxOwnerTokenBytes)
    {
        return false;
    }
    return std::all_of(token.begin(), token.end(), [](unsigned char c) {
        return (c >= '0' && c <= '9') || (c >= 'A' && c <= 'Z') ||
               (c >= 'a' && c <= 'z') || c == '-' || c == '_';
    });
}

/// Value kinds produced by FlatJsonParser; only String, Integer, Bool and Null are interpreted.
enum class JsonType
{
    /// A quoted JSON string, with escapes decoded into stringValue.
    String,
    /// An integer without fraction or exponent; its sign is tracked separately.
    Integer,
    /// true or false, stored in boolValue.
    Bool,
    /// JSON null.
    Null,
    /// A nested object or array that was skipped without being interpreted.
    Other,
};

/// One parsed JSON value together with its kind.
struct JsonValue
{
    /// Kind of the parsed value; Other while unset or for skipped containers.
    JsonType type = JsonType::Other;
    /// Decoded character content for String values.
    std::string stringValue;
    /// Magnitude for Integer values; the sign is kept in integerNegative.
    std::uint64_t integerValue = 0;
    /// True when an Integer value was written with a leading minus sign.
    bool integerNegative = false;
    /// Value of a Bool entry.
    bool boolValue = false;
};

/// A key/value member of a parsed top-level JSON object.
struct JsonField
{
    /// Member name with string escapes decoded.
    std::string key;
    /// Parsed member value.
    JsonValue value;
};

/// Parses one flat JSON object line into a list of fields.
///
/// Supports the subset used by the control pipe: string keys, string, integer, boolean and
/// null values, and nested objects or arrays that are skipped as opaque values. Fractional
/// and exponential numbers, unknown escape letters, truncated `\u` escapes and trailing
/// characters after the closing brace are rejected; the four characters after `\u` are only
/// length-checked, not validated as hex digits. The parser references the input string and is
/// not thread-safe.
class FlatJsonParser
{
public:
    /// Creates a parser over input, which must outlive the parser.
    explicit FlatJsonParser(const std::string& input) : m_input(input) {}

    /// Parses the whole input as one JSON object and appends its members to fields.
    ///
    /// Returns true only when the input is fully consumed after the closing brace; on failure
    /// fields may already contain members parsed before the error.
    bool ParseObject(std::vector<JsonField>& fields)
    {
        SkipWhitespace();
        if (!Consume('{'))
        {
            return false;
        }
        SkipWhitespace();
        if (Peek() == '}')
        {
            ++m_pos;
            return AtEnd();
        }

        for (;;)
        {
            SkipWhitespace();
            std::string key;
            if (!ParseString(key))
            {
                return false;
            }
            SkipWhitespace();
            if (!Consume(':'))
            {
                return false;
            }
            SkipWhitespace();

            JsonValue value;
            if (!ParseValue(value))
            {
                return false;
            }
            fields.push_back({std::move(key), std::move(value)});

            SkipWhitespace();
            if (Consume(','))
            {
                continue;
            }
            if (Consume('}'))
            {
                break;
            }
            return false;
        }

        SkipWhitespace();
        return AtEnd();
    }

private:
    /// Advances past JSON whitespace characters.
    void SkipWhitespace()
    {
        while (m_pos < m_input.size() &&
               std::isspace(static_cast<unsigned char>(m_input[m_pos])) != 0)
        {
            ++m_pos;
        }
    }

    /// Returns true when every input character has been consumed.
    bool AtEnd() const
    {
        return m_pos >= m_input.size();
    }

    /// Returns the current character without consuming it, or a NUL byte at end of input.
    char Peek() const
    {
        return m_pos < m_input.size() ? m_input[m_pos] : '\0';
    }

    /// Consumes expected if it is the current character; returns false without advancing otherwise.
    bool Consume(char expected)
    {
        if (Peek() != expected)
        {
            return false;
        }
        ++m_pos;
        return true;
    }

    /// Consumes a quoted JSON string and appends its decoded characters to out.
    ///
    /// Handles the standard single-character escapes; \u escapes must be followed by four more
    /// characters, which are skipped and emitted as '?' because protocol strings are ASCII.
    /// Returns false on an unterminated string, a truncated \u escape or an unknown escape.
    bool ParseString(std::string& out)
    {
        if (!Consume('"'))
        {
            return false;
        }
        out.clear();
        while (m_pos < m_input.size())
        {
            char c = m_input[m_pos++];
            if (c == '"')
            {
                return true;
            }
            if (c == '\\')
            {
                if (m_pos >= m_input.size())
                {
                    return false;
                }
                char escaped = m_input[m_pos++];
                switch (escaped)
                {
                case '"': out.push_back('"'); break;
                case '\\': out.push_back('\\'); break;
                case '/': out.push_back('/'); break;
                case 'b': out.push_back('\b'); break;
                case 'f': out.push_back('\f'); break;
                case 'n': out.push_back('\n'); break;
                case 'r': out.push_back('\r'); break;
                case 't': out.push_back('\t'); break;
                case 'u':
                    // Command strings are ASCII; skip the four code-unit characters and emit a
                    // placeholder instead of decoding the escape.
                    if (m_pos + 4 > m_input.size())
                    {
                        return false;
                    }
                    m_pos += 4;
                    out.push_back('?');
                    break;
                default:
                    return false;
                }
            }
            else
            {
                out.push_back(c);
            }
        }
        return false;
    }

    /// Consumes an optionally negative decimal integer within 64-bit limits.
    ///
    /// Negative magnitudes are limited to 2^63 and positive ones to 2^64-1; overflow, a
    /// fractional part or an exponent suffix is rejected. The magnitude and sign are stored in
    /// out.
    bool ParseInteger(JsonValue& out)
    {
        bool negative = false;
        if (Peek() == '-')
        {
            negative = true;
            ++m_pos;
        }
        if (!std::isdigit(static_cast<unsigned char>(Peek())))
        {
            return false;
        }

        const std::uint64_t maxMagnitude = negative ? 0x8000000000000000ULL : 0xFFFFFFFFFFFFFFFFULL;
        std::uint64_t magnitude = 0;
        while (std::isdigit(static_cast<unsigned char>(Peek())))
        {
            std::uint64_t digit = static_cast<std::uint64_t>(m_input[m_pos] - '0');
            if (magnitude > (maxMagnitude - digit) / 10)
            {
                return false;
            }
            magnitude = magnitude * 10 + digit;
            ++m_pos;
        }

        // Fractions/exponents are not used by the PrismaDesk pipe protocol; reject them.
        if (Peek() == '.' || Peek() == 'e' || Peek() == 'E')
        {
            return false;
        }

        out.type = JsonType::Integer;
        out.integerValue = magnitude;
        out.integerNegative = negative;
        return true;
    }

    /// Consumes a balanced run starting with open and closing at the matching close.
    ///
    /// Quoted strings are skipped with ParseString so delimiters inside them do not change the
    /// nesting depth. Only the matching open/close pair is counted. Returns false if open is
    /// missing or the input ends before balance is restored.
    bool SkipBalanced(char open, char close)
    {
        if (!Consume(open))
        {
            return false;
        }
        int depth = 1;
        while (m_pos < m_input.size() && depth > 0)
        {
            char c = m_input[m_pos++];
            // Skip quoted strings so delimiters inside them do not affect nesting.
            if (c == '"')
            {
                --m_pos;
                std::string ignored;
                if (!ParseString(ignored))
                {
                    return false;
                }
                continue;
            }
            if (c == open)
            {
                ++depth;
            }
            else if (c == close)
            {
                --depth;
            }
        }
        return depth == 0;
    }

    /// Parses one JSON value: string, integer, boolean, null, or a skipped object/array.
    ///
    /// Sets out.type accordingly; objects and arrays are consumed without being stored and get
    /// type Other. Returns false for any other token or malformed value.
    bool ParseValue(JsonValue& out)
    {
        char c = Peek();
        if (c == '"')
        {
            out.type = JsonType::String;
            return ParseString(out.stringValue);
        }
        if (c == '-' || std::isdigit(static_cast<unsigned char>(c)))
        {
            return ParseInteger(out);
        }
        if (c == 't' && m_input.compare(m_pos, 4, "true") == 0)
        {
            m_pos += 4;
            out.type = JsonType::Bool;
            out.boolValue = true;
            return true;
        }
        if (c == 'f' && m_input.compare(m_pos, 5, "false") == 0)
        {
            m_pos += 5;
            out.type = JsonType::Bool;
            out.boolValue = false;
            return true;
        }
        if (c == 'n' && m_input.compare(m_pos, 4, "null") == 0)
        {
            m_pos += 4;
            out.type = JsonType::Null;
            return true;
        }
        if (c == '{')
        {
            out.type = JsonType::Other;
            return SkipBalanced('{', '}');
        }
        if (c == '[')
        {
            out.type = JsonType::Other;
            return SkipBalanced('[', ']');
        }
        return false;
    }

    /// Input line being parsed; not owned and must outlive the parser.
    const std::string& m_input;
    /// Current read offset into m_input.
    size_t m_pos = 0;
};

/// Returns the first field with the given key, or nullptr when absent.
///
/// Duplicate keys resolve to the first occurrence in the parsed object.
const JsonValue* FindField(const std::vector<JsonField>& fields, const char* key)
{
    for (const auto& field : fields)
    {
        if (field.key == key)
        {
            return &field.value;
        }
    }
    return nullptr;
}

/// Copies the first String value stored under key into out.
///
/// Returns false when the key is missing or its value is not a string; out is left
/// untouched in that case.
bool GetString(const std::vector<JsonField>& fields, const char* key, std::string& out)
{
    const JsonValue* value = FindField(fields, key);
    if (value == nullptr || value->type != JsonType::String)
    {
        return false;
    }
    out = value->stringValue;
    return true;
}

/// Reads an unsigned 32-bit integer stored under key.
///
/// Returns false when the key is missing, is not an integer, is negative or exceeds
/// 0xFFFFFFFF; out is assigned only on success.
bool GetUInt32(const std::vector<JsonField>& fields, const char* key, std::uint32_t& out)
{
    const JsonValue* value = FindField(fields, key);
    if (value == nullptr || value->type != JsonType::Integer)
    {
        return false;
    }
    if (value->integerNegative || value->integerValue > 0xFFFFFFFFULL)
    {
        return false;
    }
    out = static_cast<std::uint32_t>(value->integerValue);
    return true;
}

/// Reads a boolean stored under key, returning defaultValue when the key is missing or its
/// value is not a boolean.
bool GetBool(const std::vector<JsonField>& fields, const char* key, bool defaultValue)
{
    const JsonValue* value = FindField(fields, key);
    if (value == nullptr || value->type != JsonType::Bool)
    {
        return defaultValue;
    }
    return value->boolValue;
}

/// Reads an unsigned 64-bit integer stored under key.
///
/// Returns false when the key is missing, is not an integer or is negative; out is assigned
/// only on success.
bool GetUInt64(const std::vector<JsonField>& fields, const char* key, std::uint64_t& out)
{
    const JsonValue* value = FindField(fields, key);
    if (value == nullptr || value->type != JsonType::Integer || value->integerNegative)
    {
        return false;
    }
    out = value->integerValue;
    return true;
}

/// Writes one response as a newline-terminated JSON line to an overlapped pipe handle.
///
/// Loops until the whole line is written, resetting the completion event and issuing a fresh
/// overlapped WriteFile for each chunk. If a write stays pending, waits for the write
/// completion event or the stop event with the idle timeout; on stop, timeout or failure it
/// cancels the operation, waits for its completion with GetOverlappedResult and returns false
/// so the caller closes the connection. Runs only on the pipe worker thread.
bool WritePipeResponse(HANDLE pipe, HANDLE ioEvent, HANDLE stopEvent, const ControlResponse& response)
{
    std::string line = BuildControlResponseJson(response);
    line.push_back('\n');

    size_t totalWritten = 0;
    while (totalWritten < line.size())
    {
        ResetEvent(ioEvent);
        OVERLAPPED overlapped = {};
        overlapped.hEvent = ioEvent;
        DWORD bytesWritten = 0;
        const DWORD remaining = static_cast<DWORD>(line.size() - totalWritten);
        BOOL writeResult = WriteFile(pipe, line.data() + totalWritten, remaining, &bytesWritten, &overlapped);
        if (!writeResult)
        {
            if (GetLastError() != ERROR_IO_PENDING)
            {
                return false;
            }
            HANDLE waits[2] = {stopEvent, ioEvent};
            DWORD wait = WaitForMultipleObjects(2, waits, FALSE, kReadIdleTimeoutMs);
            if (wait != WAIT_OBJECT_0 + 1)
            {
                CancelIoEx(pipe, &overlapped);
                DWORD ignored = 0;
                GetOverlappedResult(pipe, &overlapped, &ignored, TRUE);
                return false;
            }
            bytesWritten = 0;
            if (!GetOverlappedResult(pipe, &overlapped, &bytesWritten, FALSE))
            {
                return false;
            }
        }
        if (bytesWritten == 0)
        {
            return false;
        }
        totalWritten += bytesWritten;
    }
    return true;
}

/// Returns true when a parsed non-zero-request command is structurally dispatchable.
///
/// Commands that address a display (create, resize, remove, stats) require a non-zero logical
/// display id; display id 0 is reserved for the internal headless bootstrap and is never a valid
/// pipe target. capabilities has no display target. Validation runs before the handler so an
/// invalid command cannot create, resize, remove or inspect any monitor.
bool IsDispatchableControlCommand(const ControlCommand& command)
{
    switch (command.kind)
    {
    case ControlCommand::Kind::Create:
    case ControlCommand::Kind::Resize:
    case ControlCommand::Kind::Remove:
    case ControlCommand::Kind::Stats:
        return command.display_id != 0;
    case ControlCommand::Kind::Capabilities:
        return command.display_id == 0;
    case ControlCommand::Kind::Invalid:
    default:
        return false;
    }
}

/// Processes every complete newline-terminated line in pending and writes one response each.
///
/// A trailing CR is stripped and empty lines are skipped without a response. Each non-empty
/// line is parsed and validated before the handler runs: parse failures and unknown operations
/// answer "invalid_command", a zero request_id answers "request_id_required" without invoking
/// the handler (so invalid commands have no side effects), an invalid or zero display identity
/// for the selected operation answers "invalid_command" before the handler, a missing handler
/// answers "handler_unavailable" and exceptions answer "internal_error". Every response echoes
/// request_id and display_id from the parsed command and falls back to the command's op string,
/// then "invalid", when the handler left op empty. When an unterminated line grows beyond
/// kMaxPendingLineBytes it is discarded through the next newline, discardingUntilNewline is set,
/// and one "line_too_long" response is sent. Returns false if writing a response fails, meaning
/// the connection should be closed.
bool ProcessBufferedLines(
    std::string& pending,
    bool& discardingUntilNewline,
    const ControlPipeServer::Handler& handler,
    HANDLE pipe,
    HANDLE ioEvent,
    HANDLE stopEvent)
{
    if (discardingUntilNewline)
    {
        const size_t discardedNewline = pending.find('\n');
        if (discardedNewline == std::string::npos)
        {
            pending.clear();
            return true;
        }
        pending.erase(0, discardedNewline + 1);
        discardingUntilNewline = false;
    }

    size_t newline = 0;
    while ((newline = pending.find('\n')) != std::string::npos)
    {
        std::string line = pending.substr(0, newline);
        pending.erase(0, newline + 1);
        if (!line.empty() && line.back() == '\r')
        {
            line.pop_back();
        }
        if (line.empty())
        {
            continue;
        }

        ControlCommand command;
        ControlResponse response;
        try
        {
            if (!ParseControlLine(line, command) || command.kind == ControlCommand::Kind::Invalid)
            {
                response.error = "invalid_command";
            }
            else if (command.request_id == 0)
            {
                // Reject before invoking the handler so an uncorrelatable request has no side
                // effects (no monitor create, resize, remove or stats access).
                response.error = "request_id_required";
            }
            else if (!IsDispatchableControlCommand(command))
            {
                // Unknown operation or invalid/zero display identity: reject before the handler.
                response.error = "invalid_command";
            }
            else if (handler)
            {
                response = handler(command);
            }
            else
            {
                response.error = "handler_unavailable";
            }
        }
        catch (...)
        {
            response = ControlResponse{};
            response.error = "internal_error";
        }

        // The handler has consumed any lease; never leave it available to a later command.
        g_parsedOwnerToken.command = nullptr;
        g_parsedOwnerToken.value.clear();

        // Echo the request identifiers and fill op defaults so parse failures and handlers
        // that leave op empty still emit a complete response.
        response.request_id = command.request_id;
        response.display_id = command.display_id;
        if (response.op.empty())
        {
            response.op = command.op.empty() ? "invalid" : command.op;
        }
        if (!WritePipeResponse(pipe, ioEvent, stopEvent, response))
        {
            return false;
        }
    }
    if (pending.size() > kMaxPendingLineBytes)
    {
        // Drop everything through the next newline so the oversized line cannot be split
        // into fragments that look like commands.
        pending.clear();
        discardingUntilNewline = true;
        ControlResponse response;
        response.op = "invalid";
        response.error = "line_too_long";
        return WritePipeResponse(pipe, ioEvent, stopEvent, response);
    }
    return true;
}

/// Handles for one named-pipe instance and its overlapped I/O state.
struct PipeInstance
{
    /// Pipe handle, or INVALID_HANDLE_VALUE when the instance is empty or creation failed.
    HANDLE pipe = INVALID_HANDLE_VALUE;
    /// Manual-reset event that receives overlapped I/O completions for this instance.
    HANDLE ioEvent = nullptr;
    /// OVERLAPPED passed to ConnectNamedPipe and ReadFile; its address must stay stable while
    /// a kernel operation using it is outstanding.
    OVERLAPPED overlapped = {};
    /// True once a client is connected and the instance is ready for ReadFile.
    bool connected = false;

    /// Returns true when the instance holds a usable pipe handle.
    bool IsValid() const
    {
        return pipe != INVALID_HANDLE_VALUE && pipe != nullptr;
    }
};

/// Cancels outstanding I/O, disconnects and closes a pipe instance and its I/O event.
///
/// Safe to call on an empty instance; the structure is reset to its default state.
void ClosePipeInstance(PipeInstance& instance)
{
    if (instance.IsValid())
    {
        CancelIoEx(instance.pipe, &instance.overlapped);
        DisconnectNamedPipe(instance.pipe);
        CloseHandle(instance.pipe);
    }
    if (instance.ioEvent != nullptr)
    {
        CloseHandle(instance.ioEvent);
    }
    instance = PipeInstance{};
}
} // namespace

/// Parses one JSON request line into a command.
///
/// The line must be a flat JSON object with a string `op`. `request_id` is optional and
/// defaults to 0, but when present it must be a non-negative 64-bit integer. `create` and
/// `create_owned` require non-negative 32-bit display_id, width, height and refresh_hz, read
/// optional dpi_scale_percent (100 when absent or not an unsigned integer) and booleans hdr/sandbox
/// (false when absent or not booleans). Owned create/remove/resize require a valid owner_token.
/// `resize` and `resize_owned` require the same geometry fields and optional dpi_scale_percent.
/// `remove`,
/// `remove_owned` and `stats` require display_id; `capabilities` accepts an
/// absent display_id or an explicit unsigned 32-bit zero. Unknown fields are parsed and ignored.
/// Returns false on malformed JSON,
/// an unknown op or a missing or invalid required field.
bool ParseControlLine(const std::string& line, ControlCommand& out)
{
    g_parsedOwnerToken.command = &out;
    g_parsedOwnerToken.value.clear();
    out = ControlCommand{};
    std::vector<JsonField> fields;
    FlatJsonParser parser(line);
    if (!parser.ParseObject(fields))
    {
        return false;
    }

    if (FindField(fields, "request_id") != nullptr &&
        !GetUInt64(fields, "request_id", out.request_id))
    {
        return false;
    }

    std::string op;
    if (!GetString(fields, "op", op))
    {
        return false;
    }
    out.op = op;

    if (op == "create" || op == "create_owned")
    {
        out.kind = ControlCommand::Kind::Create;
        if (!GetUInt32(fields, "display_id", out.display_id) ||
            !GetUInt32(fields, "width", out.width) ||
            !GetUInt32(fields, "height", out.height) ||
            !GetUInt32(fields, "refresh_hz", out.refresh_hz))
        {
            return false;
        }
        if (!GetUInt32(fields, "dpi_scale_percent", out.dpi_scale_percent))
        {
            out.dpi_scale_percent = 100;
        }
        out.hdr = GetBool(fields, "hdr", false);
        out.sandbox = GetBool(fields, "sandbox", false);
        if (op == "create_owned" &&
            (!GetString(fields, "owner_token", g_parsedOwnerToken.value) ||
             !IsValidOwnerToken(g_parsedOwnerToken.value)))
        {
            g_parsedOwnerToken.value.clear();
            return false;
        }
        return true;
    }
    if (op == "resize" || op == "resize_owned")
    {
        out.kind = ControlCommand::Kind::Resize;
        if (!GetUInt32(fields, "display_id", out.display_id) ||
            !GetUInt32(fields, "width", out.width) ||
            !GetUInt32(fields, "height", out.height) ||
            !GetUInt32(fields, "refresh_hz", out.refresh_hz))
        {
            return false;
        }
        if (!GetUInt32(fields, "dpi_scale_percent", out.dpi_scale_percent))
        {
            out.dpi_scale_percent = 100;
        }
        if (op == "resize_owned" &&
            (!GetString(fields, "owner_token", g_parsedOwnerToken.value) ||
             !IsValidOwnerToken(g_parsedOwnerToken.value)))
        {
            g_parsedOwnerToken.value.clear();
            return false;
        }
        return true;
    }
    if (op == "remove" || op == "remove_owned" || op == "stats")
    {
        out.kind = op == "stats" ? ControlCommand::Kind::Stats : ControlCommand::Kind::Remove;
        if (!GetUInt32(fields, "display_id", out.display_id))
        {
            return false;
        }
        if (op == "remove_owned" &&
            (!GetString(fields, "owner_token", g_parsedOwnerToken.value) ||
             !IsValidOwnerToken(g_parsedOwnerToken.value)))
        {
            g_parsedOwnerToken.value.clear();
            return false;
        }
        return true;
    }
    if (op == "capabilities")
    {
        out.kind = ControlCommand::Kind::Capabilities;
        // The field is optional for compatibility, but when present it must be exactly uint32 zero.
        if (FindField(fields, "display_id") != nullptr &&
            !GetUInt32(fields, "display_id", out.display_id))
        {
            return false;
        }
        return out.display_id == 0;
    }
    if (op == "reclaim_orphans")
    {
        out.kind = ControlCommand::Kind::ReclaimOrphans;
        if (FindField(fields, "display_id") != nullptr &&
            !GetUInt32(fields, "display_id", out.display_id))
        {
            return false;
        }
        return out.display_id == 0;
    }
    return false;
}

/// Parses a `<hex_pid>-<hex_ts>-<hex_seq>` host lease token into its nonzero owner PID.
/// Rejects arbitrary strings (such as test tokens like `"session-a"`) so orphan reclamation
/// never targets slots that do not follow the host lease format.
bool ParseOwnerTokenPid(const std::string& token, std::uint32_t& pidOut)
{
    pidOut = 0;
    const auto isHexDigit = [](char c)
    {
        return (c >= '0' && c <= '9') || (c >= 'a' && c <= 'f') || (c >= 'A' && c <= 'F');
    };

    const size_t firstDash = token.find('-');
    if (firstDash == std::string::npos || firstDash == 0 || firstDash > 8)
    {
        return false;
    }
    const size_t secondDash = token.find('-', firstDash + 1);
    if (secondDash == std::string::npos || secondDash == firstDash + 1 ||
        secondDash + 1 >= token.size() || token.find('-', secondDash + 1) != std::string::npos)
    {
        return false;
    }
    for (size_t i = 0; i < token.size(); ++i)
    {
        if (i == firstDash || i == secondDash)
        {
            continue;
        }
        if (!isHexDigit(token[i]))
        {
            return false;
        }
    }
    std::uint64_t parsedPid = 0;
    for (size_t i = 0; i < firstDash; ++i)
    {
        const char c = token[i];
        const std::uint64_t nibble =
            (c >= '0' && c <= '9') ? static_cast<std::uint64_t>(c - '0')
            : (c >= 'a' && c <= 'f') ? static_cast<std::uint64_t>(c - 'a' + 10)
            : static_cast<std::uint64_t>(c - 'A' + 10);
        parsedPid = (parsedPid << 4) | nibble;
    }
    if (parsedPid == 0 || parsedPid > 0xFFFFFFFFULL)
    {
        return false;
    }
    pidOut = static_cast<std::uint32_t>(parsedPid);
    return true;
}

/// Returns the lease parsed with command on this thread, or an empty string for another command.
std::string GetIddOwnerToken(const ControlCommand& command)
{
    if (g_parsedOwnerToken.command != &command)
    {
        return {};
    }
    return g_parsedOwnerToken.value;
}

/// Rejects duplicate IDs and requires a lease for every external create; headless is internal-only.
const char* ValidateIddCreateCommand(
    const ControlCommand& command,
    bool displayExists,
    bool autoCreated)
{
    if (displayExists)
    {
        return "display_already_exists";
    }
    if (!autoCreated && (command.op != "create_owned" || GetIddOwnerToken(command).empty()))
    {
        return "ownership_required";
    }
    return nullptr;
}

/// Validates one owned slot mutation before the caller performs any side effect.
const char* ValidateIddOwnedMutation(
    const ControlCommand& command,
    const std::string& currentOwner,
    const char* expectedOwnedOp)
{
    const std::string token = GetIddOwnerToken(command);
    if (command.op != expectedOwnedOp || token.empty())
    {
        return "ownership_required";
    }
    if (currentOwner.empty())
    {
        return "ownership_mismatch";
    }
    return token == currentOwner ? nullptr : "ownership_mismatch";
}

/// Every external remove requires remove_owned and an exact lease match; legacy remove is denied.
const char* ValidateIddRemoveCommand(const ControlCommand& command, const std::string& currentOwner)
{
    return ValidateIddOwnedMutation(command, currentOwner, "remove_owned");
}

/// Every external resize requires resize_owned and an exact lease match, including DPI-only changes.
const char* ValidateIddResizeCommand(const ControlCommand& command, const std::string& currentOwner)
{
    return ValidateIddOwnedMutation(command, currentOwner, "resize_owned");
}

/// Rolls back a failed create only when no matching active slot survives. The raw callback keeps
/// this exception-path helper allocation-free and lets offline tests observe the production action.
void ResolveIddOwnerAfterCreateFailure(
    bool owned,
    bool matchingActiveSlot,
    void* context,
    std::uint32_t displayId,
    void (*eraseOwner)(void*, std::uint32_t))
{
    if (owned && !matchingActiveSlot && eraseOwner != nullptr)
    {
        eraseOwner(context, displayId);
    }
}

/// Builds the single-line JSON response, without a trailing newline.
///
/// Field order is fixed: request_id, op, display_id, ok, error, max_monitors,
/// active_monitors, has_os_identity, has_connector_index, then optionally the os_* identity
/// fields, connector_index, container_id and stats. Optional blocks are omitted when their
/// has_* flag is false or container_id is empty. The stats object uses the keys arrival_qpc,
/// running, assignments, device_reuses, frames, waits, processing_us, over_250_us, failures
/// and last_failure, the last as a decimal integer.
std::string BuildControlResponseJson(const ControlResponse& response)
{
    auto appendString = [](std::string& json, const std::string& value)
    {
        static constexpr char kHex[] = "0123456789abcdef";
        json.push_back('"');
        for (unsigned char c : value)
        {
            switch (c)
            {
            case '"': json += "\\\""; break;
            case '\\': json += "\\\\"; break;
            case '\b': json += "\\b"; break;
            case '\f': json += "\\f"; break;
            case '\n': json += "\\n"; break;
            case '\r': json += "\\r"; break;
            case '\t': json += "\\t"; break;
            default:
                if (c < 0x20)
                {
                    // Escape control characters so a response never spills onto a second line.
                    json += "\\u00";
                    json.push_back(kHex[(c >> 4) & 0x0F]);
                    json.push_back(kHex[c & 0x0F]);
                }
                else
                {
                    json.push_back(static_cast<char>(c));
                }
                break;
            }
        }
        json.push_back('"');
    };

    std::string json = "{\"request_id\":" + std::to_string(response.request_id);
    json += ",\"op\":";
    appendString(json, response.op);
    json += ",\"display_id\":" + std::to_string(response.display_id);
    json += ",\"ok\":";
    json += response.ok ? "true" : "false";
    json += ",\"error\":";
    appendString(json, response.error);
    json += ",\"max_monitors\":" + std::to_string(response.max_monitors);
    json += ",\"active_monitors\":" + std::to_string(response.active_monitors);
    json += ",\"has_os_identity\":";
    json += response.has_os_identity ? "true" : "false";
    json += ",\"has_connector_index\":";
    json += response.has_connector_index ? "true" : "false";
    if (response.has_os_identity)
    {
        json += ",\"os_adapter_luid_high\":" + std::to_string(response.os_adapter_luid_high);
        json += ",\"os_adapter_luid_low\":" + std::to_string(response.os_adapter_luid_low);
        json += ",\"os_target_id\":" + std::to_string(response.os_target_id);
    }
    if (response.has_connector_index)
    {
        json += ",\"connector_index\":" + std::to_string(response.connector_index);
    }
    if (!response.container_id.empty())
    {
        json += ",\"container_id\":";
        appendString(json, response.container_id);
    }
    if (response.stats)
    {
        const auto& s = *response.stats;
        json += ",\"stats\":{\"arrival_qpc\":" + std::to_string(s.arrivalQpc);
        json += ",\"running\":";
        json += s.running ? "true" : "false";
        json += ",\"assignments\":" + std::to_string(s.assignments);
        json += ",\"device_reuses\":" + std::to_string(s.deviceReuses);
        json += ",\"frames\":" + std::to_string(s.frames);
        json += ",\"waits\":" + std::to_string(s.waits);
        json += ",\"processing_us\":" + std::to_string(s.processingUs);
        json += ",\"over_250_us\":" + std::to_string(s.over250Us);
        json += ",\"failures\":" + std::to_string(s.failures);
        json += ",\"last_failure\":" + std::to_string(s.lastFailure) + "}";
    }
    json.push_back('}');
    return json;
}

/// Stops the worker thread before the server state is destroyed.
ControlPipeServer::~ControlPipeServer()
{
    Stop();
}

/// Starts the pipe server thread with the given command handler.
///
/// Returns true immediately when the server is already running. The handler, stop event and
/// running flag are set before CreateThread, so the worker sees them; if CreateEventW or
/// CreateThread fails, all partial state is released and false is returned. Pipe creation
/// happens inside the worker and is retried there until Stop.
bool ControlPipeServer::Start(Handler handler)
{
    if (m_running)
    {
        return true;
    }

    m_stop_event = CreateEventW(nullptr, TRUE, FALSE, nullptr);
    if (m_stop_event == nullptr)
    {
        return false;
    }

    m_handler = std::move(handler);
    m_firstInstanceCreated = false;
    m_running = true;
    m_thread = CreateThread(nullptr, 0, WorkerThread, this, 0, nullptr);
    if (m_thread == nullptr)
    {
        m_running = false;
        m_handler = nullptr;
        CloseHandle(m_stop_event);
        m_stop_event = nullptr;
        return false;
    }
    return true;
}

/// Signals and joins the worker thread, then releases the thread and event handles.
///
/// Idempotent: returns immediately when no thread was started. The worker observes the stop
/// event during accept and read waits, cancels pending I/O and closes its pipe instances.
void ControlPipeServer::Stop()
{
    if (!m_running && m_thread == nullptr)
    {
        return;
    }

    m_running = false;
    if (m_stop_event != nullptr)
    {
        SetEvent(m_stop_event);
    }

    if (m_thread != nullptr)
    {
        WaitForSingleObject(m_thread, INFINITE);
        CloseHandle(m_thread);
        m_thread = nullptr;
    }

    if (m_stop_event != nullptr)
    {
        CloseHandle(m_stop_event);
        m_stop_event = nullptr;
    }
    m_handler = nullptr;
    m_firstInstanceCreated = false;
}

/// Thread entry point that runs WorkerLoop and logs any exception escaping it.
///
/// Runs WorkerLoop on the server pointer in context and returns 0 in all cases.
unsigned long __stdcall ControlPipeServer::WorkerThread(void* context)
{
    try
    {
        static_cast<ControlPipeServer*>(context)->WorkerLoop();
    }
    catch (...)
    {
        PrismaIddLog("control pipe worker terminated by unexpected exception");
    }
    return 0;
}

/// Accepts connections on the named pipe and serves them one at a time until stopped.
///
/// Each instance is created duplex, byte-mode and overlapped with a 4 KiB buffer,
/// PIPE_REJECT_REMOTE_CLIENTS and, for the first successful creation of a run,
/// FILE_FLAG_FIRST_PIPE_INSTANCE. The SDDL grants full access to System and built-in
/// Administrators and read/write access to Interactive users; if converting it fails, the
/// pipe is created with a null security descriptor.
///
/// While one connection is served, a standby listening instance is kept open so the next
/// client can connect without racing close and recreate. A connection ends on stop, on the
/// idle read timeout, on end of file, on a failed read or response write, or when
/// ProcessBufferedLines reports failure. Pending I/O is cancelled before an instance is
/// closed, and the accept path waits for cancellation to complete before closing. The
/// security descriptor is freed on exit.
void ControlPipeServer::WorkerLoop()
{
    SECURITY_ATTRIBUTES securityAttributes = {};
    securityAttributes.nLength = sizeof(securityAttributes);
    PSECURITY_DESCRIPTOR securityDescriptor = nullptr;
    // Grant full control to System and built-in Administrators and read/write to interactive
    // users so an unelevated host can talk to the pipe.
    if (ConvertStringSecurityDescriptorToSecurityDescriptorW(
            L"D:(A;;GA;;;SY)(A;;GA;;;BA)(A;;GRGW;;;IU)",
            SDDL_REVISION_1,
            &securityDescriptor,
            nullptr))
    {
        securityAttributes.lpSecurityDescriptor = securityDescriptor;
        securityAttributes.bInheritHandle = FALSE;
    }

    /// Creates one listening pipe instance with the configured name and security descriptor.
    ///
    /// The first successful creation of a run also sets FILE_FLAG_FIRST_PIPE_INSTANCE so no
    /// other process can claim the pipe name first. Returns an invalid instance on failure,
    /// releasing any handle it had already opened; the caller retries after a short wait.
    auto createInstance = [this, &securityAttributes, securityDescriptor]() -> PipeInstance
    {
        PipeInstance instance;
        DWORD openMode = PIPE_ACCESS_DUPLEX | FILE_FLAG_OVERLAPPED;
        if (!m_firstInstanceCreated)
        {
            // Only the first instance of this run may claim the pipe name from another process.
            openMode |= FILE_FLAG_FIRST_PIPE_INSTANCE;
        }

        HANDLE pipe = CreateNamedPipeW(
            m_pipeName.c_str(),
            openMode,
            PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS,
            PIPE_UNLIMITED_INSTANCES,
            kPipeBufferSize,
            kPipeBufferSize,
            0,
            securityDescriptor != nullptr ? &securityAttributes : nullptr);
        if (pipe == INVALID_HANDLE_VALUE)
        {
            return instance;
        }
        m_firstInstanceCreated = true;

        HANDLE ioEvent = CreateEventW(nullptr, TRUE, FALSE, nullptr);
        if (ioEvent == nullptr)
        {
            CloseHandle(pipe);
            return instance;
        }

        instance.pipe = pipe;
        instance.ioEvent = ioEvent;
        instance.overlapped = {};
        instance.overlapped.hEvent = ioEvent;
        return instance;
    };

    PipeInstance pending;
    while (WaitForSingleObject(m_stop_event, 0) == WAIT_TIMEOUT)
    {
        try
        {
            if (!pending.IsValid())
            {
                pending = createInstance();
                if (!pending.IsValid())
                {
                    if (WaitForSingleObject(m_stop_event, 100) != WAIT_TIMEOUT)
                    {
                        break;
                    }
                    continue;
                }
            }

            if (!pending.connected)
            {
                // ConnectNamedPipe must retain this OVERLAPPED until completion. Starting it here
                // keeps the address stable in `pending`; no stack-local or later copied OVERLAPPED
                // is ever exposed to the asynchronous connect operation.
                ResetEvent(pending.ioEvent);
                pending.overlapped = {};
                pending.overlapped.hEvent = pending.ioEvent;
                const BOOL connectResult = ConnectNamedPipe(pending.pipe, &pending.overlapped);
                if (connectResult)
                {
                    pending.connected = true;
                }
                else
                {
                    const DWORD connectError = GetLastError();
                    if (connectError == ERROR_PIPE_CONNECTED)
                    {
                        pending.connected = true;
                    }
                    else if (connectError != ERROR_IO_PENDING)
                    {
                        ClosePipeInstance(pending);
                        continue;
                    }
                }

                if (!pending.connected)
                {
                    HANDLE waits[2] = {m_stop_event, pending.ioEvent};
                    // One outstanding connect. Never reset/reuse its OVERLAPPED while
                    // the kernel still owns it, including on shutdown or wait failure.
                    DWORD wait = WaitForMultipleObjects(2, waits, FALSE, INFINITE);
                    if (wait != WAIT_OBJECT_0 + 1)
                    {
                        CancelIoEx(pending.pipe, &pending.overlapped);
                        DWORD ignored = 0;
                        GetOverlappedResult(pending.pipe, &pending.overlapped, &ignored, TRUE);
                        if (wait == WAIT_OBJECT_0)
                        {
                            break;
                        }
                        ClosePipeInstance(pending);
                        continue;
                    }
                    DWORD ignoredBytes = 0;
                    if (!GetOverlappedResult(pending.pipe, &pending.overlapped, &ignoredBytes, FALSE))
                    {
                        ClosePipeInstance(pending);
                        continue;
                    }
                    pending.connected = true;
                }
            }

            // Keep a standby instance listening while the current connection is processed so the
            // next one-command client can connect without racing our close/recreate cycle.
            PipeInstance current = pending;
            pending = createInstance();

            std::string lineBuffer;
            bool discardingUntilNewline = false;
            char buffer[2048];
            for (;;)
            {
                if (WaitForSingleObject(m_stop_event, 0) != WAIT_TIMEOUT)
                {
                    break;
                }

                ResetEvent(current.ioEvent);
                std::memset(&current.overlapped, 0, sizeof(current.overlapped));
                current.overlapped.hEvent = current.ioEvent;

                DWORD bytesRead = 0;
                BOOL readResult = ReadFile(current.pipe, buffer, sizeof(buffer), &bytesRead, &current.overlapped);
                if (!readResult)
                {
                    DWORD readError = GetLastError();
                    if (readError != ERROR_IO_PENDING)
                    {
                        break;
                    }
                    HANDLE waits[2] = {m_stop_event, current.ioEvent};
                    DWORD wait = WaitForMultipleObjects(2, waits, FALSE, kReadIdleTimeoutMs);
                    if (wait != WAIT_OBJECT_0 + 1)
                    {
                        CancelIoEx(current.pipe, &current.overlapped);
                        DWORD ignored = 0;
                        GetOverlappedResult(current.pipe, &current.overlapped, &ignored, TRUE);
                        break;
                    }
                    bytesRead = 0;
                    if (!GetOverlappedResult(current.pipe, &current.overlapped, &bytesRead, FALSE))
                    {
                        break;
                    }
                }

                if (bytesRead == 0)
                {
                    break;
                }
                try
                {
                    lineBuffer.append(buffer, bytesRead);
                    if (!ProcessBufferedLines(lineBuffer, discardingUntilNewline, m_handler, current.pipe, current.ioEvent, m_stop_event))
                    {
                        break;
                    }
                }
                catch (...)
                {
                    // Drop the partial line so the next read starts from a clean buffer.
                    lineBuffer.clear();
                    discardingUntilNewline = false;
                }
            }

            ClosePipeInstance(current);
        }
        catch (...)
        {
            if (pending.IsValid())
            {
                ClosePipeInstance(pending);
            }
            PrismaIddLog("control pipe worker caught exception while serving a connection");
        }

        if (WaitForSingleObject(m_stop_event, 0) != WAIT_TIMEOUT)
        {
            break;
        }
    }

    if (pending.IsValid())
    {
        ClosePipeInstance(pending);
    }
    if (securityDescriptor != nullptr)
    {
        LocalFree(securityDescriptor);
    }
}
