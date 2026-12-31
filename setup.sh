#!/bin/sh
# Builds MemManager from this folder, installs it, and removes everything the build needed.
#   sh setup.sh          install or update
#   sh setup.sh --keep   the same, but keep the build files (faster next time)
#
# This is the Mac version. On Windows use setup.ps1. Xcode 15 or later is needed.
# The build uses macos/.build/ and macos/build/. They are deleted only after the new app has
# passed its self-test. If anything fails they stay, so a second try is quick.
# Your settings are kept elsewhere and are not touched.
set -eu

keep=
case ${1-} in
  '') ;;
  --keep) keep=1 ;;
  -h | --help) sed -n '2,/^set /{/^set /!s/^# \{0,1\}//p;}' "$0"; exit 0 ;;
  *) echo "Unknown option: $1 (try --help)" >&2; exit 2 ;;
esac

die() { printf '\nNot installed: %s\n' "$1" >&2; exit 1; }
step() { printf '\n== %s\n' "$1"; }

cd "$(dirname "$0")"
root=$(pwd -P)
[ -f macos/Package.swift ] || die "run this from the MemManager source folder"
work=$root/.setup # everything this script downloads
[ "$(uname -s)" = Darwin ] || die "this script is for Mac. On Windows use setup.ps1. There is no Linux version"
xcodebuild -version >/dev/null 2>&1 || die "Xcode is missing. Install it from the App Store, open it once, then run: sudo xcode-select -s /Applications/Xcode.app"
version=$(sed -n 's/^version = "\(.*\)"$/\1/p' windows/Cargo.toml | head -n 1)
[ -d macos/build ] && had_build=1 || had_build=

step "Building and testing version $version"
(cd macos && swift test --quiet) || die "a test failed. An older version, if any, is unchanged"
VERSION=$version macos/scripts/bundle.sh release || die "the build failed"
new=macos/build/MemManager.app
"$new/Contents/MacOS/MemManager" --selftest=5 >/dev/null || die "the self-test failed. An older version, if any, is unchanged"

step "Installing"
app=$HOME/Applications/MemManager.app
[ -w /Applications/MemManager.app ] && app=/Applications/MemManager.app
mkdir -p "$HOME/Applications"
rm -rf "$app.new"
cp -R "$new" "$app.new"
codesign --verify --deep --strict "$app.new" || die "the copy is not complete. An older version, if any, is unchanged"
pkill -x MemManager && running=1 && sleep 1 || running=
rm -rf "$app"
mv "$app.new" "$app"
[ -z "$running" ] || open "$app"

if [ -n "$keep" ]; then
  step "Keeping the build files"
else
  step "Removing the build files and downloads"
  set -- "$work" macos/.build
  [ -n "$had_build" ] || set -- "$@" macos/build
  size=$(du -shc "$@" 2>/dev/null | tail -n 1 | cut -f1)
  rm -rf "$@"
  echo "Freed $size"
fi
{ git rev-parse HEAD >.git/setup-installed; } 2>/dev/null || :

printf '\nMemManager %s is installed. Open it from your applications. It sits in the menu bar.\n' "$version"
