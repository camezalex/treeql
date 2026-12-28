@echo off
setlocal
set DIR=%~dp0
set NSSM=

if exist "%DIR%nssm.exe" set NSSM=%DIR%nssm.exe
if exist "nssm.exe" set NSSM=nssm.exe

if "%NSSM%"=="" (
    echo ERROR: nssm.exe not found.
    exit /b 1
)

%NSSM% stop TreeQLD
%NSSM% remove TreeQLD confirm
echo TreeQLD service removed.