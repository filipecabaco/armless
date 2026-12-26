#!/bin/sh
# Linux on an arm64 host, two ways: with the native JIT (Cranelift's arm64 code), and with the
# guest's own instructions on the host's cores (KVM, Hypervisor.framework). Its output must match
# what qemu-aarch64 gave where the guest was built, so this needs neither QEMU nor a compiler.
#
#   tests/linux/native.sh OUT_DIR jit|hv
#
# OUT_DIR holds what userspace.sh and smp.sh leave there: Image, rootfs.cpio and ref.txt, smp.cpio
# and smp-ref.txt. `hv` where the host has no virtualization to give is an error: ask first, with
# `native.sh OUT_DIR probe` (it says so, and exits 3).
set -eu
here=$(cd "$(dirname "$0")" && pwd)
out=$(cd "$1" && pwd)
mode=$2
cd "$here/../.."
cargo build --release -q --features hypervisor --bin armless-run
run=build/release/armless-run
if [ "$(uname)" = Darwin ]; then
    # Hypervisor.framework answers only a program signed for it
    cat > "$out/hypervisor.plist" <<'EOF'
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict><key>com.apple.security.hypervisor</key><true/></dict></plist>
EOF
    codesign -s - -f --entitlements "$out/hypervisor.plist" "$run" 2> /dev/null
fi

case $mode in
    jit) export ARMLESS_JIT=native ;;
    hv | probe) export ARMLESS_HV=1 ;;
    *) echo "jit, hv or probe" >&2; exit 2 ;;
esac

# boot CPUS INITRD: Linux until it powers off, in $out/$mode.log
boot() {
    "$run" --smp "$1" -m 512 --kernel "$out/Image" --initrd "$2" \
        --append "console=ttyS0 rdinit=/init quiet" --timeout "${3:-600}" --stats > "$out/$mode.log" 2>&1
}
# matches FROM TO REF: what was printed between these lines is REF
matches() {
    sed -n "/^== $1 ==/,/^$2/p" "$out/$mode.log" \
        | grep -v -e '^== ' -e "^$2" -e '^dc' -e '^smp:' | tr -d '\r' > "$out/$mode-dut.txt"
    diff -u "$out/$3" "$out/$mode-dut.txt"
}
# That it ran the way it was asked to, and not in the interpreter
ran() {
    if [ "$mode" = hv ]; then
        ! grep "not running in hardware" "$out/$mode.log"
    else
        grep -Eq "\([1-9][0-9]* natively, 0 failed" "$out/$mode.log"
    fi || { grep "^armless" "$out/$mode.log"; echo "not run as $mode"; return 1; }
}

if [ "$mode" = probe ]; then
    boot 1 "$out/rootfs.cpio" 5 || true
    if grep "not running in hardware" "$out/$mode.log"; then exit 3; fi
    exit 0
fi
boot 1 "$out/rootfs.cpio" || { cat "$out/$mode.log"; exit 1; }
ran
matches userspace ARMLESS-USERSPACE-OK ref.txt
for n in 2 4; do
    boot "$n" "$out/smp.cpio" || { cat "$out/$mode.log"; exit 1; }
    ran
    matches smp ARMLESS-SMP-DONE smp-ref.txt
done
grep "^armless-run" "$out/$mode.log" || true
echo "Linux on this host's $mode, with 1, 2 and 4 CPUs: identical to qemu-aarch64"
