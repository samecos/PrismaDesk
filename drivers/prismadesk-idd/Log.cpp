/**
 * @file Log.cpp
 * @brief Implements the driver logger that emits each line to DebugView and appends it to a
 *        fixed file under C:\ProgramData\PrismaDesk.
 *
 * Every call opens the log file, appends one line with WriteFile and closes the handle again,
 * so no file handle is retained between calls. A critical section created through INIT_ONCE
 * serializes concurrent callers within the process. All functions here perform file I/O and
 * therefore require PASSIVE_LEVEL.
 */

#ifndef NOMINMAX
#define NOMINMAX
#endif

#include <windows.h>

#include "Log.h"

#include <cstdarg>
#include <cstdio>

namespace
{
/// Directory created on demand before opening the log file.
constexpr wchar_t kLogDirectory[] = L"C:\\ProgramData\\PrismaDesk";

/// Fixed append-only log file path inside kLogDirectory.
constexpr wchar_t kLogPath[] = L"C:\\ProgramData\\PrismaDesk\\idd-driver.log";

/// One-shot initialization state for g_logLock.
INIT_ONCE g_logInitOnce = INIT_ONCE_STATIC_INIT;

/// Serializes the open-append-close sequence in WriteLogLine across threads.
CRITICAL_SECTION g_logLock;

/// INIT_ONCE callback that initializes g_logLock once per process.
BOOL CALLBACK InitializeLogLock(PINIT_ONCE, PVOID, PVOID*)
{
    InitializeCriticalSection(&g_logLock);
    return TRUE;
}

/// Emits one complete line to the debugger and appends it to the log file.
///
/// The caller must hold g_logLock. Failures to create the directory or to open and write the
/// file are ignored; the file handle is closed before returning.
void WriteLogLine(char* line)
{
    OutputDebugStringA(line);

    // The directory may not exist on first use; CreateFileW below tolerates failure, so the
    // return value here is not checked.
    CreateDirectoryW(kLogDirectory, nullptr);
    HANDLE file = CreateFileW(
        kLogPath,
        FILE_APPEND_DATA,
        FILE_SHARE_READ | FILE_SHARE_WRITE,
        nullptr,
        OPEN_ALWAYS,
        FILE_ATTRIBUTE_NORMAL,
        nullptr);
    if (file == INVALID_HANDLE_VALUE)
    {
        return;
    }

    size_t length = 0;
    while (line[length] != '\0')
    {
        ++length;
    }
    DWORD written = 0;
    WriteFile(file, line, static_cast<DWORD>(length), &written, nullptr);
    CloseHandle(file);
}
} // namespace

/// Runs InitializeLogLock through InitOnceExecuteOnce; safe to call repeatedly from any thread.
void PrismaIddInitLogging()
{
    InitOnceExecuteOnce(&g_logInitOnce, InitializeLogLock, nullptr, nullptr);
}

/// Formats the message and timestamped line, then appends it while holding g_logLock.
///
/// The line format is "[YYYY-MM-DD HH:MM:SS.mmm tid=<thread id>] <message>\n" using local
/// time. Messages longer than the 1024-byte buffer are truncated and forced to end with a
/// newline; if the prefixed line does not fit the 1200-byte buffer, the entry is dropped.
void PrismaIddLog(const char* format, ...)
{
    // Idempotent; covers callers that log before DriverEntry runs PrismaIddInitLogging().
    PrismaIddInitLogging();

    SYSTEMTIME now = {};
    GetLocalTime(&now);

    char message[1024];
    va_list args;
    va_start(args, format);
    int messageLength = _vsnprintf_s(message, sizeof(message), _TRUNCATE, format, args);
    va_end(args);
    if (messageLength < 0)
    {
        // _vsnprintf_s returns a negative value when it truncates the output; force a trailing
        // newline and terminator so the truncated entry still ends cleanly in the log file.
        message[sizeof(message) - 2] = '\n';
        message[sizeof(message) - 1] = '\0';
    }

    char line[1200];
    int lineLength = _snprintf_s(
        line,
        sizeof(line),
        _TRUNCATE,
        "[%04u-%02u-%02u %02u:%02u:%02u.%03u tid=%lu] %s\n",
        now.wYear,
        now.wMonth,
        now.wDay,
        now.wHour,
        now.wMinute,
        now.wSecond,
        now.wMilliseconds,
        static_cast<unsigned long>(GetCurrentThreadId()),
        message);
    if (lineLength < 0)
    {
        // Drop the entry when the timestamp prefix and message did not fit the line buffer.
        return;
    }

    // Serialize the open/append/close sequence so concurrent lines are not interleaved.
    EnterCriticalSection(&g_logLock);
    WriteLogLine(line);
    LeaveCriticalSection(&g_logLock);
}
