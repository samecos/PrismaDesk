#ifndef NOMINMAX
#define NOMINMAX
#endif

#include <windows.h>

#include "Log.h"

#include <cstdarg>
#include <cstdio>

namespace
{
constexpr wchar_t kLogDirectory[] = L"C:\\ProgramData\\PrismaDesk";
constexpr wchar_t kLogPath[] = L"C:\\ProgramData\\PrismaDesk\\idd-driver.log";

INIT_ONCE g_logInitOnce = INIT_ONCE_STATIC_INIT;
CRITICAL_SECTION g_logLock;

BOOL CALLBACK InitializeLogLock(PINIT_ONCE, PVOID, PVOID*)
{
    InitializeCriticalSection(&g_logLock);
    return TRUE;
}

void WriteLogLine(char* line)
{
    OutputDebugStringA(line);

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

void PrismaIddInitLogging()
{
    InitOnceExecuteOnce(&g_logInitOnce, InitializeLogLock, nullptr, nullptr);
}

void PrismaIddLog(const char* format, ...)
{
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
        return;
    }

    EnterCriticalSection(&g_logLock);
    WriteLogLine(line);
    LeaveCriticalSection(&g_logLock);
}
