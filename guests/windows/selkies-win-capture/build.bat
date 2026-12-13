@echo off
rem SPDX-License-Identifier: Apache-2.0
rem Builds SelkiesWinCapture.exe with the C# compiler that ships with Windows (.NET Framework 4.x).
rem Usage: build.bat [--test]     --test also runs "SelkiesWinCapture.exe --self-test"
setlocal
set "CSC=C:\Windows\Microsoft.NET\Framework64\v4.0.30319\csc.exe"
if not exist "%CSC%" set "CSC=%WINDIR%\Microsoft.NET\Framework64\v4.0.30319\csc.exe"
if not exist "%CSC%" goto :nocsc

pushd "%~dp0"
"%CSC%" /nologo /langversion:5 /target:exe /optimize+ /unsafe+ /platform:x64 /warnaserror+ /out:SelkiesWinCapture.exe SelkiesWinCapture.cs
if errorlevel 1 goto :buildfail
echo Built %~dp0SelkiesWinCapture.exe

if /i "%~1"=="--test" goto :test
popd
exit /b 0

:test
SelkiesWinCapture.exe --self-test
if errorlevel 1 goto :testfail
popd
exit /b 0

:nocsc
echo ERROR: csc.exe not found. Enable .NET Framework 4.x (it ships with Windows 10/11).
exit /b 1

:buildfail
echo ERROR: compilation failed.
popd
exit /b 1

:testfail
echo ERROR: self-test failed.
popd
exit /b 1
