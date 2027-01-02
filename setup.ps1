# Builds MemManager from this folder, installs it, and removes everything the build needed.
#   powershell -ExecutionPolicy Bypass -File setup.ps1          install or update
#   powershell -ExecutionPolicy Bypass -File setup.ps1 -Keep    the same, but keep the build files
#
# The build uses windows\target\. It is deleted only after the new program has passed its
# self-test. If anything fails it stays, so a second try is quick. Rust is used if you have it. If
# not, a temporary copy is downloaded. Your settings are not touched.
# MemManager goes into Program Files and starts with every login, so Windows asks for permission.
param([switch]$Keep)
$ErrorActionPreference = 'Stop'
$ProgressPreference = 'SilentlyContinue' # the progress bar makes downloads many times slower

function Die($why) { Write-Host "`nNot installed: $why" -ForegroundColor Red; exit 1 }
function Step($what) { Write-Host "`n== $what" }
trap { Die $_ }

if ($env:OS -ne 'Windows_NT') { Die 'this script is for Windows. On Mac and Linux use: sh setup.sh' }
Set-Location -LiteralPath $PSScriptRoot
if (-not (Test-Path 'windows\Cargo.toml')) { Die 'run this from the MemManager source folder' }
# Everything this script downloads. Not in this folder: it may be on an exFAT drive, which can't
# store the 1970 dates that some downloaded libraries have.
$work = Join-Path $env:LOCALAPPDATA 'MemManager-setup'
New-Item -ItemType Directory -Force $work | Out-Null
[Net.ServicePointManager]::SecurityProtocol = [Net.ServicePointManager]::SecurityProtocol -bor [Net.SecurityProtocolType]::Tls12
$version = [regex]::Match((Get-Content windows\Cargo.toml -Raw), '(?m)^version = "(.+)"').Groups[1].Value
$exe = Join-Path $env:ProgramFiles 'MemManager\memmanager.exe'

# --- C++ compiler -------------------------------------------------------------------------
$vswhere = Join-Path ${env:ProgramFiles(x86)} 'Microsoft Visual Studio\Installer\vswhere.exe'
$part = if ($env:PROCESSOR_ARCHITECTURE -eq 'ARM64') { 'ARM64' } else { 'x86.x64' }
$vs = if (Test-Path $vswhere) { & $vswhere -latest -products * -requires "Microsoft.VisualStudio.Component.VC.Tools.$part" -property installationPath }
if (-not $vs) {
  Die ("Microsoft's C++ build tools are missing. Install them, then run this again:`n" +
    '  winget install Microsoft.VisualStudio.2022.BuildTools --override "--wait --passive --add Microsoft.VisualStudio.Workload.VCTools --includeRecommended"')
}

# --- Rust ---------------------------------------------------------------------------------
function NewEnough($cargo) {
  try { $v = & $cargo --version } catch { return $false }
  return ("$v" -match '^cargo (\d+\.\d+)') -and ([version]$Matches[1] -ge [version]'1.85')
}
$found = Get-Command cargo -ErrorAction SilentlyContinue
$cargo = if ($found) { $found.Source } else { Join-Path $env:USERPROFILE '.cargo\bin\cargo.exe' }
$env:CARGO_HOME = Join-Path $work 'cargo' # downloaded libraries; your own .cargo is not touched
if (NewEnough $cargo) {
  Step "Using your Rust ($(& $cargo --version))"
  $env:PATH = (Split-Path $cargo) + ';' + $env:PATH
} else {
  Step 'Downloading a temporary copy of Rust'
  $env:RUSTUP_HOME = Join-Path $work 'rustup'
  $env:RUSTUP_TOOLCHAIN = 'stable'
  $cargo = Join-Path $env:CARGO_HOME 'bin\cargo.exe'
  if (-not (NewEnough $cargo)) {
    $cpu = if ($env:PROCESSOR_ARCHITECTURE -eq 'ARM64') { 'aarch64' } else { 'x86_64' }
    $init = Join-Path $work 'rustup-init.exe'
    Invoke-WebRequest -UseBasicParsing "https://static.rust-lang.org/rustup/dist/$cpu-pc-windows-msvc/rustup-init.exe" -OutFile $init
    $env:RUSTUP_INIT_SKIP_PATH_CHECK = 'yes'
    & $init -y -q --no-modify-path --profile minimal --default-toolchain stable | Out-Null
    if ($LASTEXITCODE) { Die 'Rust could not be set up' }
  }
  $env:PATH = (Join-Path $env:CARGO_HOME 'bin') + ';' + $env:PATH
}

# --- Build and test -----------------------------------------------------------------------
Step "Building and testing version $version"
& $cargo test --manifest-path windows\Cargo.toml -p memmanager-core --locked --quiet
if ($LASTEXITCODE) { Die 'a test failed. An older version, if any, is unchanged' }
& $cargo build --manifest-path windows\Cargo.toml --release --locked --quiet
if ($LASTEXITCODE) { Die 'the build failed' }
$built = Join-Path $PSScriptRoot 'windows\target\release\memmanager.exe'
$run = Start-Process -FilePath $built -ArgumentList '--selftest=5' -PassThru -WindowStyle Hidden
$null = $run.Handle # without this the exit code is lost
if (-not $run.WaitForExit(60000)) { Stop-Process -InputObject $run -Force; Die 'the self-test did not finish. An older version, if any, is unchanged' }
if ($run.ExitCode) { Die 'the self-test failed. An older version, if any, is unchanged' }

# --- Install and clean up -----------------------------------------------------------------
# An administrator may not see this drive (network drives are per login), so hand over a copy.
$copy = Join-Path $work 'memmanager.exe'
Copy-Item -LiteralPath $built $copy -Force
Step 'Installing (Windows asks for permission)'
# The startup task is set up the first time. Later its presence or absence is your choice and stays.
$admin = @'
$ErrorActionPreference = 'Stop'
$dir = Split-Path $exe
$first = -not (Test-Path -LiteralPath $exe)
Get-Process memmanager -ErrorAction SilentlyContinue | Stop-Process -Force
Start-Sleep 1
New-Item -ItemType Directory -Force $dir | Out-Null
Copy-Item -LiteralPath $built $exe -Force
if ($first) { Start-Process -FilePath $exe -ArgumentList '--register-task' -Wait -WindowStyle Hidden }
schtasks.exe /Run /TN MemManager
$link = (New-Object -ComObject WScript.Shell).CreateShortcut((Join-Path ([Environment]::GetFolderPath('CommonPrograms')) 'MemManager.lnk'))
$link.TargetPath = $exe
if (-not (Test-Path -LiteralPath (Join-Path (Split-Path $link.FullName) 'MemManager\MemManager.lnk'))) { $link.Save() }
'@
$admin = "`$exe = '$($exe.Replace("'", "''"))'`n`$built = '$($copy.Replace("'", "''"))'`n$admin"
$code = [Convert]::ToBase64String([Text.Encoding]::Unicode.GetBytes($admin))
Start-Process powershell -Verb RunAs -Wait -WindowStyle Hidden -ArgumentList "-NoProfile -EncodedCommand $code"
if (-not (Test-Path -LiteralPath $exe) -or (Get-FileHash -LiteralPath $exe).Hash -ne (Get-FileHash -LiteralPath $built).Hash) { Die "the copy at $exe is not complete. Run this again to retry (it will be quick)" }

if ($Keep) {
  Step 'Keeping the build files'
} else {
  Step 'Removing the build files and downloads'
  $old = @($work, 'windows\target', '.setup') | Where-Object { Test-Path -LiteralPath $_ }
  $size = (Get-ChildItem -LiteralPath $old -Recurse -Force -File -ErrorAction SilentlyContinue | Measure-Object Length -Sum).Sum
  try {
    foreach ($o in $old) { Remove-Item -LiteralPath $o -Recurse -Force }
    Write-Host ('Freed {0:N0} MB' -f ($size / 1MB))
  } catch { Write-Host "Some build files are still in use. You can delete these yourself: $($old -join ', ')" }
}
if (Test-Path -LiteralPath .git -PathType Container) { git rev-parse HEAD | Set-Content -LiteralPath .git\setup-installed -Encoding Ascii }

Write-Host "`nMemManager $version is installed. It sits next to the clock and is in the Start menu."
exit 0
