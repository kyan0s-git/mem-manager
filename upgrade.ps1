# Upgrades MemManager to the newest version, then removes everything the build needed.
#   powershell -ExecutionPolicy Bypass -File upgrade.ps1           upgrade, if there is something new
#   powershell -ExecutionPolicy Bypass -File upgrade.ps1 -Check    only say whether there is something new
# Other options go to setup.ps1, which builds, tests and installs the new version. The old one
# stays in place until the new one has passed its test.
param([switch]$Check, [switch]$Keep)
$ErrorActionPreference = 'Stop'

function Die($why) { Write-Host "`nNot upgraded: $why" -ForegroundColor Red; exit 1 }
trap { Die $_ }

Set-Location -LiteralPath $PSScriptRoot
if (-not (Get-Command git -ErrorAction SilentlyContinue)) { Die 'git is missing. Install it with: winget install Git.Git' }
if (-not (Test-Path -LiteralPath .git)) { Die 'this folder was not made with git clone, so it cannot fetch a newer version' }
if (-not (git for-each-ref --format='%(upstream)' "$(git symbolic-ref -q HEAD)")) { Die 'this branch follows none on GitHub. Switch to the main one first' }
git fetch --quiet
if ($LASTEXITCODE) { Die 'GitHub could not be reached' }

$new = [int](git rev-list --count 'HEAD..@{u}')
$marker = git rev-parse --git-path setup-installed
$installed = if (Test-Path -LiteralPath $marker) { "$(Get-Content -LiteralPath $marker)".Trim() }
if ($new -eq 0 -and $installed -eq (git rev-parse HEAD)) { Write-Host 'MemManager is up to date.'; exit 0 }
if ($Check) {
  if ($new -eq 0) { Write-Host 'The version in this folder is not installed yet. Run upgrade.ps1 to install it.' }
  else { Write-Host "New changes: $new. Run upgrade.ps1 to install them." }
  exit 0
}
if ($new -ne 0) {
  if (git status --porcelain --untracked-files=no) { Die 'you have changed files in this folder. Commit or undo that first' }
  git merge --quiet --ff-only '@{u}'
  if ($LASTEXITCODE) { Die 'this folder has commits of its own that GitHub does not have' }
}
$options = @{}
if ($Keep) { $options.Keep = $true }
& (Join-Path $PSScriptRoot 'setup.ps1') @options
exit $LASTEXITCODE
