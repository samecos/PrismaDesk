<#
.SYNOPSIS
Samples frame statistics of one running PrismaDesk IDD virtual display over a time window.

.DESCRIPTION
Query a running IDD without creating displays, capturing pixels or changing modes. Sends two
read-only stats requests to the PrismaDeskIddControl named pipe, separated by -Seconds, and
prints the deltas. Each request is validated against its request_id, op and display_id and
requires ok=true. If arrival_qpc changes between the two snapshots the display was recreated
during the window and the script throws instead of mixing counters.

Machine changes: none. The script does not create displays, capture pixels, change display
modes or touch the driver store, and it does not require elevation; it only opens the control
pipe, queries one existing display and disposes the connection between samples. Requires the
PrismaDesk IDD driver to be installed and running with a virtual display matching -DisplayId.
The pipe DACL allows interactive users to read and write.

.PARAMETER DisplayId
Logical display_id of the virtual display to sample. Must identify an existing display; the
driver reports display_not_found otherwise.

.PARAMETER Seconds
Sampling window in seconds, between 1 and 3600. Defaults to 10.

.PARAMETER PipeName
Name of the control pipe without the \\.\pipe\ prefix. Defaults to PrismaDeskIddControl.

.EXAMPLE
.\drivers\prismadesk-idd\scripts\measure-driver.ps1 -DisplayId 100 -Seconds 30

Samples display 100 for 30 seconds and prints frame rate, waits, processing time, failures and
reassignment counters for the window.

.NOTES
Counters start at monitor arrival. Fields are read individually from best-effort snapshots,
so window boundaries can differ by a frame; longer windows give steadier rates.
#>
[CmdletBinding()]
param(
    [Parameter(Mandatory)]
    [uint32]$DisplayId,
    [ValidateRange(1, 3600)]
    [int]$Seconds = 10,
    [string]$PipeName = 'PrismaDeskIddControl'
)

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'

# Reads one stats response over a fresh pipe connection and verifies it matches this request.
function Read-IddFrameStats([long]$RequestId) {
    $pipe = [IO.Pipes.NamedPipeClientStream]::new(
        '.', $PipeName, [IO.Pipes.PipeDirection]::InOut, [IO.Pipes.PipeOptions]::Asynchronous)
    try {
        $pipe.Connect(2000)
        # Use a timestamp-based request_id so a delayed reply from an earlier request cannot match.
        $request = @{op = 'stats'; display_id = $DisplayId; request_id = $RequestId} | ConvertTo-Json -Compress
        $bytes = [Text.Encoding]::UTF8.GetBytes($request + [char]10)
        if (-not $pipe.WriteAsync($bytes, 0, $bytes.Length).Wait(2000)) {
            throw 'IDD stats write timed out'
        }
        $reader = [IO.StreamReader]::new($pipe)
        $read = $reader.ReadLineAsync()
        if (-not $read.Wait(2000) -or $null -eq $read.Result) {
            throw 'IDD stats read timed out or the driver closed the pipe'
        }
        $reply = $read.Result | ConvertFrom-Json
        # Accept the reply only when request_id, op and display_id match and ok is true.
        if ($reply.request_id -ne $RequestId -or $reply.op -cne 'stats' -or $reply.display_id -ne $DisplayId) {
            throw 'Mismatched IDD stats response. Check driver version and display ID.'
        }
        if ($reply.ok -ne $true) { throw "IDD stats failed ($($reply.error))" }
        return $reply.stats
    }
    finally {
        $pipe.Dispose()
    }
}

$first = Read-IddFrameStats ([Diagnostics.Stopwatch]::GetTimestamp())
$timer = [Diagnostics.Stopwatch]::StartNew()
Start-Sleep -Seconds $Seconds
$last = Read-IddFrameStats ([Diagnostics.Stopwatch]::GetTimestamp())
$timer.Stop()
# arrival_qpc changes when the monitor is recreated, so mixed snapshots are discarded.
if ($last.arrival_qpc -ne $first.arrival_qpc) {
    throw 'Display was replaced during sampling. Discarding mixed counters.'
}

# Subtract the first snapshot to report window totals; processing_us is averaged per frame.
$frames = $last.frames - $first.frames
$failures = $last.failures - $first.failures
$elapsed = $timer.Elapsed.TotalSeconds
[pscustomobject]@{
    DisplayId = $DisplayId
    Seconds = [math]::Round($elapsed, 3)
    Running = $last.running
    CompletedFrames = $frames
    DriverFramesPerSecond = [math]::Round($frames / $elapsed, 2)
    Waits = $last.waits - $first.waits
    MeanProcessingUs = if ($frames -gt 0) { [math]::Round(($last.processing_us - $first.processing_us) / $frames, 2) }
    FramesOver250Us = $last.over_250_us - $first.over_250_us
    Failures = $failures
    LastFailure = if ($failures -gt 0) { '0x{0:X8}' -f [int]$last.last_failure }
    Reassignments = $last.assignments - $first.assignments
    DeviceReusesSinceArrival = $last.device_reuses
}
