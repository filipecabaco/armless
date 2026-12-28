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

use std::collections::{BTreeMap, HashMap};

use naga::valid::{Capabilities, GlobalUse, ValidationFlags, Validator};
use naga::{back, front, AddressSpace, ArraySize, ResourceBinding, StorageAccess, TypeInner};

/// The set push constants are given in, until each binding gets its number.
const PUSH: u32 = u32::MAX;

pub struct Shader {
    pub wgsl: String,
    /// The entry point's name in it
    pub entry: String,
    /// What it binds: group 0's bindings, from 0 on
    pub bindings: Vec<Binding>,
}

#[derive(Clone, Copy, Debug)]
pub struct Binding {
    pub from: From,
    pub writes: bool,
    /// Whether the shader could write it, if it doesn't: WebGPU then takes it for written
    pub writable: bool,
    /// The fewest bytes WebGPU has bound there
    pub least: u64,
}

/// What a program binds there.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum From {
    Descriptor {
        set: u32,
        binding: u32,
        element: u32,
    },
    PushConstants,
}

/// The entry point `entry` of a module, with its specialization constants as `given` (by id).
pub fn translate(code: &[u32], entry: &str, given: &HashMap<u32, u32>) -> Result<Shader, String> {
    if code.len() < 5 || code[0] != 0x0723_0203 {
        return Err("not SPIR-V".into());
    }
    let code = spec::specialize(code, given)?;
    // As words, every layout can be said; as they are, buffers make the simpler shader
    let plain = words::lower(&code, false).and_then(|c| write(&c, entry));
    plain.or_else(
        |e| match words::lower(&code, true).and_then(|c| write(&c, entry)) {
            Ok(s) => Ok(s),
            Err(f) if e == f => Err(e),
            Err(f) => Err(format!("{e}; with its buffers as words: {f}")),
        },
    )
}

fn write(code: &[u32], entry: &str) -> Result<Shader, String> {
    let o = front::spv::Options {
        adjust_coordinate_space: false,
        strict_capabilities: false,
        ..Default::default()
    };
    let mut m = front::spv::Frontend::new(infinite::lower(code).into_iter(), &o)
        .parse()
        .map_err(|e| format!("{e:?}"))?;
    m.entry_points.retain(|e| e.name == entry);
    if m.entry_points.is_empty() {
        return Err("no such entry point".into());
    }
    fold::dead_branches(&mut m);
    naga::compact::compact(&mut m, naga::compact::KeepUnused::No);
    inputs::as_arguments(&mut m);

    // Every binding in one group: a program may use more sets than WebGPU has groups
    let mut all = BTreeMap::new();
    for (h, g) in m.global_variables.iter_mut() {
        let Some(b) = &g.binding else { continue };
        let from = match b.group {
            PUSH => From::PushConstants,
            set => From::Descriptor {
                set,
                binding: b.binding & ((1 << words::ELEMENT_SHIFT) - 1),
                element: b.binding >> words::ELEMENT_SHIFT,
            },
        };
        if let AddressSpace::Storage { .. } = g.space {
            // One access for all: WebGPU refuses a buffer that is bound both to read and to write
            // in a dispatch. But push constants are only read, and WGSL then knows them to be
            // alike in every invocation, so that a barrier may depend on them.
            let access = if from == From::PushConstants {
                StorageAccess::LOAD
            } else {
                StorageAccess::LOAD | StorageAccess::STORE
            };
            g.space = AddressSpace::Storage { access };
        }
        all.insert(from, h);
    }
    for (k, h) in all.values().enumerate() {
        m.global_variables[*h].binding = Some(ResourceBinding {
            group: 0,
            binding: k as u32,
        });
    }
    let info = Validator::new(ValidationFlags::all(), Capabilities::empty())
        .validate(&m)
        .map_err(|e| format!("{:?}", e.into_inner()))?;
    let used = info.get_entry_point(0);
    let bindings = all.iter().map(|(from, h)| Binding {
        from: *from,
        writes: used[*h].intersects(GlobalUse::WRITE | GlobalUse::ATOMIC),
        least: least(&m, m.global_variables[*h].ty),
        writable: matches!(m.global_variables[*h].space,
            AddressSpace::Storage { access } if access.contains(StorageAccess::STORE)),
    });
    let bindings = bindings.collect();
    // naga may write the entry point under another name
    let mut w = back::wgsl::Writer::new(String::new(), back::wgsl::WriterFlags::empty());
    w.write(&m, &info).map_err(|e| format!("{e:?}"))?;
    let wgsl = w.finish();
    let entry = name_in(&wgsl).unwrap_or(entry).to_string();
    Ok(Shader {
        wgsl,
        entry,
        bindings,
    })
}

/// A buffer type's size, with one element in an array that has no end.
fn least(m: &naga::Module, ty: naga::Handle<naga::Type>) -> u64 {
    if let TypeInner::Struct { members, span } = &m.types[ty].inner {
        if let Some(last) = members.last() {
            if let TypeInner::Array {
                size: ArraySize::Dynamic,
                stride,
                ..
            } = m.types[last.ty].inner
            {
                return (last.offset + stride) as u64;
            }
        }
        return *span as u64;
    }
    0
}

/// The name of a module's only entry point.
fn name_in(wgsl: &str) -> Option<&str> {
    let at = wgsl.find("@compute")?;
    let from = at + wgsl[at..].find("fn ")? + 3;
    wgsl[from..].split('(').next()
}
