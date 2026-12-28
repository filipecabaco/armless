#!/bin/sh
# Builds the driver for musl and glibc guests, as the hosts and a release need it:
#
#   sh vulkan/guest/package.sh [OUT]
#
#   armless-vulkan-musl.so.zst, -gnu.so.zst   what a host puts into its guests: armless.js fetches
#                                             it from beside armless.wasm, and a native build
#                                             embeds the one in gpu/driver, where OUT is by default
#   armless-vulkan-musl.tar.gz, -gnu.tar.gz   to unpack into the root of a guest whose files armless
#                                             doesn't serve: the driver, the file that names it to
#                                             the Vulkan loader, and the licenses
#   armless-vulkan-licenses.txt               of the crates compiled into the driver
#
# Needs jq, zstd and what build.sh does, with both Rust targets.
set -eu
here=$(cd "$(dirname "$0")" && pwd)
out=${1:-$here/../../gpu/driver}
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
  zstd -q -19 -f "$root/usr/lib/libvulkan_armless.so" -o "$out/armless-vulkan-$libc.so.zst"
  tar -C "$root" -czf "$out/armless-vulkan-$libc.tar.gz" usr
done
# (The two are built of the same crates)
cp "$work/musl/usr/share/licenses/armless-vulkan/THIRD-PARTY" "$out/armless-vulkan-licenses.txt"
ls -l "$out"
