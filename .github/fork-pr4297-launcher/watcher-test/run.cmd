@echo off
setlocal EnableExtensions
rem Runs the launcher's watcher against a stand-in game, as the launcher
rem starts it: a plain measured run, then a run with the go file and a log
rem line to wait for.
set "HERE=%~dp0"
set "W=%RUNNER_TEMP%\wt"
if exist "%W%" rmdir /s /q "%W%"
mkdir "%W%\fake"
copy /Y "%SystemRoot%\System32\WindowsPowerShell\v1.0\powershell.exe" "%W%\fake\larp.exe" >nul
set "TWATCH=%W%\pr4297-watch.ps1"
powershell -NoProfile -Command "$t = [IO.File]::ReadAllText('%HERE%..\pr4297-test.bat'); $m = '#' + '#PS-WATCHER'; $i = $t.IndexOf($m); if ($i -lt 0) { exit 1 }; [IO.File]::WriteAllText('%TWATCH%', $t.Substring($i))"
if errorlevel 1 (echo watcher not found & exit /b 1)

echo === plain run
start "" /b powershell -NoProfile -ExecutionPolicy Bypass -File "%TWATCH%" -Log "%W%\run1.log" -Markers "%W%\run1-markers.csv" -Settle 2 -Measure 3 -Go "none" -WaitFor "none"
"%W%\fake\larp.exe" -NoProfile -ExecutionPolicy Bypass -File "%HERE%fake.ps1" > "%W%\run1.log" 2>&1
call :waitwatch "%W%\run1-markers.csv"
type "%W%\run1-markers.csv"
type "%W%\run1.log"
findstr /b /c:"end," "%W%\run1-markers.csv" >nul || (echo FAIL no end & exit /b 1)
findstr /b /c:"close1," "%W%\run1-markers.csv" >nul || (echo FAIL no close & exit /b 1)
findstr /b /c:"killed," "%W%\run1-markers.csv" >nul && (echo FAIL killed & exit /b 1)
findstr /c:"title exited with 0" "%W%\run1.log" >nul || (echo FAIL no clean end & exit /b 1)

echo === go file and wait-for run
start "" /b powershell -NoProfile -ExecutionPolicy Bypass -File "%TWATCH%" -Log "%W%\run5.log" -Markers "%W%\run5-markers.csv" -Settle 1 -Measure 90 -Go "%W%\go.txt" -WaitFor "testsize done" -After 2
"%W%\fake\larp.exe" -NoProfile -ExecutionPolicy Bypass -File "%HERE%fake.ps1" -Second "testsize done" -SecondAfter 8 > "%W%\run5.log" 2>&1
call :waitwatch "%W%\run5-markers.csv"
type "%W%\run5-markers.csv"
findstr /b /c:"go," "%W%\run5-markers.csv" >nul || (echo FAIL no go & exit /b 1)
findstr /b /c:"waited," "%W%\run5-markers.csv" >nul || (echo FAIL no waited & exit /b 1)
findstr /b /c:"end," "%W%\run5-markers.csv" >nul || (echo FAIL no end & exit /b 1)
if not exist "%W%\go.txt" (echo FAIL no go file & exit /b 1)

echo === checksum line
mkdir "%W%\b\head"
copy /Y "%W%\fake\larp.exe" "%W%\b\head\larp.exe" >nul
for /f "usebackq delims=" %%H in (`powershell -NoProfile -Command "(Get-FileHash -Algorithm SHA256 -LiteralPath '%W%\b\head\larp.exe').Hash"`) do set "H=%%H"
> "%W%\b\head\larp.exe.sha256.txt" echo head b8d28941d8caf0f70e4309b3ab55cc298df5d773: larp.exe SHA-256 %H%, 1 bytes
>> "%W%\b\head\larp.exe.sha256.txt" echo shader-replace: 3 files
set "TBUILD=%W%\b"
set "TSIDE=head"
set "TEXE=%W%\exe.txt"
mkdir "%W%\bin"
copy /Y "%TBUILD%\%TSIDE%\larp.exe" "%W%\bin\larp.exe" >nul
powershell -NoProfile -Command "$want = ((Get-Content -LiteralPath '%TBUILD%\%TSIDE%\larp.exe.sha256.txt' -Raw) -split 'SHA-256 ')[1].Substring(0,64); $got = (Get-FileHash -Algorithm SHA256 -LiteralPath '%W%\bin\larp.exe').Hash; Set-Content -LiteralPath '%TEXE%' -Value ('%TSIDE% ' + $got); if ($got -ne $want) { exit 1 }"
if errorlevel 1 (echo FAIL checksum & exit /b 1)
type "%TEXE%"
echo ALL PASS
exit /b 0

:waitwatch
set /a "N=0"
:ww
if exist "%~1" findstr /b /c:"watchend" "%~1" >nul 2>&1 && exit /b 0
set /a "N+=1"
if %N% GEQ 40 (echo FAIL watcher did not end & exit /b 0)
timeout /t 1 /nobreak >nul
goto ww
