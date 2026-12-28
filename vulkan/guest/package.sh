#!/bin/sh
# Packs the driver for a release, one archive for each libc, to unpack into a guest's root folder:
#
#   sh vulkan/guest/package.sh OUT      # OUT/armless-vulkan-musl.tar.gz, OUT/armless-vulkan-gnu.tar.gz
#
# Each has the driver, the file that names it to the Vulkan loader, and the licenses of armless and
# of the crates compiled into it. Needs jq and what build.sh does, with both Rust targets.
set -eu
out=${1:?where the archives go}
here=$(cd "$(dirname "$0")" && pwd)
mkdir -p "$out"
out=$(cd "$out" && pwd)
cd "$here/../.."
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT

for libc in musl gnu; do
  root=$work/$libc
  licenses=$root/usr/share/licenses/armless-vulkan
  sh "$here/build.sh" "$root" "$libc"
  mkdir -p "$licenses"
  cp LICENSE "$licenses/LICENSE"
  target=aarch64-unknown-linux-$libc
  cargo tree -p armless-vulkan -e normal,no-proc-macro --target "$target" --prefix none --format '{p}' |
    sed 's/ (.*//; s/ v/ /' | sort -u > "$work/crates"
  cargo metadata --format-version 1 --filter-platform "$target" |
    jq -r '.packages[] | select(.source) | [.name, .version, (.license // "see its files"), .manifest_path, (.repository // "")] | @tsv' > "$work/all"
  tab=$(printf '\t')
  while IFS="$tab" read -r name version license manifest repository; do
    grep -qx "$name $version" "$work/crates" || continue
    printf '==== %s %s: %s\n%s\n\n' "$name" "$version" "$license" "$repository"
    for f in "$(dirname "$manifest")"/LICENSE* "$(dirname "$manifest")"/COPYING* "$(dirname "$manifest")"/NOTICE*; do
      if [ -f "$f" ]; then cat "$f"; echo; fi
    done
  done < "$work/all" > "$licenses/THIRD-PARTY"
  tar -C "$root" -czf "$out/armless-vulkan-$libc.tar.gz" usr
done
ls -l "$out"
