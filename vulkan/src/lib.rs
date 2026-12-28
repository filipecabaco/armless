//! A Vulkan driver for armless guests, for compute.
//!
//! A program in the guest uses Vulkan as on any Linux: it links the ordinary loader (libvulkan),
//! which reads `/usr/share/vulkan/icd.d/armless.json` and loads this library. What the program
//! asks for goes over a connection to `gpu.internal:7070` in armless-gpu's protocol, and the host
//! answers with the GPU it has: wgpu natively, the page's WebGPU in a browser. The program sees
//! one Vulkan device either way.
//!
//! - `link`: the connection.
//! - `shader`: SPIR-V as a pipeline's constants leave it, as WGSL that browsers accept.
//! - `device`: buffers, mapped memory and command buffers, and how they run.
//! - `api`: the Vulkan functions.
//!
//! Mapped memory is the guest's own. At a submission what the program wrote there is found by
//! comparing it with what the GPU last had, and sent; once the program has waited, what the GPU
//! wrote is brought back.

mod api;
mod device;
mod link;
mod shader;

pub use api::{vk_icdGetInstanceProcAddr, vk_icdNegotiateLoaderICDInterfaceVersion};
pub use shader::{translate, Binding, From, Shader};
