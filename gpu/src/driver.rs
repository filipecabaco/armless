//! The Vulkan driver a host puts into its guests' filesystem, so that programs there find the GPU.
//!
//! A guest's Vulkan loader opens the driver as a file, so it has to be in the guest; which of the
//! two builds depends on the guest's C library (`armless::vm::Board::guest_libc` tells).

use std::borrow::Cow;

include!(concat!(env!("OUT_DIR"), "/drivers.rs"));

/// The driver for guests with `libc` ("musl" or "gnu"), zstd-compressed, as
/// `armless::vm::Board::install_vulkan_driver` takes it: from the folder `ARMLESS_VULKAN` names (with
/// a release's `armless-vulkan-musl.so.zst` and `-gnu.so.zst`), or the one this was built with.
/// None if there is neither.
pub fn load(libc: &str) -> std::io::Result<Option<Cow<'static, [u8]>>> {
    if let Some(dir) = std::env::var_os("ARMLESS_VULKAN") {
        let file = std::path::Path::new(&dir).join(format!("armless-vulkan-{libc}.so.zst"));
        return match std::fs::read(&file) {
            Ok(b) => Ok(Some(b.into())),
            Err(e) => Err(std::io::Error::new(e.kind(), format!("{}: {e}", file.display()))),
        };
    }
    Ok(match libc {
        "musl" => MUSL,
        "gnu" => GNU,
        _ => None,
    }
    .map(Cow::Borrowed))
}
