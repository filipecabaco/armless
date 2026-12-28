# Hardware virtualization

On a computer with an arm64 CPU, armless can run a guest on the CPU itself instead of emulating it. Computation then runs [about 20 times faster](speed.md#native-and-browser) or more. The devices, the
network and the snapshots stay armless's own.

| host | uses |
|---|---|
| macOS on Apple silicon | Hypervisor.framework |
| Linux arm64 with `/dev/kvm` | KVM |

It needs a guest with a kernel: [user mode](user-mode.md) always emulates. Where the host can't do it, armless says why and uses the JIT or the interpreter, whichever `ARMLESS_JIT` says.

## Turn it on

```sh
cargo build --release --features hypervisor --bin armless-run
ARMLESS_HV=1 build/release/armless-run --kernel Image --initrd initrd.cpio --smp 4
```

In your own program, build `armless` with the `hypervisor` feature. `runner::new_vm` reads `ARMLESS_HV`, or call `enable_hypervisor()` on each CPU.

### On macOS

The binary must be signed with the hypervisor entitlement. An ad-hoc signature is enough:

```sh
cat > hv.entitlements <<'EOF'
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict><key>com.apple.security.hypervisor</key><true/></dict></plist>
EOF
codesign -s - -f --entitlements hv.entitlements build/release/armless-run
```

Sign it again after every build.

### On Linux

The process needs read and write access to `/dev/kvm`. Containers usually don't have it.

## What it gains

A shell loop of 300,000 steps and `md5sum` of 64 MiB, in an Alpine guest:

<!-- chart: ; Less is better. -->

| | the JIT | on the hardware | |
|---|---|---|---|
| macOS (M5 Pro), loop | 7.42 s | 0.22 s | 34× |
| macOS, `md5sum` | 0.66 s | 0.11 s | 6× |
| Linux in a VM on that Mac, loop | 8.19 s | 0.22 s | 37× |
| Linux in a VM on that Mac, `md5sum` | 0.68 s | 0.13 s | 5× |

On macOS the kernel reached `/init` in 0.08 s, against 0.61 s with the JIT. Device access is the slow part, because each one leaves the guest. Inside another VM it is slower still.

## Snapshots

A snapshot made on the hardware usually goes on in the JIT or in a page. To resume one on the hardware, two things must match:

- **The timer.** Linux reads the speed of its timer once, at boot. The JIT can imitate any speed, and hardware has only its own (24 MHz on Apple silicon). So make the snapshot on the hardware if you want to resume it there. If the speeds
  differ, armless says so and uses the JIT.
- **The CPU's features.** armless shows a guest its own set of features and hides the rest, such as pointer authentication, so that a snapshot works in both. KVM can't hide them all. If the guest saw some armless doesn't have, its snapshot restores only on hardware,
  and a host without it stops and says why. Snapshots made on a Mac are not affected.

A restored guest's wall clock starts at the moment of the snapshot.

## Inside

`src/cpu/hw.rs` is what the two backends share. It moves registers between armless's CPU and the real one, serves device accesses, and answers the calls that start and stop CPUs. The interpreter runs the few device accesses the hardware can't describe.
`src/cpu/hv.rs` is for macOS and `src/cpu/kvm.rs` for Linux.

**Interrupts.** With Hypervisor.framework armless keeps its own GICv2. KVM on recent hosts has no GICv2, so armless drives each CPU's interrupt line itself. Under some hypervisors, Apple's among them, that line never reaches the guest. So before a boot
armless runs a guest of a few instructions to find out, and if it fails it uses KVM's own GICv3.

**The counter.** The guest's counter goes on from where armless's was, by the same offset for every CPU. The timer's speed and any foreign CPU features are kept in the snapshot (format versions 3 and 4), and only when they differ from the defaults.

**Features.** `hw::MASKED_ID_REGS` lists the registers armless shows in place of the host's. The cache registers stay the host's, because they say what maintenance the hardware needs. Hypervisor.framework can't set ID_AA64ISAR2_EL1 before macOS 27.

## Not yet

- Saving a machine that uses KVM's GICv3: its state is in the host's kernel, so `StateSaver::new` refuses.
- Hypervisor.framework's own GICv3 (macOS 15 and later).
- Bare-metal guests that use exclusives with the MMU off. They spin, because real hardware doesn't promise exclusives there.
