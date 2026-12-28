//! SPIR-V to WGSL that browsers accept.
//!
//! A pipeline's constants are put in first (`spec`), then what WGSL cannot say is said otherwise
//! (`words`, `infinite`), naga reads the result, and branches the constants rule out are dropped
//! (`fold`) and built-in values given as arguments (`inputs`).

mod fold;
mod infinite;
mod inputs;
mod spec;
mod words;

use std::collections::HashMap;

use naga::valid::{Capabilities, GlobalUse, ValidationFlags, Validator};
use naga::{back, front, AddressSpace, StorageAccess};

/// The bind group push constants take: a storage buffer at its binding 0.
pub const PUSH: u32 = 3;

pub struct Shader {
    pub wgsl: String,
    /// The entry point's name in it
    pub entry: String,
    /// The (group, binding)s it uses, and those of them it writes
    pub uses: Vec<(u32, u32)>,
    pub writes: Vec<(u32, u32)>,
    /// Whether it reads push constants
    pub push: bool,
}

/// The entry point `entry` of a module, with its specialization constants as `given` (by id).
pub fn translate(code: &[u32], entry: &str, given: &HashMap<u32, u32>) -> Result<Shader, String> {
    if code.len() < 5 || code[0] != 0x0723_0203 {
        return Err("not SPIR-V".into());
    }
    let words = infinite::lower(&words::lower(&spec::specialize(code, given)?)?);
    let o = front::spv::Options {
        adjust_coordinate_space: false,
        strict_capabilities: false,
        ..Default::default()
    };
    let mut m = front::spv::Frontend::new(words.into_iter(), &o)
        .parse()
        .map_err(|e| format!("{e:?}"))?;
    fold::dead_branches(&mut m);
    naga::compact::compact(&mut m, naga::compact::KeepUnused::No);
    inputs::as_arguments(&mut m);
    let mut push = false;
    for (_, g) in m.global_variables.iter_mut() {
        let is_push = g.binding.is_some_and(|b| b.group == PUSH);
        push |= is_push;
        if let AddressSpace::Storage { .. } = g.space {
            // One access for all: WebGPU refuses a buffer that is bound both to read and to write
            // in a dispatch. But push constants are only read, and WGSL then knows them to be
            // alike in every invocation, so that a barrier may depend on them.
            let access = if is_push {
                StorageAccess::LOAD
            } else {
                StorageAccess::LOAD | StorageAccess::STORE
            };
            g.space = AddressSpace::Storage { access };
        }
    }
    let info = Validator::new(ValidationFlags::all(), Capabilities::all())
        .validate(&m)
        .map_err(|e| format!("{:?}", e.into_inner()))?;
    let i = m
        .entry_points
        .iter()
        .position(|e| e.name == entry)
        .ok_or("no such entry point")?;
    let used = info.get_entry_point(i);
    let bindings = |want: GlobalUse| {
        let globals = m
            .global_variables
            .iter()
            .filter(|(h, _)| used[*h].intersects(want));
        globals
            .filter_map(|(_, g)| g.binding.map(|b| (b.group, b.binding)))
            .collect()
    };
    let (uses, writes) = (
        bindings(GlobalUse::all()),
        bindings(GlobalUse::WRITE | GlobalUse::ATOMIC),
    );
    // naga may write the entry point under another name
    let mut w = back::wgsl::Writer::new(String::new(), back::wgsl::WriterFlags::empty());
    w.write(&m, &info).map_err(|e| format!("{e:?}"))?;
    let wgsl = w.finish();
    let entry = name_in(&wgsl).unwrap_or(entry).to_string();
    Ok(Shader {
        wgsl,
        entry,
        uses,
        writes,
        push,
    })
}

/// The name of a module's only entry point.
fn name_in(wgsl: &str) -> Option<&str> {
    let at = wgsl.find("@compute")?;
    let from = at + wgsl[at..].find("fn ")? + 3;
    wgsl[from..].split('(').next()
}
