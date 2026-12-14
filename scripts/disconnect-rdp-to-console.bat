@echo off
chcp 65001 >nul
:: Disconnects an active Microsoft Remote Desktop (RDP) session WITHOUT leaving the user session
:: in headless "Disc" state — immediately reattaches the current Windows session to the physical
:: GPU console (e.g. NVIDIA RTX 5070 Ti) so PrismaDesk DXGI + NVENC 4:4:4 streaming stays active!

net session >nul 2>&1
if %errorLevel% neq 0 (
    echo 正在请求管理员权限以将当前会话切回物理显卡控制台 ^(console^)...
    powershell -NoProfile -Command "Start-Process -FilePath '%~f0' -Verb RunAs"
    exit /b
)

for /f "tokens=3,4" %%a in ('query session %USERNAME% ^| findstr /i "Active rdp-tcp"') do (
    if "%%b"=="Active" (
        echo 正在将会话 ID %%a 切回物理显卡控制台 ^(tscon %%a /dest:console^)...
        %SystemRoot%\System32\tscon.exe %%a /dest:console
        exit /b
    )
    echo 正在将会话 ID %%a 切回物理显卡控制台 ^(tscon %%a /dest:console^)...
    %SystemRoot%\System32\tscon.exe %%a /dest:console
    exit /b
)

:: Fallback: query current process SessionId directly via PowerShell
for /f %%s in ('powershell -NoProfile -Command "(Get-Process -Id $PID).SessionId"') do (
    echo 正在将会话 ID %%s 切回物理显卡控制台 ^(tscon %%s /dest:console^)...
    %SystemRoot%\System32\tscon.exe %%s /dest:console
)
