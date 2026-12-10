@echo off
setlocal EnableExtensions
title PR 4297 exact head and resize test
set "THERE=%~dp0"
if "%THERE:~-1%"=="\" set "THERE=%THERE:~0,-1%"

rem Three builds, nothing patched in the first two: upstream main 5cd3b85,
rem pull request 4297's exact head b8d2894, and that head with a test-only
rem switch that changes the swap chain's size at set times (run 5 only).
set "TPMNAME=PresentMon-2.6.1-x64.exe"
set "TPMURL=https://github.com/GameTechDev/PresentMon/releases/download/v2.6.1/PresentMon-2.6.1-x64.exe"
set "TPMSHA=809C339627136CB618B1C702A330045614D90BED42A9A4C74F0D817D8142845A"

rem The test folder: the LarpTest Larp folder (bin\larp.exe and game-dir.txt
rem in it). Never the normal Larp-1.3.0 folder: these builds would translate
rem shaders into its cache.
set "TROOT="
call :tryroot "%THERE%"
call :tryroot "%THERE%\Larp"
call :tryroot "%THERE%\.."
call :tryroot "%THERE%\..\.."
call :tryroot "D:\gta6\LarpTest\Larp"
call :tryroot "D:\gta6\LarpTest"
if defined TROOT goto haveroot
echo ERROR: the LarpTest folder was not found.
echo It is the folder that has bin\larp.exe and game-dir.txt in it, normally D:\gta6\LarpTest\Larp.
echo This file was started from: %THERE%
echo Tell Claude what this window says.
pause
exit /b 1
:haveroot
cd /d "%TROOT%"
if not exist "%TROOT%\logs" mkdir "%TROOT%\logs"

rem The builds: an unzipped pr4297-exact-builds folder near here or in
rem Downloads; else the zip itself, unzipped into the test folder.
set "TBUILD="
call :trybuild "%TROOT%\pr4297-exact-builds"
call :trybuild "%THERE%\pr4297-exact-builds"
call :trybuild "%USERPROFILE%\Downloads\pr4297-exact-builds"
if defined TBUILD goto havebuild
set "TZIP="
for %%Z in ("%USERPROFILE%\Downloads\pr4297-exact-builds*.zip" "%THERE%\pr4297-exact-builds*.zip" "%TROOT%\pr4297-exact-builds*.zip") do if exist "%%~fZ" set "TZIP=%%~fZ"
if not defined TZIP (
    echo ERROR: the test builds were not found.
    echo Download pr4297-exact-builds from the build run page, Artifacts section.
    echo Leave the zip in Downloads: this file unzips it by itself.
    pause
    exit /b 1
)
echo Unzipping %TZIP% ...
if exist "%TROOT%\pr4297-exact-builds\" rmdir /s /q "%TROOT%\pr4297-exact-builds"
mkdir "%TROOT%\pr4297-exact-builds"
tar -xf "%TZIP%" -C "%TROOT%\pr4297-exact-builds"
call :trybuild "%TROOT%\pr4297-exact-builds"
if defined TBUILD goto havebuild
echo ERROR: the zip did not hold the main, head and resize folders.
echo Zip: %TZIP%
echo Tell Claude what this window says.
pause
exit /b 1
:havebuild

rem PresentMon (Intel's free frame timing tool) measures when each picture
rem reaches the screen. Downloaded once from GitHub, checked against the
rem exact file Claude looked at.
set "TPM=%TROOT%\%TPMNAME%"
if exist "%TPM%" goto checkpm
if exist "%USERPROFILE%\Downloads\%TPMNAME%" copy /Y "%USERPROFILE%\Downloads\%TPMNAME%" "%TPM%" >nul
if exist "%TPM%" goto checkpm
echo Downloading PresentMon from GitHub (1 MB) ...
curl.exe -L --fail --silent --show-error -o "%TPM%" "%TPMURL%"
if not exist "%TPM%" (
    echo ERROR: PresentMon could not be downloaded.
    echo Download it in the browser from:
    echo   %TPMURL%
    echo and leave it in Downloads, then start this file again.
    pause
    exit /b 1
)
:checkpm
set "TGOT="
for /f "usebackq delims=" %%H in (`powershell -NoProfile -Command "(Get-FileHash -Algorithm SHA256 -LiteralPath '%TPM%').Hash"`) do set "TGOT=%%H"
if /i not "%TGOT%"=="%TPMSHA%" (
    echo ERROR: %TPMNAME% is not the expected file. It was deleted.
    echo Expected SHA-256 %TPMSHA%
    echo Got      %TGOT%
    del "%TPM%"
    echo Start this file again to download it once more, or tell Claude.
    pause
    exit /b 1
)

rem game-dir.txt is UTF-8: read it with code page 65001, then restore.
set "TOLDCP="
for /f "tokens=2 delims=:." %%c in ('chcp') do set /a "TOLDCP=%%c"
chcp 65001 >nul
set /p "TGAME="<"%TROOT%\game-dir.txt"
if defined TOLDCP chcp %TOLDCP% >nul
set "TGAME=%TGAME:"=%"
if "%TGAME:~-1%"=="\" set "TGAME=%TGAME:~0,-1%"
rem Drop a byte order mark that Notepad puts before the drive letter.
if not "%TGAME:~1,1%"==":" set "TGAME=%TGAME:~1%"
if not "%TGAME:~1,1%"==":" set "TGAME=%TGAME:~1%"
if not "%TGAME:~1,1%"==":" set "TGAME=%TGAME:~1%"
if not exist "%TGAME%\game_scarlett_master.exe" (
    echo ERROR: game_scarlett_master.exe was not found at:
    echo   %TGAME%
    pause
    exit /b 1
)

rem Copies of the bin folder for the builds, so the normal bin folder is
rem untouched: bin-pr4297 for the pull request's head (and the resize run,
rem last), bin-pr4297-main for main. The NVIDIA driver keeps its own
rem pipeline cache per larp.exe copy, so each build keeps its own copy, and
rem each gets a warm-up start before it is measured. The program keeps its
rem name larp.exe, which the NVIDIA driver profile needs.
for %%B in (bin-pr4297 bin-pr4297-main) do if not exist "%TROOT%\%%B\" (
    echo Copying the bin folder to %%B, once. This takes a few seconds.
    xcopy "%TROOT%\bin" "%TROOT%\%%B\" /E /I /Q /Y >nul
)

rem The helper that watches each run: it waits until the game's world is
rem shown, measures, and closes the game as Alt+F4 does. It is the last
rem part of this file, written out next to the logs.
set "TWATCH=%TROOT%\logs\pr4297-watch.ps1"
powershell -NoProfile -Command "$t = [IO.File]::ReadAllText('%~f0'); $m = '#' + '#PS-WATCHER'; $i = $t.IndexOf($m); if ($i -lt 0) { exit 1 }; [IO.File]::WriteAllText('%TWATCH%', $t.Substring($i))"
if errorlevel 1 (
    echo ERROR: the watcher part at the end of this file is missing.
    echo Paste the whole text from Claude again, down to the last line.
    pause
    exit /b 1
)

:menu
cls
echo PR 4297 test: 7 runs. Every run closes the game by itself.
echo.
call :show 0 "warm-up of the pull request's build, translates shaders once"
call :show 6 "warm-up of main's build"
call :show 1 "upstream main"
call :show 2 "pull request 4297, exact head"
call :show 3 "pull request 4297, exact head"
call :show 4 "upstream main"
call :show 5 "resize check: the picture changes size every 10 seconds"
echo.
set "TNEXT="
for %%N in (0 6 1 2 3 4 5) do if not defined TNEXT if not exist "%TROOT%\logs\pr4297-run%%N.ok" set "TNEXT=%%N"
if not defined TNEXT goto alldone
set "TPICK="
set /p "TPICK=Press Enter to start run %TNEXT% (or type a run number to redo it, Q to quit): "
if /i "%TPICK%"=="Q" exit /b 0
if not defined TPICK set "TPICK=%TNEXT%"
call :start %TPICK%
goto menu

:alldone
echo All runs are done. Packing the logs...
if exist "%TROOT%\logs\pr4297-test-logs.zip" del "%TROOT%\logs\pr4297-test-logs.zip"
powershell -NoProfile -Command "$f = Get-ChildItem -LiteralPath '%TROOT%\logs' -Filter 'pr4297-run*' | Where-Object { $_.Extension -ne '.ok' }; Compress-Archive -Force -LiteralPath $f.FullName -DestinationPath '%TROOT%\logs\pr4297-test-logs.zip'"
if exist "%TROOT%\logs\pr4297-test-logs.zip" (
    echo.
    echo Done. Upload this file to Claude:
    echo   %TROOT%\logs\pr4297-test-logs.zip
) else (
    echo The zip was not made. Upload the logs\pr4297-run* files instead.
)
echo.
echo To redo a run, delete its logs\pr4297-runN.ok file and start this file again.
pause
exit /b 0

:show
set "TMARK="
if exist "%TROOT%\logs\pr4297-run%1.ok" set "TMARK=[done]"
echo   Run %1  %~2 %TMARK%
exit /b 0

:plan
rem %1 = run number: sets the build, the watcher's times and file names.
set "TSIDE="
set "TPMON=1"
set "TSETTLE=30"
set "TMEASURE=90"
set "TWAITFOR="
if "%1"=="0" (
    set "TSIDE=head"
    set "TPMON="
    set "TSETTLE=0"
    set "TMEASURE=120"
)
if "%1"=="6" (
    set "TSIDE=main"
    set "TPMON="
    set "TSETTLE=0"
    set "TMEASURE=120"
)
if "%1"=="1" set "TSIDE=main"
if "%1"=="2" set "TSIDE=head"
if "%1"=="3" set "TSIDE=head"
if "%1"=="4" set "TSIDE=main"
if "%1"=="5" (
    set "TSIDE=resize"
    set "TWAITFOR=testsize done"
)
if not defined TSIDE exit /b 0
set "TBIN=%TROOT%\bin-pr4297"
if "%TSIDE%"=="main" set "TBIN=%TROOT%\bin-pr4297-main"
set "TLOG=%TROOT%\logs\pr4297-run%1.log"
set "TPMCSV=%TROOT%\logs\pr4297-run%1-presentmon.csv"
set "TMARKS=%TROOT%\logs\pr4297-run%1-markers.csv"
set "TEXE=%TROOT%\logs\pr4297-run%1-exe.txt"
set "TGO=%TROOT%\logs\pr4297-go.txt"
exit /b 0

:start
rem %1 = run number.
call :plan %1
if not defined TSIDE exit /b 0
if exist "%TROOT%\logs\pr4297-run%1.ok" del "%TROOT%\logs\pr4297-run%1.ok"
for %%F in ("%TPMCSV%" "%TMARKS%" "%TEXE%" "%TGO%") do if exist "%%~F" del "%%~F"

rem This run's build in its bin copy (copied only when it is not there
rem yet), checked against the build's own checksum file.
call :exeok
if errorlevel 1 copy /Y "%TBUILD%\%TSIDE%\larp.exe" "%TBIN%\larp.exe" >nul
call :exeok
if errorlevel 1 (
    echo ERROR: the copied larp.exe is not the %TSIDE% build. Tell Claude what this window says.
    pause
    exit /b 0
)

rem Nothing from an earlier launcher or the system may leak into the run.
for /f "delims==" %%V in ('set LARP_ 2^>nul') do set "%%V="

set "LARP_GAME_DIR=%TGAME%"
set "LARP_CACHE_DIR=%TROOT%\cache"
set "LARP_DATA_DIR=%TROOT%\data"
set "LARP_DLSS_PATH=%TROOT%\bin\dlss"
set "LARP_FSR_PATH=%TROOT%\bin\fsr"
set "LARP_SHADER_REPLACE=%TBUILD%\%TSIDE%\shader-replace"
rem 4K with DLSS at native size (DLAA) so the graphics card is the limit,
rem which is when frame generation's pictures bunch up. The same for every
rem run; the pull request's switch (LARP_PRESENT_QUEUE) is left at its
rem default, on with an NVIDIA card.
set "LARP_UPSCALER=dlss"
set "LARP_UPSCALER_SCALE=native"
set "LARP_FRAME_GENERATOR=dlss"
set "LARP_FG_BACKEND=ngx"
set "LARP_FRAME_GENERATION=2x"
set "LARP_FRAME_RATE=60"
set "LARP_REFLEX=on"
rem The builds take turns, so a pipeline list kept for one build is never
rem the other's: off in every run alike.
set "LARP_WARM_MANIFEST=off"
if "%TSIDE%"=="resize" (
    set "LARP_TEST_STEPS=3840x2160@2,2560x1440@2,3840x2160@2,1920x1080@2,3840x2160@2,3840x2160@3,3840x2160@4,2560x1440@4,3840x2160@4,3840x2160@2"
    set "LARP_TEST_STEP_SECONDS=10"
    set "LARP_TEST_GO=%TGO%"
)

cls
echo Run %1 (%TSIDE%)
echo.
if defined TPMON (
    echo  A Windows prompt asks whether PresentMon may make changes: click Yes.
    echo  Two PresentMon windows open, one of them says "Started recording.".
    echo  Leave both alone. When the game has closed, this window may ask you to
    echo  click Yes once more, so that PresentMon stops and saves its file.
    echo.
)
if "%1"=="0" (
    echo  The first start of this build translates shaders: the loading screen
    echo  can stay for many minutes with a count at the top. That is expected.
    echo.
    echo  1. Load the SAME save you always use for tests. Do not save.
    echo  2. When the world appears, let go of mouse, keyboard and controller.
    echo  3. The game closes by itself 2 minutes later. Just wait.
) else (
    echo  1. Load the SAME save as always. Do not save.
    echo  2. When the world appears, let go of mouse, keyboard and controller.
    echo     Do not move the camera. Do not open any menu.
    echo  3. The game closes by itself about 2 minutes later. Just wait.
)
if "%1"=="5" (
    echo     In this run the picture gets smaller and bigger again every 10
    echo     seconds, for about 2 minutes: that is the test.
)
echo.
if not defined TPMON goto startgame
echo Starting PresentMon...
start "PresentMon" "%TPM%" --process_name larp.exe --output_file "%TPMCSV%" --qpc_time --v1_metrics --no_console_stats --terminate_on_proc_exit --session_name LarpPr4297 --stop_existing_session --restart_as_admin
echo.
echo Click Yes on the Windows prompt. Then press any key HERE to start the game.
pause >nul
:startgame
set "TGOARG=none"
if "%TSIDE%"=="resize" set "TGOARG=%TGO%"
set "TWAITARG=none"
if defined TWAITFOR set "TWAITARG=%TWAITFOR%"
start "" /b powershell -NoProfile -ExecutionPolicy Bypass -File "%TWATCH%" -Log "%TLOG%" -Markers "%TMARKS%" -Settle %TSETTLE% -Measure %TMEASURE% -Go "%TGOARG%" -WaitFor "%TWAITARG%"
echo Starting the game...
"%TBIN%\larp.exe" run "%TGAME%\game_scarlett_master.exe" --execute > "%TLOG%" 2>&1

echo.
echo The game has closed.
call :waitwatch
if defined TPMON call :stoppm
echo Checking the files...
call :check %1
if defined TBAD (
    echo.
    echo Run %1 is NOT marked done. Log: logs\pr4297-run%1.log
    pause
    exit /b 0
)
>"%TROOT%\logs\pr4297-run%1.ok" echo ok
echo OK: run %1 is done.
echo.
pause
exit /b 0

:exeok
rem Errorlevel 0 when the bin copy's larp.exe is this run's build.
powershell -NoProfile -Command "$want = ((Get-Content -LiteralPath '%TBUILD%\%TSIDE%\larp.exe.sha256.txt' -Raw) -split 'SHA-256 ')[1].Substring(0,64); $got = (Get-FileHash -Algorithm SHA256 -LiteralPath '%TBIN%\larp.exe').Hash; Set-Content -LiteralPath '%TEXE%' -Value ('%TSIDE% ' + $got); if ($got -ne $want) { exit 1 }"
exit /b %errorlevel%

:waitwatch
rem The watcher writes its last line once the game is gone.
set /a "TWAIT=0"
:waitwatch_loop
if exist "%TMARKS%" findstr /b /c:"watchend" "%TMARKS%" >nul 2>&1 && exit /b 0
set /a "TWAIT+=1"
if %TWAIT% GEQ 20 exit /b 0
timeout /t 1 /nobreak >nul
goto waitwatch_loop

:check
rem %1 = run number, after :plan. Sets TBAD when a check fails.
set "TBAD="
if not exist "%TLOG%" (
    echo PROBLEM: run %1 has no log.
    set "TBAD=1"
    exit /b 0
)
if "%TSIDE%"=="main" (
    findstr /c:"commit 5cd3b85d551c" "%TLOG%" >nul
    if errorlevel 1 (
        echo PROBLEM: this was not the main build. Tell Claude what this window says.
        set "TBAD=1"
    )
)
if not "%TSIDE%"=="main" (
    findstr /c:"presents: on a queue of their own" "%TLOG%" >nul
    if errorlevel 1 (
        echo PROBLEM: the pull request's present queue did not turn on. Tell Claude what this window says.
        set "TBAD=1"
    )
)
if "%TSIDE%"=="resize" (
    findstr /c:"testsize done" "%TLOG%" >nul
    if errorlevel 1 (
        echo PROBLEM: the resize steps did not all run. Tell Claude what this window says.
        set "TBAD=1"
    )
)
findstr /c:"frame generation: feature made" "%TLOG%" >nul
if errorlevel 1 (
    echo PROBLEM: frame generation never turned on. Stop and tell Claude.
    set "TBAD=1"
)
set "TENDED="
if exist "%TMARKS%" findstr /b /c:"end," "%TMARKS%" >nul && set "TENDED=1"
if not defined TENDED (
    echo PROBLEM: the game closed before the test was done. Redo run %1 and wait for it to close by itself.
    set "TBAD=1"
)
if not defined TPMON exit /b 0
set "TPMROWS=0"
if exist "%TPMCSV%" for /f %%C in ('findstr /i /c:"larp.exe" "%TPMCSV%" 2^>nul ^| find /c /v ""') do set "TPMROWS=%%C"
if %TPMROWS% LSS 1000 (
    echo PROBLEM: PresentMon's file has %TPMROWS% pictures of the game. Tell Claude what this window says.
    set "TBAD=1"
) else (
    echo PresentMon recorded %TPMROWS% pictures.
)
exit /b 0

:stoppm
rem PresentMon 2.6.1 can miss that the game closed: it then keeps
rem recording and keeps its file open. Give it a few seconds to stop by
rem itself; else stop its recording session (that needs admin rights, so
rem Windows asks once more).
set /a "TWAIT=0"
:stoppm_self
call :pmup
if not defined TPMUP exit /b 0
set /a "TWAIT+=1"
if %TWAIT% LSS 6 (
    timeout /t 1 /nobreak >nul
    goto stoppm_self
)
echo.
echo PresentMon is still recording. It has to stop to save its file.
echo Press any key HERE, then click Yes on the Windows prompt.
pause >nul
powershell -NoProfile -Command "try { Start-Process -FilePath '%TPM%' -ArgumentList '--terminate_existing_session','--session_name','LarpPr4297' -Verb RunAs -WindowStyle Hidden -Wait -ErrorAction Stop; exit 0 } catch { exit 1 }"
if errorlevel 1 echo The Windows prompt was not accepted.
set /a "TWAIT=0"
:stoppm_after
call :pmup
if not defined TPMUP exit /b 0
set /a "TWAIT+=1"
if %TWAIT% LSS 15 (
    timeout /t 1 /nobreak >nul
    goto stoppm_after
)
echo.
echo PresentMon is still open. Close the PresentMon window that says
echo "Started recording." with its X, then press any key HERE.
pause >nul
set /a "TWAIT=0"
goto stoppm_after

:pmup
rem Sets TPMUP when a PresentMon of this test is still running.
set "TPMUP="
tasklist /fi "imagename eq %TPMNAME%" /nh 2>nul | find /i "PresentMon" >nul && set "TPMUP=1"
exit /b 0

:tryroot
rem %1 = a folder; taken if it is the first that has bin\larp.exe and
rem game-dir.txt and is not the normal Larp-1.3.0 folder.
if defined TROOT exit /b 0
if not exist "%~f1\bin\larp.exe" exit /b 0
if not exist "%~f1\game-dir.txt" exit /b 0
echo %~f1| findstr /i /c:"Larp-1.3.0" >nul && exit /b 0
set "TROOT=%~f1"
exit /b 0

:trybuild
rem %1 = a folder; taken if it holds the main, head and resize builds
rem (maybe one folder down, as some unzip tools make it).
if defined TBUILD exit /b 0
if exist "%~f1\main\larp.exe" if exist "%~f1\head\larp.exe" if exist "%~f1\resize\larp.exe" set "TBUILD=%~f1"
if defined TBUILD exit /b 0
if exist "%~f1\pr4297-exact-builds\main\larp.exe" if exist "%~f1\pr4297-exact-builds\head\larp.exe" if exist "%~f1\pr4297-exact-builds\resize\larp.exe" set "TBUILD=%~f1\pr4297-exact-builds"
exit /b 0

rem Nothing below this line is run by Windows' command prompt: it is the
rem watcher, which the start of this file writes out as pr4297-watch.ps1.
##PS-WATCHER
# Watches one run of the PR 4297 test: waits until frame generation is made
# in the game's world, waits -Settle seconds more, measures for -Measure
# seconds (or, with -WaitFor, until the log says that text, then 15 seconds
# more), then closes the game as Alt+F4 does. Every step is written to
# -Markers with the performance counter's value (PresentMon's QPCTime) and
# the UTC time (the log's), so the measured part can be cut out afterwards.
param(
    [string]$Log,
    [string]$Markers,
    [int]$Settle = 30,
    [int]$Measure = 90,
    [string]$Go = '',
    [string]$WaitFor = '',
    [int]$After = 15,
    [int]$Limit = 240
)
$ErrorActionPreference = 'SilentlyContinue'
# (An empty argument can get lost on the way from the command prompt: "none".)
if ($Go -eq 'none') { $Go = '' }
if ($WaitFor -eq 'none') { $WaitFor = '' }
Add-Type -Namespace LarpTest -Name Win -MemberDefinition '[DllImport("user32.dll")] public static extern bool PostMessageW(System.IntPtr hWnd, uint msg, System.IntPtr wParam, System.IntPtr lParam);'
$watch = [System.Diagnostics.Stopwatch]

function Mark([string]$what) {
    $line = '{0},{1},{2}' -f $what, $watch::GetTimestamp(), [DateTime]::UtcNow.ToString('o')
    Add-Content -LiteralPath $Markers -Value $line
}

function Game {
    Get-Process -Name larp -ErrorAction SilentlyContinue | Select-Object -First 1
}

$script:pos = 0
$script:tail = ''
function Seen([string]$text) {
    # Reads what the log gained since the last call and looks for $text.
    if (-not (Test-Path -LiteralPath $Log)) { return $false }
    try {
        $fs = [System.IO.File]::Open($Log, 'Open', 'Read', 'ReadWrite')
        try {
            if ($fs.Length -lt $script:pos) { $script:pos = 0 }
            [void]$fs.Seek($script:pos, 'Begin')
            $buffer = New-Object byte[] ($fs.Length - $script:pos)
            $read = $fs.Read($buffer, 0, $buffer.Length)
            $script:pos += $read
        } finally { $fs.Close() }
    } catch { return $false }
    $chunk = $script:tail + [System.Text.Encoding]::UTF8.GetString($buffer, 0, $read)
    $found = $chunk.Contains($text)
    if ($chunk.Length -gt 400) { $script:tail = $chunk.Substring($chunk.Length - 400) } else { $script:tail = $chunk }
    return $found
}

function Wait-Alive([double]$seconds) {
    # False if the game ended during the wait.
    $until = (Get-Date).AddSeconds($seconds)
    while ((Get-Date) -lt $until) {
        if (-not (Game)) { return $false }
        Start-Sleep -Milliseconds 250
    }
    return $true
}

function Finish([string]$why) {
    Mark $why
    Mark 'watchend'
    exit 0
}

Set-Content -LiteralPath $Markers -Value 'event,qpc,utc'
Add-Content -LiteralPath $Markers -Value ('freq,{0},' -f $watch::Frequency)
Mark 'watch'

# The game, started right after this.
$until = (Get-Date).AddSeconds(120)
while (-not (Game)) {
    if ((Get-Date) -gt $until) { Finish 'nogame' }
    Start-Sleep -Milliseconds 250
}
Mark 'game'

# Frame generation made: the world is shown (or about to be).
$text = 'frame generation: feature made'
while ($true) {
    if (Seen $text) { break }
    if (-not (Game)) { Finish 'gameexit-before-fg' }
    Start-Sleep -Milliseconds 500
}
Mark 'fg'
if (-not (Wait-Alive $Settle)) { Finish 'gameexit-early' }
Mark 'start'
if ($Go) {
    New-Item -ItemType File -Force -Path $Go | Out-Null
    Mark 'go'
}
if ($WaitFor) {
    $until = (Get-Date).AddSeconds($Limit)
    $seen = $false
    while ((Get-Date) -lt $until) {
        if (Seen $WaitFor) { $seen = $true; break }
        if (-not (Game)) { Finish 'gameexit-early' }
        Start-Sleep -Milliseconds 250
    }
    if ($seen) { Mark 'waited' } else { Mark 'waitfor-timeout' }
    if (-not (Wait-Alive $After)) { Finish 'gameexit-early' }
} else {
    if (-not (Wait-Alive $Measure)) { Finish 'gameexit-early' }
}
Mark 'end'

# Close as Alt+F4 does (the window's Close command), twice if needed, then
# end it.
for ($try = 1; $try -le 2; $try++) {
    if (-not (Game)) { break }
    foreach ($g in @(Get-Process -Name larp -ErrorAction SilentlyContinue)) {
        $hwnd = $g.MainWindowHandle
        if ($hwnd -ne [System.IntPtr]::Zero) {
            [void][LarpTest.Win]::PostMessageW($hwnd, 0x0112, [System.IntPtr]0xF060, [System.IntPtr]::Zero)
            Mark ('close' + $try)
        }
    }
    $until = (Get-Date).AddSeconds(30)
    while ((Game) -and ((Get-Date) -lt $until)) { Start-Sleep -Milliseconds 250 }
}
if (Game) {
    Get-Process -Name larp -ErrorAction SilentlyContinue | Stop-Process -Force
    Mark 'killed'
}
Finish 'gameexit'
