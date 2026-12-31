#!/bin/sh
# Upgrades MemManager to the newest version, then removes everything the build needed.
#   sh upgrade.sh            upgrade, if there is something new
#   sh upgrade.sh --check    only say whether there is something new
# Other options go to setup.sh, which builds, tests and installs the new version. The old one
# stays in place until the new one has passed its test.
set -eu

die() { printf '\nNot upgraded: %s\n' "$1" >&2; exit 1; }

main() { # a function, so that replacing this file halfway does no harm
  check=
  case ${1-} in
    --check) check=1 ;;
    -h | --help) sed -n '2,7s/^# \{0,1\}//p' "$0"; exit 0 ;;
  esac
  cd "$(dirname "$0")"
  command -v git >/dev/null || die "git is missing"
  [ -e .git ] || die "this folder was not made with git clone, so it cannot fetch a newer version"
  git rev-parse -q --verify '@{u}' >/dev/null 2>&1 || die "this branch follows none on GitHub. Switch to the main one first"
  git fetch --quiet || die "GitHub could not be reached"

  new=$(git rev-list --count 'HEAD..@{u}')
  marker=$(git rev-parse --git-path setup-installed)
  if [ "$new" = 0 ] && [ "$(cat "$marker" 2>/dev/null)" = "$(git rev-parse HEAD)" ]; then
    echo "MemManager is up to date."
    exit 0
  fi
  if [ -n "$check" ]; then
    if [ "$new" = 0 ]; then echo "The version in this folder is not installed yet. Run: sh upgrade.sh"
    else echo "New changes: $new. To install them, run: sh upgrade.sh"; fi
    exit 0
  fi
  if [ "$new" != 0 ]; then
    [ -z "$(git status --porcelain --untracked-files=no)" ] || die "you have changed files in this folder. Commit or undo that first"
    git merge --quiet --ff-only '@{u}' || die "this folder has commits of its own that GitHub does not have"
  fi
  exec sh setup.sh "$@"
}
main "$@"
