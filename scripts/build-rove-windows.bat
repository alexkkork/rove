@echo off
rem Builds the Rove desktop installer (Rove_..._x64-setup.exe) on this PC.
rem Double-click it, or run it from a terminal. The first run installs the
rem build tools it needs (with winget) and then asks you to run it again.
rem It downloads the engine GitHub already built, so only the app is built
rem here (about 5-10 minutes); "build-rove-windows.bat full" builds both.
setlocal EnableExtensions
title Build Rove for Windows
cd /d "%~dp0"

echo.
echo  Rove: build the Windows installer
echo  ==================================
echo.

set "MISSING="
where git >nul 2>nul || (set "MISSING=1" & set "NEED_GIT=1")
where rustup >nul 2>nul || (set "MISSING=1" & set "NEED_RUST=1")
where node >nul 2>nul || (set "MISSING=1" & set "NEED_NODE=1")
where cmake >nul 2>nul || (set "MISSING=1" & set "NEED_CMAKE=1")
set "VSWHERE=%ProgramFiles(x86)%\Microsoft Visual Studio\Installer\vswhere.exe"
set "HAVE_VC="
if exist "%VSWHERE%" for /f "usebackq delims=" %%i in (`"%VSWHERE%" -products * -requires Microsoft.VisualStudio.Component.VC.Tools.x86.x64 -property installationPath`) do set "HAVE_VC=1"
if not defined HAVE_VC (set "MISSING=1" & set "NEED_VC=1")

if defined MISSING (
  where winget >nul 2>nul || (
    echo  Some build tools are missing and winget isn't available to install them.
    echo  Install these, then run this file again:
    echo    Git, Rustup, Node.js LTS, CMake, and Visual Studio 2022 Build Tools
    echo    with "Desktop development with C++".
    goto end
  )
  echo  Installing the missing build tools. This can take 15-40 minutes
  echo  ^(the C++ build tools are a few GB^). Accept any Windows prompts.
  echo.
  if defined NEED_GIT   winget install -e --id Git.Git --accept-package-agreements --accept-source-agreements
  if defined NEED_RUST  winget install -e --id Rustlang.Rustup --accept-package-agreements --accept-source-agreements
  if defined NEED_NODE  winget install -e --id OpenJS.NodeJS.LTS --accept-package-agreements --accept-source-agreements
  if defined NEED_CMAKE winget install -e --id Kitware.CMake --accept-package-agreements --accept-source-agreements
  if defined NEED_VC    winget install -e --id Microsoft.VisualStudio.2022.BuildTools --accept-package-agreements --accept-source-agreements --override "--quiet --wait --norestart --add Microsoft.VisualStudio.Workload.VCTools --includeRecommended"
  echo.
  echo  Done installing. Close this window and run build-rove-windows.bat again
  echo  ^(Windows only sees the new tools in a new window^).
  goto end
)

echo  [1/4] Getting the newest Rove source...
if exist rove\.git (
  git -C rove pull --ff-only || goto fail
) else (
  git clone --depth 1 https://github.com/alexkkork/rove.git rove || goto fail
)
cd rove

rem .cargo\config.toml points CMake at a Mac path; use this PC's.
set "CMAKE=cmake"

echo  [2/4] Rust toolchain...
rustup toolchain install 1.92.0 --profile minimal || goto fail

if not exist desktop\src-tauri\binaries mkdir desktop\src-tauri\binaries
set "WORKER=desktop\src-tauri\binaries\rove-session-worker-x86_64-pc-windows-msvc.exe"
rem The engine GitHub already built for the latest release: downloading it
rem skips the slow part. Run with "full" (build-rove-windows.bat full) to
rem build the engine from this source instead.
if /i not "%~1"=="full" (
  echo  [3/4] Downloading the prebuilt Rove engine from the latest release...
  curl -fL --retry 3 -o "%WORKER%" https://github.com/alexkkork/rove/releases/latest/download/rove-session-worker-windows-x64.exe && goto worker_ready
  echo  No prebuilt engine there; building it instead.
)
echo  [3/4] Building the Rove engine (the slow part, 10-30 minutes the first time)...
cargo +1.92.0 build --locked --release --features embedded-worker --manifest-path terminal\Cargo.toml || goto fail
copy /y terminal\target\release\rove-terminal.exe "%WORKER%" >nul || goto fail
:worker_ready

echo  [4/4] Building the app and its installer (5-10 minutes)...
cd desktop
call npm ci || goto fail
call npx tauri build --bundles nsis || goto fail

echo.
echo  Done. The installer is in:
echo    %cd%\src-tauri\target\release\bundle\nsis
explorer "src-tauri\target\release\bundle\nsis"
goto end

:fail
echo.
echo  The build stopped with an error (shown above). Send a screenshot of it.

:end
echo.
pause
