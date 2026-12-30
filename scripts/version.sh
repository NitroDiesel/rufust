#!/usr/bin/env bash
# Keep every copy of the release version in step with Cargo.toml.
#
#   scripts/version.sh check        fail if any file disagrees (CI runs this)
#   scripts/version.sh bump X.Y.Z   rewrite the plain version strings
#
# `bump` leaves the changelog entries to you: Debian, RPM, AppStream, the
# "Changes in" section of docs/CAPABILITIES.md, and the baseline and release
# notes. `check` then names any that are still missing.
set -euo pipefail
script_dir=${0%/*}
[[ "$script_dir" != "$0" ]] || script_dir=.
cd "$script_dir/.."

current() {
  local line pattern='^version = "([0-9][0-9.]*)"$'
  while IFS= read -r line || [[ -n "$line" ]]; do
    if [[ ${line%$'\r'} =~ $pattern ]]; then
      echo "${BASH_REMATCH[1]}"
      return
    fi
  done < Cargo.toml
}

check() {
  local version
  version="$(current)"
  [ -n "$version" ] || { echo "no workspace version in Cargo.toml" >&2; exit 1; }
  # One awk process for every rule. The optional third column limits a
  # match to the first line that fits it (the newest changelog entry).
  awk -F '[|]' -v version="$version" '
    BEGIN { gsub(/[.]/, "[.]", version) }
    {
      file = $1
      pattern = $2
      gsub(/@V@/, version, pattern)
      found = 0
      while ((getline line < file) > 0) {
        if ($3 != "" && line !~ $3) continue
        found = (line ~ pattern)
        if (found || $3 != "") break
      }
      close(file)
      if (!found) {
        print file ": expected " pattern ($3 != "" ? " in newest entry" : "")
        failed = 1
      }
    }
    END { if (failed) exit 1 }
  ' >&2 <<'LIST' || return 1
apps/rufust/ui/appwindow.slint|app-version: "@V@"
.github/workflows/release.yml|PACKAGE_VERSION: @V@
packaging/arch/PKGBUILD|^pkgver=@V@
packaging/rpm/rufust.spec|^Version: +@V@
packaging/windows/rufust.iss|/DVersion=@V@
docs/BUILDING.md|/DVersion=@V@
docs/BUILDING.md|rufust\.AppImage @V@ 
packaging/rpm/rufust.spec|^\* .* - @V@-1
packaging/debian/changelog|^rufust \(@V@-1\)|^
packaging/metainfo/io.github.nitrodiesel.rufust.metainfo.xml|<release version="@V@"|<release version=
docs/CAPABILITIES.md|^## Changes in @V@
docs/PROJECT_CONTEXT.md|^## Current baseline: @V@
.github/workflows/release.yml|## What's new in @V@
LIST
  echo "version $version is consistent"
}

bump() {
  local new="$1" old
  [[ "$new" =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]] || { echo "usage: $0 bump X.Y.Z" >&2; exit 2; }
  old="$(current)"
  local o="${old//./\.}"
  sed -i "s/^version = \"$o\"/version = \"$new\"/" Cargo.toml
  sed -i "s/app-version: \"$o\"/app-version: \"$new\"/" apps/rufust/ui/appwindow.slint
  sed -i "s/PACKAGE_VERSION: $o/PACKAGE_VERSION: $new/" .github/workflows/release.yml
  sed -i "s/^pkgver=$o/pkgver=$new/" packaging/arch/PKGBUILD
  sed -i "s/^\(Version: *\)$o/\1$new/" packaging/rpm/rufust.spec
  sed -i "s|/DVersion=$o|/DVersion=$new|" packaging/windows/rufust.iss docs/BUILDING.md
  sed -i "s/rufust\.AppImage $o /rufust.AppImage $new /" docs/BUILDING.md
  cargo update --workspace --offline >/dev/null 2>&1 || cargo update --workspace
  echo "bumped $old -> $new; now write the changelog entries:"
  check || true
}

case "${1:-}" in
  check) check ;;
  bump) bump "${2:-}" ;;
  *) echo "usage: $0 check | bump X.Y.Z" >&2; exit 2 ;;
esac
