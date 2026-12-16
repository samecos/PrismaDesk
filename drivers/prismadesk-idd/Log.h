#pragma once

/**
 * @file Log.h
 * @brief Declares the lightweight file and debug-output logger used by the IDD driver.
 *
 * The driver does not link a CRT logging framework. These functions write timestamped text
 * lines to OutputDebugStringA and append them to C:\ProgramData\PrismaDesk\idd-driver.log.
 * Initialization is automatic and idempotent, so callers do not need a separate startup step.
 * Callers must run at PASSIVE_LEVEL because logging performs file I/O.
 */

/// Initializes the process-wide log critical section once; later calls are no-ops.
void PrismaIddInitLogging();

/// Formats a printf-style message with a timestamp and thread id and appends one log line.
///
/// Uses fixed internal buffers. An overlong formatted message is truncated and forced to end
/// with a newline; the whole entry is dropped if the timestamp prefix and message do not fit
/// the line buffer. Thread-safe through the one-time log lock; requires PASSIVE_LEVEL because
/// the line is written to a file.
void PrismaIddLog(const char* format, ...);
