#!/bin/sh
# Build armless.wasm: the machine plus the C zstd decoder (for .zst
# snapshots and 9p blobs), and user mode (programs with no guest kernel).
# Output: build/armless.wasm
#
# The module is the cdylib of the armless-user crate (user/), which depends on
# armless: armless's exports (armless_*) come with it, next to user mode's
# (armless_user_*).
#
# Uses the wasm32-unknown-unknown std from rustup if installed; otherwise set
# BUILD_STD=1 to build std from source (needs the rust-src component).
#
# SMP=1 builds the threaded variant instead, ../build/armless-smp.wasm: shared
# imported memory and atomics, for several vCPUs in Web Workers. That always
# builds std from source (with atomics), so it needs the rust-src component.
# It is built from armless alone: user mode runs on one CPU.
set -eu
here=$(cd "$(dirname "$0")" && pwd)
root="$here"
mkdir -p "$root/build"

if [ "${SMP:-0}" = 1 ]; then
    name=armless-smp
    cflags="-matomics -mbulk-memory"
else
    name=armless
    cflags=""
fi

clang -c -Wall --target=wasm32 -O3 -nostdlib -fvisibility=hidden $cflags \
    -ffunction-sections -fdata-sections -DZSTDLIB_VISIBILITY="" \
    -o "$root/build/$name-zstd.o" "$root/lib/zstd/zstddeclib.c"

# 1 MiB of stack, and below it the 192 KiB that src/heap.rs keeps for the CPUs (LOW)
stack="-zstack-size=1245184"

cd "$here"
if [ "${SMP:-0}" = 1 ]; then
    # Separate target dir: std is rebuilt with different features.
    export CARGO_TARGET_DIR="$root/build/smp-target"
    export RUSTC_BOOTSTRAP=1
    export RUSTFLAGS="-C target-feature=+atomics,+bulk-memory,+mutable-globals"
    cargo rustc --release --lib --crate-type cdylib --target wasm32-unknown-unknown -Z build-std=std,panic_abort -- \
        -C link-args="--import-table --shared-memory --import-memory --max-memory=4294967296" \
        -C link-args="--export=__stack_pointer --export=__wasm_init_tls --export=__tls_size --export=__tls_align" \
        -C link-args="$stack $root/build/$name-zstd.o"
    cp "$CARGO_TARGET_DIR/wasm32-unknown-unknown/release/armless.wasm" "$root/build/$name.wasm"
else
    extra=""
    if [ "${BUILD_STD:-0}" = 1 ]; then
        export RUSTC_BOOTSTRAP=1
        extra="-Z build-std=std,panic_abort"
    fi
    cargo rustc --release -p armless-user --lib --crate-type cdylib --target wasm32-unknown-unknown $extra -- \
        -C target-feature=+bulk-memory \
        -C link-args="--import-table" \
        -C link-args="$stack $root/build/$name-zstd.o"
    cp "$root/build/wasm32-unknown-unknown/release/armless_user.wasm" "$root/build/$name.wasm"
fi
ls -l "$root/build/$name.wasm"
