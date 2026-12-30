@echo off
setlocal
set DIR=%~dp0
if "%DIR:~-1%"=="\" set DIR=%DIR:~0,-1%
set NSSM=

if exist "%DIR%nssm.exe" set NSSM=%DIR%nssm.exe
if exist "nssm.exe" set NSSM=nssm.exe
if "%NSSM%"=="" (
    echo ERROR: nssm.exe not found.
    echo Download from https://nssm.cc/download and put nssm.exe here or in PATH.
    exit /b 1
)

echo Installing TreeQLD service...
%NSSM% install TreeQLD "%DIR%treeqld.exe" "--db %DIR%data.db --http 127.0.0.1:8081"
%NSSM% set TreeQLD AppDirectory "%DIR%"
%NSSM% set TreeQLD DisplayName "TreeQL Database Server"
%NSSM% set TreeQLD Description "TreeQL database server (HTTP API + TCP)"
%NSSM% set TreeQLD Start SERVICE_AUTO_START
%NSSM% set TreeQLD AppStdout "%DIR%treeqld.log"
%NSSM% set TreeQLD AppStderr "%DIR%treeqld.err.log"
%NSSM% start TreeQLD

echo.
echo TreeQL installed and started.
echo Health: http://127.0.0.1:8081/health
echo Logs:   %DIR%treeqld.log, %DIR%treeqld.err.log