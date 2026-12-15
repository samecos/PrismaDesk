#ifndef NOMINMAX
#define NOMINMAX
#endif

#include <windows.h>
#include <sddl.h>

#include "ControlPipe.h"
#include "Log.h"

#include <cctype>
#include <cstdint>
#include <cstring>
#include <string>
#include <utility>
#include <vector>

namespace
{
constexpr wchar_t kPipeName[] = L"\\\\.\\pipe\\PrismaDeskIddControl";
constexpr DWORD kPipeBufferSize = 4096;
constexpr DWORD kConnectPollTimeoutMs = 100;
constexpr DWORD kReadIdleTimeoutMs = 1500;
constexpr size_t kMaxPendingLineBytes = 4096;

enum class JsonType
{
    String,
    Integer,
    Bool,
    Null,
    Other,
};

struct JsonValue
{
    JsonType type = JsonType::Other;
    std::string stringValue;
    std::uint64_t integerValue = 0;
    bool integerNegative = false;
    bool boolValue = false;
};

struct JsonField
{
    std::string key;
    JsonValue value;
};

class FlatJsonParser
{
public:
    explicit FlatJsonParser(const std::string& input) : m_input(input) {}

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
    void SkipWhitespace()
    {
        while (m_pos < m_input.size() &&
               std::isspace(static_cast<unsigned char>(m_input[m_pos])) != 0)
        {
            ++m_pos;
        }
    }

    bool AtEnd() const
    {
        return m_pos >= m_input.size();
    }

    char Peek() const
    {
        return m_pos < m_input.size() ? m_input[m_pos] : '\0';
    }

    bool Consume(char expected)
    {
        if (Peek() != expected)
        {
            return false;
        }
        ++m_pos;
        return true;
    }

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
                    // Command strings are ASCII; consume 4 hex digits without decoding escapes.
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

    const std::string& m_input;
    size_t m_pos = 0;
};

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

bool GetBool(const std::vector<JsonField>& fields, const char* key, bool defaultValue)
{
    const JsonValue* value = FindField(fields, key);
    if (value == nullptr || value->type != JsonType::Bool)
    {
        return defaultValue;
    }
    return value->boolValue;
}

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
        pending.clear();
        discardingUntilNewline = true;
        ControlResponse response;
        response.op = "invalid";
        response.error = "line_too_long";
        return WritePipeResponse(pipe, ioEvent, stopEvent, response);
    }
    return true;
}

struct PipeInstance
{
    HANDLE pipe = INVALID_HANDLE_VALUE;
    HANDLE ioEvent = nullptr;
    OVERLAPPED overlapped = {};
    bool connected = false;

    bool IsValid() const
    {
        return pipe != INVALID_HANDLE_VALUE && pipe != nullptr;
    }
};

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

bool ParseControlLine(const std::string& line, ControlCommand& out)
{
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

    if (op == "create")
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
        return true;
    }
    if (op == "resize")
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
        return true;
    }
    if (op == "remove")
    {
        out.kind = ControlCommand::Kind::Remove;
        return GetUInt32(fields, "display_id", out.display_id);
    }
    if (op == "capabilities")
    {
        out.kind = ControlCommand::Kind::Capabilities;
        return true;
    }
    return false;
}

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
    json.push_back('}');
    return json;
}

ControlPipeServer::~ControlPipeServer()
{
    Stop();
}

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

void ControlPipeServer::WorkerLoop()
{
    SECURITY_ATTRIBUTES securityAttributes = {};
    securityAttributes.nLength = sizeof(securityAttributes);
    PSECURITY_DESCRIPTOR securityDescriptor = nullptr;
    if (ConvertStringSecurityDescriptorToSecurityDescriptorW(
            L"D:(A;;GA;;;SY)(A;;GA;;;BA)(A;;GRGW;;;IU)",
            SDDL_REVISION_1,
            &securityDescriptor,
            nullptr))
    {
        securityAttributes.lpSecurityDescriptor = securityDescriptor;
        securityAttributes.bInheritHandle = FALSE;
    }

    auto createInstance = [this, &securityAttributes, securityDescriptor]() -> PipeInstance
    {
        PipeInstance instance;
        DWORD openMode = PIPE_ACCESS_DUPLEX | FILE_FLAG_OVERLAPPED;
        if (!m_firstInstanceCreated)
        {
            openMode |= FILE_FLAG_FIRST_PIPE_INSTANCE;
        }

        HANDLE pipe = CreateNamedPipeW(
            kPipeName,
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
    while (m_running && WaitForSingleObject(m_stop_event, 0) == WAIT_TIMEOUT)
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
                    DWORD wait = WaitForMultipleObjects(2, waits, FALSE, kConnectPollTimeoutMs);
                    if (wait == WAIT_OBJECT_0)
                    {
                        break;
                    }
                    if (wait == WAIT_TIMEOUT)
                    {
                        continue;
                    }
                    if (wait != WAIT_OBJECT_0 + 1)
                    {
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
