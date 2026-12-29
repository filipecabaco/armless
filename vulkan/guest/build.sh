#!/bin/sh
# Builds the driver for an arm64 Linux guest, and puts it into a guest's root folder:
#
#   sh vulkan/guest/build.sh path/to/root [musl|gnu [PROGRAM]]
#
# PROGRAM is a package of this workspace to build along with it, for the guest's /usr/bin.
#
# Needs Zig, for its C compiler as the linker, and `rustup target add aarch64-unknown-linux-musl`
# (or -gnu). The guest needs a Vulkan loader too: Alpine's vulkan-loader, Debian's libvulkan1.
set -eu
root=${1:?where the guest\'s root folder is}
libc=${2:-musl}
program=${3:-}
target=aarch64-unknown-linux-$libc
here=$(cd "$(dirname "$0")" && pwd)

linker=$(mktemp)
trap 'rm -f "$linker"' EXIT
cat > "$linker" <<EOF
#!/bin/bash
# Zig knows neither the erratum's flag nor libgcc, and links musl statically unless told
args=(-dynamic)
for a in "\$@"; do
  case "\$a" in
    # A build script, on a computer that is itself an arm64 musl Linux: not for the guest
    -static|-static-pie) exec cc "\$@" ;;
    *fix-cortex-a53*) ;;
    -lgcc_s) args+=(-lunwind) ;;
    *) args+=("\$a") ;;
  esac
done
exec ${ZIG:-zig} cc -target aarch64-linux-$libc "\${args[@]}"
EOF
chmod +x "$linker"

var=CARGO_TARGET_AARCH64_UNKNOWN_LINUX_$(echo "$libc" | tr a-z A-Z)_LINKER
flags=
[ "$libc" = musl ] && flags="-C target-feature=-crt-static -C link-self-contained=no"
cd "$here/../.."
# (A shader the driver fails on is an error to the program, and not its end: panics unwind)
env "$var=$linker" RUSTFLAGS="$flags" CARGO_PROFILE_RELEASE_PANIC=unwind cargo build --release -p armless-vulkan ${program:+-p "$program"} --target "$target"

mkdir -p "$root/usr/lib" "$root/usr/share/vulkan/icd.d"
cp "build/$target/release/libvulkan_armless.so" "$root/usr/lib/"
cp "$here/armless.json" "$root/usr/share/vulkan/icd.d/"
if [ -n "$program" ]; then
  mkdir -p "$root/usr/bin"
  cp "build/$target/release/$program" "$root/usr/bin/"
fi
echo "the driver is in $root/usr/lib/libvulkan_armless.so"
