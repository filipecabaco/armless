//! The Vulkan functions, by name. Handles are the addresses of what they stand for.
#![allow(non_snake_case, clippy::missing_safety_doc, clippy::too_many_arguments)]

use std::alloc::{alloc_zeroed, dealloc, Layout};
use std::collections::{BTreeMap, HashMap};
use std::ffi::{c_char, c_void, CStr};
use std::io;
use std::ptr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use armless_gpu::wire::{usage, Enc, Op};
use ash::vk::{self, Handle, Result as R, StructureType as T};

use crate::device::*;
use crate::link::Link;
use crate::shader::{translate, PUSH};

/// Memory allocation callbacks: taken, and not used.
type Callbacks = *const c_void;

const EXTENSIONS: [&CStr; 6] = [
    c"VK_KHR_16bit_storage",
    c"VK_KHR_8bit_storage",
    c"VK_KHR_storage_buffer_storage_class",
    c"VK_KHR_timeline_semaphore",
    c"VK_KHR_shader_non_semantic_info",
    c"VK_KHR_driver_properties",
];

/// The memory types: the GPU's, and the guest's own.
const HOST_VISIBLE: u32 = 1;

fn check(r: io::Result<()>) -> R {
    match r {
        Ok(()) => R::SUCCESS,
        Err(e) => {
            eprintln!("armless-vulkan: {e}");
            R::ERROR_DEVICE_LOST
        },
    }
}

unsafe fn slice<'a, X>(p: *const X, n: u32) -> &'a [X] {
    if n == 0 || p.is_null() {
        &[]
    } else {
        std::slice::from_raw_parts(p, n as usize)
    }
}

/// Vulkan's way to give a list: its length, or as much of it as there is room for.
unsafe fn give<X: Clone>(list: &[X], n: *mut u32, out: *mut X) -> R {
    if out.is_null() {
        *n = list.len() as u32;
        return R::SUCCESS;
    }
    let k = (*n as usize).min(list.len());
    for (i, v) in list[..k].iter().enumerate() {
        out.add(i).write(v.clone());
    }
    *n = k as u32;
    if k < list.len() {
        R::INCOMPLETE
    } else {
        R::SUCCESS
    }
}

fn text<const N: usize>(s: &str) -> [c_char; N] {
    let mut a = [0; N];
    for (d, s) in a.iter_mut().take(N - 1).zip(s.bytes()) {
        *d = s as c_char;
    }
    a
}

/// Calls `f` with each structure of a pNext chain.
unsafe fn chain(p: *const c_void, mut f: impl FnMut(T, *mut c_void)) {
    let mut p = p as *mut vk::BaseOutStructure;
    while !p.is_null() {
        f((*p).s_type, p.cast());
        p = (*p).p_next.cast();
    }
}

/// Writes a structure of a chain, but for where it is in the chain.
macro_rules! fill {
    ($p:expr, $t:ty { $($field:ident: $v:expr),* $(,)? }) => {{
        let s = $p.cast::<$t>();
        let next = (*s).p_next;
        s.write(<$t>::default());
        (*s).p_next = next;
        $((*s).$field = $v;)*
    }};
}

// ---- the instance and the physical device

unsafe extern "system" fn instance_version(v: *mut u32) -> R {
    *v = vk::API_VERSION_1_2;
    R::SUCCESS
}

unsafe extern "system" fn instance_extensions(
    _layer: *const c_char,
    n: *mut u32,
    out: *mut vk::ExtensionProperties,
) -> R {
    let e = vk::ExtensionProperties {
        extension_name: text("VK_KHR_get_physical_device_properties2"),
        spec_version: 2,
    };
    give(&[e], n, out)
}

unsafe extern "system" fn instance_layers(n: *mut u32, _out: *mut c_void) -> R {
    *n = 0;
    R::SUCCESS
}

unsafe extern "system" fn device_layers(_gpu: u64, n: *mut u32, _out: *mut c_void) -> R {
    *n = 0;
    R::SUCCESS
}

unsafe extern "system" fn device_tools(_gpu: u64, n: *mut u32, _out: *mut c_void) -> R {
    *n = 0;
    R::SUCCESS
}

unsafe extern "system" fn create_instance(_info: *const c_void, _a: Callbacks, out: *mut u64) -> R {
    match Link::open() {
        Ok((_, info)) => {
            let gpu = Box::new(PhysicalDevice {
                d: Dispatchable::new(),
                info,
            });
            *out = handle(Instance {
                d: Dispatchable::new(),
                gpu,
            });
            R::SUCCESS
        },
        Err(e) => {
            eprintln!("armless-vulkan: no GPU here: {e}");
            R::ERROR_INCOMPATIBLE_DRIVER
        },
    }
}

unsafe extern "system" fn destroy_instance(i: u64, _a: Callbacks) {
    free::<Instance>(i);
}

unsafe fn gpu_of(i: u64) -> u64 {
    &*object::<Instance>(i).gpu as *const PhysicalDevice as u64
}

unsafe extern "system" fn physical_devices(i: u64, n: *mut u32, out: *mut u64) -> R {
    give(&[gpu_of(i)], n, out)
}

unsafe extern "system" fn physical_device_groups(
    i: u64,
    n: *mut u32,
    out: *mut vk::PhysicalDeviceGroupProperties,
) -> R {
    if !out.is_null() && *n > 0 {
        (*out).physical_device_count = 1;
        (*out).physical_devices[0] = vk::PhysicalDevice::from_raw(gpu_of(i));
        (*out).subset_allocation = 0;
    }
    *n = 1;
    R::SUCCESS
}

unsafe extern "system" fn device_extensions(
    _gpu: u64,
    _layer: *const c_char,
    n: *mut u32,
    out: *mut vk::ExtensionProperties,
) -> R {
    let all = EXTENSIONS.map(|e| vk::ExtensionProperties {
        extension_name: text(&e.to_string_lossy()),
        spec_version: 1,
    });
    give(&all, n, out)
}

unsafe extern "system" fn properties(gpu: u64, out: *mut vk::PhysicalDeviceProperties) {
    let info = &object::<PhysicalDevice>(gpu).info;
    let limit = |k: &str, or: u64| {
        info.limits
            .get(k)
            .copied()
            .unwrap_or(or)
            .min(u32::MAX as u64) as u32
    };
    let groups = limit("maxComputeWorkgroupsPerDimension", 65535);
    // One is kept for push constants
    let buffers = limit("maxStorageBuffersPerShaderStage", 8) - 1;
    let limits = vk::PhysicalDeviceLimits {
        max_storage_buffer_range: limit("maxStorageBufferBindingSize", 128 << 20),
        max_uniform_buffer_range: limit("maxUniformBufferBindingSize", 65536),
        max_push_constants_size: ALIGN as u32,
        max_memory_allocation_count: 4096,
        buffer_image_granularity: 1,
        max_bound_descriptor_sets: PUSH,
        max_per_stage_descriptor_storage_buffers: buffers,
        max_per_stage_descriptor_uniform_buffers: 12,
        max_per_stage_resources: buffers,
        max_descriptor_set_storage_buffers: buffers,
        max_descriptor_set_uniform_buffers: 12,
        max_descriptor_set_storage_buffers_dynamic: buffers,
        max_descriptor_set_uniform_buffers_dynamic: 8,
        max_compute_shared_memory_size: limit("maxComputeWorkgroupStorageSize", 16384),
        max_compute_work_group_count: [groups; 3],
        max_compute_work_group_invocations: limit("maxComputeInvocationsPerWorkgroup", 256),
        max_compute_work_group_size: [
            limit("maxComputeWorkgroupSizeX", 256),
            limit("maxComputeWorkgroupSizeY", 256),
            limit("maxComputeWorkgroupSizeZ", 64),
        ],
        min_memory_map_alignment: 4096,
        min_storage_buffer_offset_alignment: ALIGN,
        min_uniform_buffer_offset_alignment: ALIGN,
        min_texel_buffer_offset_alignment: ALIGN,
        optimal_buffer_copy_offset_alignment: 4,
        optimal_buffer_copy_row_pitch_alignment: 4,
        non_coherent_atom_size: 256,
        timestamp_period: 1.0,
        ..Default::default()
    };
    out.write(vk::PhysicalDeviceProperties {
        api_version: vk::API_VERSION_1_2,
        driver_version: 1,
        vendor_id: 0x10005,
        device_id: 1,
        device_type: vk::PhysicalDeviceType::VIRTUAL_GPU,
        device_name: text(&info.name),
        limits,
        ..Default::default()
    });
}

unsafe extern "system" fn properties2(gpu: u64, out: *mut vk::PhysicalDeviceProperties2) {
    properties(gpu, &mut (*out).properties);
    let info = &object::<PhysicalDevice>(gpu).info;
    let max = info
        .limits
        .get("maxBufferSize")
        .copied()
        .unwrap_or(256 << 20);
    let (stage, basic) = (
        vk::ShaderStageFlags::COMPUTE,
        vk::SubgroupFeatureFlags::BASIC,
    );
    chain((*out).p_next, |t, p| match t {
        T::PHYSICAL_DEVICE_MAINTENANCE_3_PROPERTIES => {
            fill!(
                p,
                vk::PhysicalDeviceMaintenance3Properties {
                    max_per_set_descriptors: 1024,
                    max_memory_allocation_size: max
                }
            )
        },
        T::PHYSICAL_DEVICE_SUBGROUP_PROPERTIES => {
            fill!(
                p,
                vk::PhysicalDeviceSubgroupProperties {
                    subgroup_size: 1,
                    supported_stages: stage,
                    supported_operations: basic
                }
            )
        },
        T::PHYSICAL_DEVICE_VULKAN_1_1_PROPERTIES => fill!(
            p,
            vk::PhysicalDeviceVulkan11Properties {
                max_per_set_descriptors: 1024,
                max_memory_allocation_size: max,
                subgroup_size: 1,
                subgroup_supported_stages: stage,
                subgroup_supported_operations: basic,
            }
        ),
        T::PHYSICAL_DEVICE_DRIVER_PROPERTIES => {
            fill!(
                p,
                vk::PhysicalDeviceDriverProperties {
                    driver_name: text("armless"),
                    driver_info: text(&info.backend)
                }
            )
        },
        T::PHYSICAL_DEVICE_TIMELINE_SEMAPHORE_PROPERTIES => {
            fill!(
                p,
                vk::PhysicalDeviceTimelineSemaphoreProperties {
                    max_timeline_semaphore_value_difference: u64::MAX
                }
            )
        },
        T::PHYSICAL_DEVICE_VULKAN_1_2_PROPERTIES => fill!(
            p,
            vk::PhysicalDeviceVulkan12Properties {
                driver_name: text("armless"),
                driver_info: text(&info.backend),
                max_timeline_semaphore_value_difference: u64::MAX,
            }
        ),
        _ => {},
    });
}

unsafe extern "system" fn features(_gpu: u64, out: *mut vk::PhysicalDeviceFeatures) {
    out.write(vk::PhysicalDeviceFeatures {
        shader_int16: vk::TRUE,
        ..Default::default()
    });
}

/// Small numbers in buffers and in registers are made of 32-bit ones (shader/words.rs).
unsafe extern "system" fn features2(gpu: u64, out: *mut vk::PhysicalDeviceFeatures2) {
    features(gpu, &mut (*out).features);
    const YES: vk::Bool32 = vk::TRUE;
    chain((*out).p_next, |t, p| match t {
        T::PHYSICAL_DEVICE_VULKAN_1_1_FEATURES => fill!(
            p,
            vk::PhysicalDeviceVulkan11Features {
                storage_buffer16_bit_access: YES
            }
        ),
        T::PHYSICAL_DEVICE_16BIT_STORAGE_FEATURES => fill!(
            p,
            vk::PhysicalDevice16BitStorageFeatures {
                storage_buffer16_bit_access: YES
            }
        ),
        T::PHYSICAL_DEVICE_8BIT_STORAGE_FEATURES => fill!(
            p,
            vk::PhysicalDevice8BitStorageFeatures {
                storage_buffer8_bit_access: YES
            }
        ),
        T::PHYSICAL_DEVICE_SHADER_FLOAT16_INT8_FEATURES => fill!(
            p,
            vk::PhysicalDeviceShaderFloat16Int8Features { shader_int8: YES }
        ),
        T::PHYSICAL_DEVICE_TIMELINE_SEMAPHORE_FEATURES => fill!(
            p,
            vk::PhysicalDeviceTimelineSemaphoreFeatures {
                timeline_semaphore: YES
            }
        ),
        T::PHYSICAL_DEVICE_VULKAN_1_2_FEATURES => fill!(
            p,
            vk::PhysicalDeviceVulkan12Features {
                timeline_semaphore: YES,
                storage_buffer8_bit_access: YES,
                shader_int8: YES,
            }
        ),
        _ => {},
    });
}

unsafe extern "system" fn memory_properties(
    _gpu: u64,
    out: *mut vk::PhysicalDeviceMemoryProperties,
) {
    use vk::MemoryPropertyFlags as F;
    let mut v = vk::PhysicalDeviceMemoryProperties {
        memory_type_count: 2,
        memory_heap_count: 1,
        ..Default::default()
    };
    v.memory_types[0].property_flags = F::DEVICE_LOCAL;
    v.memory_types[HOST_VISIBLE as usize].property_flags =
        F::HOST_VISIBLE | F::HOST_COHERENT | F::HOST_CACHED;
    v.memory_heaps[0] = vk::MemoryHeap {
        size: 2 << 30,
        flags: vk::MemoryHeapFlags::DEVICE_LOCAL,
    };
    out.write(v);
}

unsafe extern "system" fn memory_properties2(
    gpu: u64,
    out: *mut vk::PhysicalDeviceMemoryProperties2,
) {
    memory_properties(gpu, &mut (*out).memory_properties);
}

fn queue_family() -> vk::QueueFamilyProperties {
    let queue_flags = vk::QueueFlags::COMPUTE | vk::QueueFlags::TRANSFER;
    vk::QueueFamilyProperties {
        queue_flags,
        queue_count: 1,
        ..Default::default()
    }
}

unsafe extern "system" fn queue_families(
    _gpu: u64,
    n: *mut u32,
    out: *mut vk::QueueFamilyProperties,
) {
    let _ = give(&[queue_family()], n, out);
}

unsafe extern "system" fn queue_families2(
    _gpu: u64,
    n: *mut u32,
    out: *mut vk::QueueFamilyProperties2,
) {
    if !out.is_null() && *n > 0 {
        (*out).queue_family_properties = queue_family();
    }
    *n = 1;
}

unsafe extern "system" fn format(_gpu: u64, _format: vk::Format, out: *mut vk::FormatProperties) {
    out.write(Default::default());
}

unsafe extern "system" fn format2(_gpu: u64, _format: vk::Format, out: *mut vk::FormatProperties2) {
    (*out).format_properties = Default::default();
}

unsafe extern "system" fn image_format() -> R {
    R::ERROR_FORMAT_NOT_SUPPORTED
}

unsafe extern "system" fn sparse_formats(
    _g: u64,
    _f: i32,
    _t: i32,
    _s: u32,
    _u: u32,
    _l: i32,
    n: *mut u32,
    _out: *mut c_void,
) {
    *n = 0;
}

unsafe extern "system" fn sparse_formats2(
    _gpu: u64,
    _info: *const c_void,
    n: *mut u32,
    _out: *mut c_void,
) {
    *n = 0;
}

unsafe extern "system" fn external_buffers(
    _gpu: u64,
    _i: *const c_void,
    out: *mut vk::ExternalBufferProperties,
) {
    (*out).external_memory_properties = Default::default();
}

unsafe extern "system" fn external_fences(
    _gpu: u64,
    _i: *const c_void,
    out: *mut vk::ExternalFenceProperties,
) {
    fill!(out, vk::ExternalFenceProperties {});
}

unsafe extern "system" fn external_semaphores(
    _gpu: u64,
    _i: *const c_void,
    out: *mut vk::ExternalSemaphoreProperties,
) {
    fill!(out, vk::ExternalSemaphoreProperties {});
}

// ---- the device, its memory and buffers

unsafe extern "system" fn create_device(
    _gpu: u64,
    _info: *const c_void,
    _a: Callbacks,
    out: *mut u64,
) -> R {
    match Link::open() {
        Ok((link, _)) => {
            let d = handle(Device::new(link));
            object_mut::<Device>(d).queue.device = d;
            *out = d;
            R::SUCCESS
        },
        Err(e) => check(Err(e)),
    }
}

unsafe extern "system" fn destroy_device(d: u64, _a: Callbacks) {
    free::<Device>(d);
}

unsafe extern "system" fn get_queue(d: u64, _family: u32, _index: u32, out: *mut u64) {
    *out = &*object::<Device>(d).queue as *const Queue as u64;
}

unsafe extern "system" fn get_queue2(d: u64, _info: *const c_void, out: *mut u64) {
    get_queue(d, 0, 0, out);
}

unsafe extern "system" fn allocate(
    _d: u64,
    info: *const vk::MemoryAllocateInfo,
    _a: Callbacks,
    out: *mut u64,
) -> R {
    let mut host = None;
    if (*info).memory_type_index == HOST_VISIBLE {
        let size = (*info).allocation_size.max(1).next_multiple_of(4096) as usize;
        let Ok(layout) = Layout::from_size_align(size, 4096) else {
            return R::ERROR_OUT_OF_HOST_MEMORY;
        };
        let p = alloc_zeroed(layout);
        if p.is_null() {
            return R::ERROR_OUT_OF_HOST_MEMORY;
        }
        host = Some((p, layout));
    }
    *out = handle(Memory { host });
    R::SUCCESS
}

unsafe extern "system" fn free_memory(_d: u64, m: u64, _a: Callbacks) {
    if m != 0 {
        if let Some((p, layout)) = object::<Memory>(m).host {
            dealloc(p, layout);
        }
        free::<Memory>(m);
    }
}

unsafe extern "system" fn map(
    _d: u64,
    m: u64,
    at: u64,
    _size: u64,
    _flags: u32,
    out: *mut *mut u8,
) -> R {
    match object::<Memory>(m).host {
        Some((p, _)) => {
            *out = p.add(at as usize);
            R::SUCCESS
        },
        None => R::ERROR_MEMORY_MAP_FAILED,
    }
}

unsafe extern "system" fn commitment(_d: u64, _m: u64, out: *mut u64) {
    *out = 0;
}

unsafe extern "system" fn create_buffer(
    d: u64,
    info: *const vk::BufferCreateInfo,
    _a: Callbacks,
    out: *mut u64,
) -> R {
    let device: &Device = object(d);
    let mut u = usage::STORAGE | usage::COPY_SRC | usage::COPY_DST;
    if (*info).usage.contains(vk::BufferUsageFlags::UNIFORM_BUFFER) {
        u |= usage::UNIFORM;
    }
    match device.link(|l| l.create((*info).size, u)) {
        Ok(id) => {
            *out = handle(Buffer::new(id, (*info).size));
            device.add(*out);
            R::SUCCESS
        },
        Err(e) => check(Err(e)),
    }
}

unsafe extern "system" fn destroy_buffer(d: u64, b: u64, _a: Callbacks) {
    if b != 0 {
        let _ = check(object::<Device>(d).remove(b));
        free::<Buffer>(b);
    }
}

unsafe extern "system" fn requirements(_d: u64, b: u64, out: *mut vk::MemoryRequirements) {
    let size = object::<Buffer>(b).size.next_multiple_of(ALIGN);
    out.write(vk::MemoryRequirements {
        size,
        alignment: ALIGN,
        memory_type_bits: 0b11,
    });
}

unsafe extern "system" fn requirements2(
    d: u64,
    info: *const vk::BufferMemoryRequirementsInfo2,
    out: *mut vk::MemoryRequirements2,
) {
    requirements(d, (*info).buffer.as_raw(), &mut (*out).memory_requirements);
    chain((*out).p_next, |t, p| {
        if t == T::MEMORY_DEDICATED_REQUIREMENTS {
            fill!(p, vk::MemoryDedicatedRequirements {});
        }
    });
}

unsafe extern "system" fn bind(_d: u64, b: u64, m: u64, at: u64) -> R {
    if let Some((p, _)) = object::<Memory>(m).host {
        object::<Buffer>(b).map(p.add(at as usize));
    }
    R::SUCCESS
}

unsafe extern "system" fn bind2(d: u64, n: u32, infos: *const vk::BindBufferMemoryInfo) -> R {
    for i in slice(infos, n) {
        let _ = bind(d, i.buffer.as_raw(), i.memory.as_raw(), i.memory_offset);
    }
    R::SUCCESS
}

/// Addresses of buffers are a feature this driver says it has not; a program that asks for one
/// all the same gets none.
unsafe extern "system" fn no_address() -> u64 {
    0
}

unsafe extern "system" fn peer_memory(
    _d: u64,
    _heap: u32,
    _local: u32,
    _remote: u32,
    out: *mut u32,
) {
    *out = 0b1111;
}

// ---- shaders, descriptors and pipelines

unsafe extern "system" fn create_shader(
    _d: u64,
    info: *const vk::ShaderModuleCreateInfo,
    _a: Callbacks,
    out: *mut u64,
) -> R {
    *out = handle(slice((*info).p_code, ((*info).code_size / 4) as u32).to_vec());
    R::SUCCESS
}

unsafe extern "system" fn destroy_shader(_d: u64, s: u64, _a: Callbacks) {
    free::<Vec<u32>>(s);
}

unsafe extern "system" fn create_set_layout(
    _d: u64,
    info: *const vk::DescriptorSetLayoutCreateInfo,
    _a: Callbacks,
    out: *mut u64,
) -> R {
    use vk::DescriptorType as D;
    let bindings = slice((*info).p_bindings, (*info).binding_count).iter();
    let dynamic = bindings.filter(|b| {
        matches!(
            b.descriptor_type,
            D::STORAGE_BUFFER_DYNAMIC | D::UNIFORM_BUFFER_DYNAMIC
        )
    });
    let mut dynamic: Vec<u32> = dynamic.map(|b| b.binding).collect();
    dynamic.sort();
    *out = handle(SetLayout { dynamic });
    R::SUCCESS
}

unsafe extern "system" fn destroy_set_layout(_d: u64, l: u64, _a: Callbacks) {
    free::<SetLayout>(l);
}

unsafe extern "system" fn set_layout_support(
    _d: u64,
    _info: *const c_void,
    out: *mut vk::DescriptorSetLayoutSupport,
) {
    (*out).supported = vk::TRUE;
}

/// An object there is nothing to say about.
unsafe extern "system" fn create_plain(
    _d: u64,
    _info: *const c_void,
    _a: Callbacks,
    out: *mut u64,
) -> R {
    *out = handle(0u64);
    R::SUCCESS
}

unsafe extern "system" fn destroy_plain(_d: u64, h: u64, _a: Callbacks) {
    free::<u64>(h);
}

/// A pool of descriptor sets: they are freed with it.
type Pool = Mutex<Vec<u64>>;

unsafe extern "system" fn create_pool(
    _d: u64,
    _info: *const c_void,
    _a: Callbacks,
    out: *mut u64,
) -> R {
    *out = handle(Pool::default());
    R::SUCCESS
}

unsafe extern "system" fn reset_pool(_d: u64, p: u64, _flags: u32) -> R {
    for s in object::<Pool>(p).lock().unwrap().drain(..) {
        free::<Set>(s);
    }
    R::SUCCESS
}

unsafe extern "system" fn destroy_pool(d: u64, p: u64, _a: Callbacks) {
    if p != 0 {
        let _ = reset_pool(d, p, 0);
        free::<Pool>(p);
    }
}

unsafe extern "system" fn allocate_sets(
    _d: u64,
    info: *const vk::DescriptorSetAllocateInfo,
    out: *mut u64,
) -> R {
    let mut pool = object::<Pool>((*info).descriptor_pool.as_raw())
        .lock()
        .unwrap();
    for (k, l) in slice((*info).p_set_layouts, (*info).descriptor_set_count)
        .iter()
        .enumerate()
    {
        let dynamic = object::<SetLayout>(l.as_raw()).dynamic.clone();
        let s = handle(Set {
            bound: Mutex::default(),
            dynamic,
        });
        pool.push(s);
        *out.add(k) = s;
    }
    R::SUCCESS
}

unsafe extern "system" fn free_sets(_d: u64, p: u64, n: u32, sets: *const u64) -> R {
    let sets = slice(sets, n);
    object::<Pool>(p)
        .lock()
        .unwrap()
        .retain(|s| !sets.contains(s));
    for s in sets {
        free::<Set>(*s);
    }
    R::SUCCESS
}

unsafe fn put(set: u64, binding: u32, b: &vk::DescriptorBufferInfo) {
    let to = &object::<Set>(set).bound;
    to.lock()
        .unwrap()
        .insert(binding, (b.buffer.as_raw(), b.offset, b.range));
}

unsafe extern "system" fn update_sets(
    _d: u64,
    n: u32,
    writes: *const vk::WriteDescriptorSet,
    cn: u32,
    copies: *const vk::CopyDescriptorSet,
) {
    for w in slice(writes, n) {
        for (k, b) in slice(w.p_buffer_info, w.descriptor_count)
            .iter()
            .enumerate()
        {
            put(w.dst_set.as_raw(), w.dst_binding + k as u32, b);
        }
    }
    for c in slice(copies, cn) {
        for k in 0..c.descriptor_count {
            let from = object::<Set>(c.src_set.as_raw())
                .bound
                .lock()
                .unwrap()
                .get(&(c.src_binding + k))
                .copied();
            if let Some(v) = from {
                object::<Set>(c.dst_set.as_raw())
                    .bound
                    .lock()
                    .unwrap()
                    .insert(c.dst_binding + k, v);
            }
        }
    }
}

type Template = Vec<vk::DescriptorUpdateTemplateEntry>;

unsafe extern "system" fn create_template(
    _d: u64,
    info: *const vk::DescriptorUpdateTemplateCreateInfo,
    _a: Callbacks,
    out: *mut u64,
) -> R {
    let entries: Template = slice(
        (*info).p_descriptor_update_entries,
        (*info).descriptor_update_entry_count,
    )
    .to_vec();
    *out = handle(entries);
    R::SUCCESS
}

unsafe extern "system" fn destroy_template(_d: u64, t: u64, _a: Callbacks) {
    free::<Template>(t);
}

unsafe extern "system" fn update_with_template(_d: u64, set: u64, t: u64, data: *const u8) {
    for e in object::<Template>(t) {
        for k in 0..e.descriptor_count {
            let b = data
                .add(e.offset + k as usize * e.stride)
                .cast::<vk::DescriptorBufferInfo>();
            put(
                set,
                e.dst_binding + e.dst_array_element + k,
                &b.read_unaligned(),
            );
        }
    }
}

unsafe fn constants(stage: &vk::PipelineShaderStageCreateInfo) -> HashMap<u32, u32> {
    let mut given = HashMap::new();
    if let Some(s) = stage.p_specialization_info.as_ref() {
        for m in slice(s.p_map_entries, s.map_entry_count) {
            let mut word = [0; 4];
            let from = s.p_data.cast::<u8>().add(m.offset as usize);
            ptr::copy_nonoverlapping(from, word.as_mut_ptr(), m.size.min(4));
            given.insert(m.constant_id, u32::from_le_bytes(word));
        }
    }
    given
}

unsafe extern "system" fn create_pipelines(
    d: u64,
    _cache: u64,
    n: u32,
    infos: *const vk::ComputePipelineCreateInfo,
    _a: Callbacks,
    out: *mut u64,
) -> R {
    let device: &Device = object(d);
    let mut result = R::SUCCESS;
    for (k, i) in slice(infos, n).iter().enumerate() {
        *out.add(k) = 0;
        let code: &Vec<u32> = object(i.stage.module.as_raw());
        let s = match translate(
            code,
            &CStr::from_ptr(i.stage.p_name).to_string_lossy(),
            &constants(&i.stage),
        ) {
            Ok(s) => s,
            Err(e) => {
                eprintln!("armless-vulkan: this shader does not translate: {e}");
                result = R::ERROR_UNKNOWN;
                continue;
            },
        };
        if std::env::var_os("ARMLESS_VK_DUMP").is_some() {
            eprintln!("{}", s.wgsl);
        }
        let made = device.link(|l| {
            let (shader, id) = (l.id(), l.id());
            l.send(Enc::op(Op::CreateShader).u32(shader).str(&s.wgsl))?;
            l.send(
                Enc::op(Op::CreatePipeline)
                    .u32(id)
                    .u32(shader)
                    .str(&s.entry)
                    .u32(0),
            )?;
            l.destroy(shader)?;
            Ok(id)
        });
        let id = match made {
            Ok(id) => id,
            Err(e) => return check(Err(e)),
        };
        let mut groups = vec![vec![]; PUSH as usize + 1];
        for (g, b) in &s.uses {
            if let Some(of) = groups.get_mut(*g as usize) {
                of.push(*b);
            }
        }
        *out.add(k) = handle(Pipeline {
            id,
            groups,
            writes: s.writes,
            push: s.push,
        });
    }
    result
}

unsafe extern "system" fn destroy_pipeline(d: u64, p: u64, _a: Callbacks) {
    if p != 0 {
        let id = object::<Pipeline>(p).id;
        let _ = check(object::<Device>(d).link(|l| l.destroy(id)));
        free::<Pipeline>(p);
    }
}

unsafe extern "system" fn cache_data(_d: u64, _cache: u64, n: *mut usize, _out: *mut c_void) -> R {
    *n = 0;
    R::SUCCESS
}

// ---- command buffers

unsafe extern "system" fn allocate_commands(
    _d: u64,
    info: *const vk::CommandBufferAllocateInfo,
    out: *mut u64,
) -> R {
    for k in 0..(*info).command_buffer_count as usize {
        let (sets, push) = (BTreeMap::new(), vec![]);
        *out.add(k) = handle(CommandBuffer {
            d: Dispatchable::new(),
            commands: vec![],
            pipeline: 0,
            sets,
            push,
        });
    }
    R::SUCCESS
}

unsafe extern "system" fn free_commands(_d: u64, _pool: u64, n: u32, c: *const u64) {
    for c in slice(c, n) {
        free::<CommandBuffer>(*c);
    }
}

unsafe extern "system" fn begin(c: u64, _info: *const c_void) -> R {
    let c: &mut CommandBuffer = object_mut(c);
    c.commands.clear();
    c.sets.clear();
    c.push.clear();
    R::SUCCESS
}

unsafe extern "system" fn cmd_pipeline(c: u64, _point: i32, p: u64) {
    object_mut::<CommandBuffer>(c).pipeline = p;
}

unsafe extern "system" fn cmd_sets(
    c: u64,
    _point: i32,
    _layout: u64,
    first: u32,
    n: u32,
    sets: *const u64,
    dn: u32,
    offsets: *const u32,
) {
    let c: &mut CommandBuffer = object_mut(c);
    let mut offsets = slice(offsets, dn);
    for (k, s) in slice(sets, n).iter().enumerate() {
        let (own, rest) = offsets.split_at(object::<Set>(*s).dynamic.len().min(offsets.len()));
        c.sets.insert(first + k as u32, (*s, own.to_vec()));
        offsets = rest;
    }
}

unsafe extern "system" fn cmd_push(
    c: u64,
    _layout: u64,
    _stages: u32,
    at: u32,
    n: u32,
    data: *const u8,
) {
    let push = &mut object_mut::<CommandBuffer>(c).push;
    let (at, end) = (at as usize, (at + n) as usize);
    if push.len() < end {
        push.resize(end, 0);
    }
    push[at..end].copy_from_slice(slice(data, n));
}

unsafe extern "system" fn cmd_dispatch(c: u64, x: u32, y: u32, z: u32) {
    let c: &mut CommandBuffer = object_mut(c);
    let (pipeline, sets, push) = (c.pipeline, c.sets.clone(), c.push.clone());
    c.commands.push(Command::Dispatch {
        pipeline,
        sets,
        push,
        groups: [x, y, z],
    });
}

unsafe extern "system" fn cmd_dispatch_base(
    c: u64,
    bx: u32,
    by: u32,
    bz: u32,
    x: u32,
    y: u32,
    z: u32,
) {
    if (bx, by, bz) == (0, 0, 0) {
        cmd_dispatch(c, x, y, z);
    } else {
        eprintln!("armless-vulkan: a dispatch from a base other than 0 is not supported");
    }
}

unsafe extern "system" fn cmd_copy(
    c: u64,
    from: u64,
    to: u64,
    n: u32,
    regions: *const vk::BufferCopy,
) {
    let copies = slice(regions, n).iter().map(|r| Command::Copy {
        from,
        to,
        region: *r,
    });
    object_mut::<CommandBuffer>(c).commands.extend(copies);
}

unsafe extern "system" fn cmd_fill(c: u64, buffer: u64, at: u64, bytes: u64, word: u32) {
    object_mut::<CommandBuffer>(c).commands.push(Command::Fill {
        buffer,
        at,
        bytes,
        word,
    });
}

unsafe extern "system" fn cmd_update(c: u64, buffer: u64, at: u64, n: u64, data: *const u8) {
    let data = slice(data, n as u32).to_vec();
    object_mut::<CommandBuffer>(c)
        .commands
        .push(Command::Update { buffer, at, data });
}

unsafe extern "system" fn cmd_execute(c: u64, n: u32, others: *const u64) {
    for o in slice(others, n) {
        let more = object::<CommandBuffer>(*o).commands.clone();
        object_mut::<CommandBuffer>(c).commands.extend(more);
    }
}

// ---- submitting and waiting

unsafe fn device_of(queue: u64) -> &'static Device {
    object(object::<Queue>(queue).device)
}

unsafe extern "system" fn submit(q: u64, n: u32, infos: *const vk::SubmitInfo, fence: u64) -> R {
    let device = device_of(q);
    let infos = slice(infos, n);
    let all = infos
        .iter()
        .flat_map(|s| slice(s.p_command_buffers, s.command_buffer_count));
    let lists: Vec<&[Command]> = all
        .map(|c| &object::<CommandBuffer>(c.as_raw()).commands[..])
        .collect();
    let r = device.submit(&lists);
    for s in infos {
        let semaphores = slice(s.p_signal_semaphores, s.signal_semaphore_count);
        chain(s.p_next, |t, p| {
            if t == T::TIMELINE_SEMAPHORE_SUBMIT_INFO {
                let t = &*p.cast::<vk::TimelineSemaphoreSubmitInfo>();
                let values = slice(t.p_signal_semaphore_values, t.signal_semaphore_value_count);
                for (s, v) in semaphores.iter().zip(values) {
                    device.signal(s.as_raw(), *v);
                }
            }
        });
    }
    if fence != 0 {
        object::<Fence>(fence).0.store(true, Ordering::Release);
    }
    check(r)
}

unsafe extern "system" fn create_fence(
    _d: u64,
    info: *const vk::FenceCreateInfo,
    _a: Callbacks,
    out: *mut u64,
) -> R {
    let set = (*info).flags.contains(vk::FenceCreateFlags::SIGNALED);
    *out = handle(Fence(AtomicBool::new(set)));
    R::SUCCESS
}

unsafe extern "system" fn destroy_fence(_d: u64, f: u64, _a: Callbacks) {
    free::<Fence>(f);
}

unsafe extern "system" fn reset_fences(_d: u64, n: u32, fences: *const u64) -> R {
    for f in slice(fences, n) {
        object::<Fence>(*f).0.store(false, Ordering::Release);
    }
    R::SUCCESS
}

unsafe fn submitted(fence: &u64) -> bool {
    object::<Fence>(*fence).0.load(Ordering::Acquire)
}

unsafe extern "system" fn fence_status(d: u64, f: u64) -> R {
    if submitted(&f) {
        check(object::<Device>(d).sync())
    } else {
        R::NOT_READY
    }
}

/// When a wait of `ns` ends; none if it is as good as for ever.
fn deadline(ns: u64) -> Option<Instant> {
    Instant::now().checked_add(Duration::from_nanos(ns))
}

unsafe extern "system" fn wait_fences(d: u64, n: u32, fences: *const u64, all: u32, ns: u64) -> R {
    let (fences, end) = (slice(fences, n), deadline(ns));
    let ready = || {
        if all != 0 {
            fences.iter().all(|f| submitted(f))
        } else {
            fences.iter().any(|f| submitted(f))
        }
    };
    // One not submitted yet may be, by another thread
    while !ready() {
        if end.is_some_and(|e| Instant::now() >= e) {
            return R::TIMEOUT;
        }
        std::thread::sleep(Duration::from_micros(100));
    }
    check(object::<Device>(d).sync())
}

unsafe extern "system" fn device_idle(d: u64) -> R {
    check(object::<Device>(d).sync())
}

unsafe extern "system" fn queue_idle(q: u64) -> R {
    check(device_of(q).sync())
}

unsafe extern "system" fn create_semaphore(
    d: u64,
    info: *const vk::SemaphoreCreateInfo,
    _a: Callbacks,
    out: *mut u64,
) -> R {
    *out = handle(0u64);
    chain((*info).p_next, |t, p| {
        if t == T::SEMAPHORE_TYPE_CREATE_INFO {
            object::<Device>(d).signal(
                *out,
                (*p.cast::<vk::SemaphoreTypeCreateInfo>()).initial_value,
            );
        }
    });
    R::SUCCESS
}

unsafe extern "system" fn destroy_semaphore(d: u64, s: u64, _a: Callbacks) {
    object::<Device>(d).times.lock().unwrap().remove(&s);
    free::<u64>(s);
}

unsafe extern "system" fn semaphore_value(d: u64, s: u64, out: *mut u64) -> R {
    let device: &Device = object(d);
    let value = device.times.lock().unwrap().get(&s).copied().unwrap_or(0);
    let r = device.sync();
    *out = value;
    check(r)
}

unsafe extern "system" fn wait_semaphores(
    d: u64,
    info: *const vk::SemaphoreWaitInfo,
    ns: u64,
) -> R {
    let device: &Device = object(d);
    let (info, end) = (&*info, deadline(ns));
    let semaphores = slice(info.p_semaphores, info.semaphore_count);
    let values = slice(info.p_values, info.semaphore_count);
    let any = info.flags.contains(vk::SemaphoreWaitFlags::ANY);
    let mut times = device.times.lock().unwrap();
    loop {
        let mut there = semaphores
            .iter()
            .zip(values)
            .map(|(s, v)| times.get(&s.as_raw()).copied().unwrap_or(0) >= *v);
        if if any { there.any(|x| x) } else { there.all(|x| x) } {
            break;
        }
        let left = end.map_or(Duration::from_secs(3600), |e| {
            e.saturating_duration_since(Instant::now())
        });
        if left.is_zero() {
            return R::TIMEOUT;
        }
        times = device.changed.wait_timeout(times, left).unwrap().0;
    }
    drop(times);
    check(device.sync())
}

unsafe extern "system" fn signal_semaphore(d: u64, info: *const vk::SemaphoreSignalInfo) -> R {
    object::<Device>(d).signal((*info).semaphore.as_raw(), (*info).value);
    R::SUCCESS
}

// ---- what a compute-only device has no use for: times it does not keep, images it has not

unsafe extern "system" fn nothing() {}

unsafe extern "system" fn success() -> R {
    R::SUCCESS
}

unsafe extern "system" fn event_status() -> R {
    R::EVENT_RESET
}

unsafe extern "system" fn query_results(
    _d: u64,
    _pool: u64,
    _first: u32,
    _n: u32,
    size: usize,
    out: *mut u8,
    _stride: u64,
    _flags: u32,
) -> R {
    ptr::write_bytes(out, 0, size);
    R::SUCCESS
}

unsafe extern "system" fn create_unsupported(
    _d: u64,
    _info: *const c_void,
    _a: Callbacks,
    out: *mut u64,
) -> R {
    *out = 0;
    R::ERROR_FEATURE_NOT_PRESENT
}

unsafe extern "system" fn create_graphics(
    _d: u64,
    _cache: u64,
    n: u32,
    _infos: *const c_void,
    _a: Callbacks,
    out: *mut u64,
) -> R {
    ptr::write_bytes(out, 0, n as usize);
    R::ERROR_FEATURE_NOT_PRESENT
}

macro_rules! functions {
    ($($name:literal => $f:expr,)*) => {
        fn find(name: &str) -> *const c_void {
            match name {
                $($name => $f as *const c_void,)*
                _ => ptr::null(),
            }
        }
    };
}

functions! {
    "vkEnumerateInstanceVersion" => instance_version,
    "vkEnumerateInstanceExtensionProperties" => instance_extensions,
    "vkEnumerateInstanceLayerProperties" => instance_layers,
    "vkCreateInstance" => create_instance,
    "vkDestroyInstance" => destroy_instance,
    "vkGetInstanceProcAddr" => vk_icdGetInstanceProcAddr,
    "vkGetDeviceProcAddr" => device_function,
    "vkEnumeratePhysicalDevices" => physical_devices,
    "vkEnumeratePhysicalDeviceGroups" => physical_device_groups,
    "vkEnumerateDeviceExtensionProperties" => device_extensions,
    "vkEnumerateDeviceLayerProperties" => device_layers,
    "vkGetPhysicalDeviceProperties" => properties,
    "vkGetPhysicalDeviceProperties2" => properties2,
    "vkGetPhysicalDeviceFeatures" => features,
    "vkGetPhysicalDeviceFeatures2" => features2,
    "vkGetPhysicalDeviceMemoryProperties" => memory_properties,
    "vkGetPhysicalDeviceMemoryProperties2" => memory_properties2,
    "vkGetPhysicalDeviceQueueFamilyProperties" => queue_families,
    "vkGetPhysicalDeviceQueueFamilyProperties2" => queue_families2,
    "vkGetPhysicalDeviceFormatProperties" => format,
    "vkGetPhysicalDeviceFormatProperties2" => format2,
    "vkGetPhysicalDeviceImageFormatProperties" => image_format,
    "vkGetPhysicalDeviceImageFormatProperties2" => image_format,
    "vkGetPhysicalDeviceSparseImageFormatProperties" => sparse_formats,
    "vkGetPhysicalDeviceSparseImageFormatProperties2" => sparse_formats2,
    "vkGetPhysicalDeviceExternalBufferProperties" => external_buffers,
    "vkGetPhysicalDeviceExternalFenceProperties" => external_fences,
    "vkGetPhysicalDeviceExternalSemaphoreProperties" => external_semaphores,
    "vkGetPhysicalDeviceToolProperties" => device_tools,

    "vkCreateDevice" => create_device,
    "vkDestroyDevice" => destroy_device,
    "vkGetDeviceQueue" => get_queue,
    "vkGetDeviceQueue2" => get_queue2,
    "vkGetDeviceGroupPeerMemoryFeatures" => peer_memory,
    "vkAllocateMemory" => allocate,
    "vkFreeMemory" => free_memory,
    "vkMapMemory" => map,
    "vkUnmapMemory" => nothing,
    "vkFlushMappedMemoryRanges" => success,
    "vkInvalidateMappedMemoryRanges" => success,
    "vkGetDeviceMemoryCommitment" => commitment,
    "vkCreateBuffer" => create_buffer,
    "vkDestroyBuffer" => destroy_buffer,
    "vkGetBufferMemoryRequirements" => requirements,
    "vkGetBufferMemoryRequirements2" => requirements2,
    "vkBindBufferMemory" => bind,
    "vkBindBufferMemory2" => bind2,
    "vkGetBufferDeviceAddress" => no_address,
    "vkGetBufferOpaqueCaptureAddress" => no_address,
    "vkGetDeviceMemoryOpaqueCaptureAddress" => no_address,

    "vkCreateShaderModule" => create_shader,
    "vkDestroyShaderModule" => destroy_shader,
    "vkCreateDescriptorSetLayout" => create_set_layout,
    "vkDestroyDescriptorSetLayout" => destroy_set_layout,
    "vkGetDescriptorSetLayoutSupport" => set_layout_support,
    "vkCreatePipelineLayout" => create_plain,
    "vkDestroyPipelineLayout" => destroy_plain,
    "vkCreateDescriptorPool" => create_pool,
    "vkDestroyDescriptorPool" => destroy_pool,
    "vkResetDescriptorPool" => reset_pool,
    "vkAllocateDescriptorSets" => allocate_sets,
    "vkFreeDescriptorSets" => free_sets,
    "vkUpdateDescriptorSets" => update_sets,
    "vkCreateDescriptorUpdateTemplate" => create_template,
    "vkDestroyDescriptorUpdateTemplate" => destroy_template,
    "vkUpdateDescriptorSetWithTemplate" => update_with_template,
    "vkCreateComputePipelines" => create_pipelines,
    "vkDestroyPipeline" => destroy_pipeline,
    "vkCreatePipelineCache" => create_plain,
    "vkDestroyPipelineCache" => destroy_plain,
    "vkGetPipelineCacheData" => cache_data,
    "vkMergePipelineCaches" => success,

    "vkCreateCommandPool" => create_plain,
    "vkDestroyCommandPool" => destroy_plain,
    "vkResetCommandPool" => success,
    "vkTrimCommandPool" => nothing,
    "vkAllocateCommandBuffers" => allocate_commands,
    "vkFreeCommandBuffers" => free_commands,
    "vkBeginCommandBuffer" => begin,
    "vkEndCommandBuffer" => success,
    "vkResetCommandBuffer" => begin,
    "vkCmdBindPipeline" => cmd_pipeline,
    "vkCmdBindDescriptorSets" => cmd_sets,
    "vkCmdPushConstants" => cmd_push,
    "vkCmdDispatch" => cmd_dispatch,
    "vkCmdDispatchBase" => cmd_dispatch_base,
    "vkCmdCopyBuffer" => cmd_copy,
    "vkCmdFillBuffer" => cmd_fill,
    "vkCmdUpdateBuffer" => cmd_update,
    "vkCmdExecuteCommands" => cmd_execute,
    // The host runs commands in order, each seeing what those before it wrote
    "vkCmdPipelineBarrier" => nothing,
    "vkCmdSetEvent" => nothing,
    "vkCmdResetEvent" => nothing,
    "vkCmdWaitEvents" => nothing,

    "vkQueueSubmit" => submit,
    "vkQueueWaitIdle" => queue_idle,
    "vkDeviceWaitIdle" => device_idle,
    "vkCreateFence" => create_fence,
    "vkDestroyFence" => destroy_fence,
    "vkResetFences" => reset_fences,
    "vkGetFenceStatus" => fence_status,
    "vkWaitForFences" => wait_fences,
    "vkCreateSemaphore" => create_semaphore,
    "vkDestroySemaphore" => destroy_semaphore,
    "vkGetSemaphoreCounterValue" => semaphore_value,
    "vkWaitSemaphores" => wait_semaphores,
    "vkSignalSemaphore" => signal_semaphore,
    "vkCreateEvent" => create_plain,
    "vkDestroyEvent" => destroy_plain,
    "vkSetEvent" => success,
    "vkResetEvent" => success,
    "vkGetEventStatus" => event_status,

    "vkCreateQueryPool" => create_plain,
    "vkDestroyQueryPool" => destroy_plain,
    "vkGetQueryPoolResults" => query_results,
    "vkResetQueryPool" => nothing,
    "vkCmdResetQueryPool" => nothing,
    "vkCmdBeginQuery" => nothing,
    "vkCmdEndQuery" => nothing,
    "vkCmdWriteTimestamp" => nothing,
    "vkCmdCopyQueryPoolResults" => nothing,
    "vkCreateImage" => create_unsupported,
    "vkDestroyImage" => nothing,
    "vkCreateImageView" => create_unsupported,
    "vkDestroyImageView" => nothing,
    "vkCreateBufferView" => create_unsupported,
    "vkDestroyBufferView" => nothing,
    "vkCreateSampler" => create_unsupported,
    "vkDestroySampler" => nothing,
    "vkCreateSamplerYcbcrConversion" => create_unsupported,
    "vkDestroySamplerYcbcrConversion" => nothing,
    "vkCreateRenderPass" => create_unsupported,
    "vkCreateRenderPass2" => create_unsupported,
    "vkDestroyRenderPass" => nothing,
    "vkCreateFramebuffer" => create_unsupported,
    "vkDestroyFramebuffer" => nothing,
    "vkCreateGraphicsPipelines" => create_graphics,
    "vkQueueBindSparse" => image_format,
}

/// A function by its name, or by the name it had before it was made part of Vulkan itself.
unsafe fn function(name: *const c_char) -> *const c_void {
    let name = CStr::from_ptr(name).to_string_lossy();
    let f = find(&name);
    if !f.is_null() {
        return f;
    }
    let f = name.strip_suffix("KHR").map_or(ptr::null(), find);
    if f.is_null() && std::env::var_os("ARMLESS_VK_LOG").is_some() {
        eprintln!("armless-vulkan: asked for {name}, which this driver does not have");
    }
    f
}

unsafe extern "system" fn device_function(_d: u64, name: *const c_char) -> *const c_void {
    function(name)
}

/// What the loader asks for every function of this driver.
#[no_mangle]
pub unsafe extern "system" fn vk_icdGetInstanceProcAddr(
    _i: u64,
    name: *const c_char,
) -> *const c_void {
    function(name)
}

/// The loader and the driver agree on how they speak: version 5, without surfaces of our own.
#[no_mangle]
pub unsafe extern "system" fn vk_icdNegotiateLoaderICDInterfaceVersion(v: *mut u32) -> R {
    *v = (*v).min(5);
    R::SUCCESS
}
