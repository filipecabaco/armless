//! Embeds the Vulkan driver for guests (`armless_gpu::driver`), when `sh vulkan/guest/package.sh`
//! has made it. It is an arm64 Linux library, so cargo can't build it along with the host.

use std::path::Path;

fn main() {
    let dir = Path::new(&std::env::var("CARGO_MANIFEST_DIR").unwrap()).join("driver");
    println!("cargo::rerun-if-changed={}", dir.display());
    let embed = |libc: &str| {
        let file = dir.join(format!("armless-vulkan-{libc}.so.zst"));
        match file.is_file() {
            true => format!("Some(include_bytes!({file:?}))"),
            false => "None".to_string(),
        }
    };
    let code = format!(
        "const MUSL: Option<&[u8]> = {};\nconst GNU: Option<&[u8]> = {};\n",
        embed("musl"),
        embed("gnu")
    );
    let out = Path::new(&std::env::var("OUT_DIR").unwrap()).join("drivers.rs");
    std::fs::write(out, code).unwrap();
}
