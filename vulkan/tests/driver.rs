//! The driver as a program uses it, through ash, against a real GPU: armless-gpu's host on wgpu,
//! or whatever `ARMLESS_GPU` names, such as armless-gpu.js on Dawn (tests/js/gpu-server.mjs).
//! Both have to give the same answers, which are worked out here on the CPU.
//!
//! No adapter skips these, unless ARMLESS_GPU_TEST_REQUIRE is set. The shaders are
//! tests/shaders/*.comp, compiled with `glslangValidator -V --target-env vulkan1.2`.

use std::net::TcpListener;
use std::sync::{Arc, OnceLock};

use armless_gpu::server::{Duplex, Gpu, Limits};
use ash::vk;

const SQUARE: &[u8] = include_bytes!("shaders/square.spv");
const SMALL: &[u8] = include_bytes!("shaders/small.spv");
const SHARED: &[u8] = include_bytes!("shaders/shared.spv");
const SKIPS: &[u8] = include_bytes!("shaders/skips.spv");
const SHIFT: &[u8] = include_bytes!("shaders/shift.spv");

const LAYOUT: &[u8] = include_bytes!("shaders/layout.spv");
const ATOMICS: &[u8] = include_bytes!("shaders/atomics.spv");
const NUMBERS: &[u8] = include_bytes!("shaders/numbers.spv");

const LOCAL: u32 = 0;
const HOST: u32 = 1;

/// Whether there is a GPU, served to the driver from here on.
fn gpu() -> bool {
    static SERVED: OnceLock<bool> = OnceLock::new();
    *SERVED.get_or_init(|| {
        if std::env::var_os("ARMLESS_GPU").is_some() {
            return true;
        }
        // Each test is a connection or two
        let limits = Limits {
            connections: 64,
            ..Limits::default()
        };
        let Some(gpu) = Gpu::new().map(|g| Arc::new(g.with_limits(limits))) else {
            let required = std::env::var_os("ARMLESS_GPU_TEST_REQUIRE").is_some();
            assert!(
                !required,
                "no GPU adapter, and ARMLESS_GPU_TEST_REQUIRE is set"
            );
            eprintln!("no GPU adapter: skipped");
            return false;
        };
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        std::env::set_var("ARMLESS_GPU", listener.local_addr().unwrap().to_string());
        std::thread::spawn(move || {
            for c in listener.incoming().flatten() {
                let gpu = gpu.clone();
                c.set_nodelay(true).unwrap();
                std::thread::spawn(move || gpu.serve(Duplex(std::io::BufReader::new(&c), &c)));
            }
        });
        true
    })
}

struct Vulkan {
    instance: ash::Instance,
    gpu: vk::PhysicalDevice,
    d: ash::Device,
    queue: vk::Queue,
    pool: vk::CommandPool,
    sets: vk::DescriptorPool,
}

/// A buffer with memory of its own; mapped, if that is the host's.
#[derive(Clone, Copy)]
struct Buffer {
    b: vk::Buffer,
    p: *mut u8,
    bytes: usize,
}

impl Buffer {
    fn put(&self, v: &[u8]) {
        assert!(v.len() <= self.bytes);
        // SAFETY: the memory is mapped, that long, and the GPU does not use it now
        unsafe { std::ptr::copy_nonoverlapping(v.as_ptr(), self.p, v.len()) }
    }
    fn get(&self) -> Vec<u8> {
        // SAFETY: as above
        unsafe { std::slice::from_raw_parts(self.p, self.bytes).to_vec() }
    }
    fn words(&self) -> Vec<u32> {
        self.get()
            .as_chunks::<4>()
            .0
            .iter()
            .map(|b| u32::from_le_bytes(*b))
            .collect()
    }
}

fn bytes(v: &[u32]) -> Vec<u8> {
    v.iter().flat_map(|x| x.to_le_bytes()).collect()
}

/// A shader and how it is made into a pipeline: its storage buffers are bindings 0, 1, ...
struct Shader<'a> {
    code: &'a [u8],
    buffers: u32,
    kind: vk::DescriptorType,
    constants: &'a [u32],
}

impl<'a> Shader<'a> {
    fn new(code: &'a [u8], buffers: u32) -> Self {
        Shader {
            code,
            buffers,
            kind: vk::DescriptorType::STORAGE_BUFFER,
            constants: &[],
        }
    }
}

struct Pipeline {
    p: vk::Pipeline,
    layout: vk::PipelineLayout,
    set: vk::DescriptorSetLayout,
    kind: vk::DescriptorType,
}

// SAFETY, for all of the unsafe blocks below: the tests keep to Vulkan's rules for valid use, with
// every object made before it is used, and freed (with the process) after.
impl Vulkan {
    fn open() -> Option<Vulkan> {
        if !gpu() {
            return None;
        }
        unsafe {
            let entry = ash::Entry::from_static_fn(ash::StaticFn {
                get_instance_proc_addr: std::mem::transmute::<
                    *const (),
                    vk::PFN_vkGetInstanceProcAddr,
                >(
                    vulkan_armless::vk_icdGetInstanceProcAddr as *const ()
                ),
            });
            let instance = entry.create_instance(&Default::default(), None).unwrap();
            let gpu = instance.enumerate_physical_devices().unwrap()[0];
            let one = [1.0];
            let queues = [vk::DeviceQueueCreateInfo::default().queue_priorities(&one)];
            let info = vk::DeviceCreateInfo::default().queue_create_infos(&queues);
            let d = instance.create_device(gpu, &info, None).unwrap();
            let queue = d.get_device_queue(0, 0);
            let pool = d.create_command_pool(&Default::default(), None).unwrap();
            let sets = d.create_descriptor_pool(&Default::default(), None).unwrap();
            Some(Vulkan {
                instance,
                gpu,
                d,
                queue,
                pool,
                sets,
            })
        }
    }

    fn buffer(&self, bytes: usize, memory: u32) -> Buffer {
        unsafe {
            let usage = vk::BufferUsageFlags::STORAGE_BUFFER
                | vk::BufferUsageFlags::TRANSFER_SRC
                | vk::BufferUsageFlags::TRANSFER_DST;
            let info = vk::BufferCreateInfo::default()
                .size(bytes as u64)
                .usage(usage);
            let b = self.d.create_buffer(&info, None).unwrap();
            let size = self.d.get_buffer_memory_requirements(b).size;
            let info = vk::MemoryAllocateInfo::default()
                .allocation_size(size)
                .memory_type_index(memory);
            let m = self.d.allocate_memory(&info, None).unwrap();
            self.d.bind_buffer_memory(b, m, 0).unwrap();
            let p = match memory {
                HOST => self
                    .d
                    .map_memory(m, 0, vk::WHOLE_SIZE, Default::default())
                    .unwrap()
                    .cast(),
                _ => std::ptr::null_mut(),
            };
            Buffer { b, p, bytes }
        }
    }

    fn pipeline(&self, s: &Shader) -> Pipeline {
        unsafe {
            let code = ash::util::read_spv(&mut std::io::Cursor::new(s.code)).unwrap();
            let module = self
                .d
                .create_shader_module(&vk::ShaderModuleCreateInfo::default().code(&code), None)
                .unwrap();
            let binding = |k| {
                let b = vk::DescriptorSetLayoutBinding::default()
                    .binding(k)
                    .descriptor_type(s.kind);
                b.descriptor_count(1)
                    .stage_flags(vk::ShaderStageFlags::COMPUTE)
            };
            let bindings: Vec<_> = (0..s.buffers).map(binding).collect();
            let info = vk::DescriptorSetLayoutCreateInfo::default().bindings(&bindings);
            let set = self.d.create_descriptor_set_layout(&info, None).unwrap();
            let push = [vk::PushConstantRange::default()
                .size(64)
                .stage_flags(vk::ShaderStageFlags::COMPUTE)];
            let info = vk::PipelineLayoutCreateInfo::default();
            let layout = info
                .set_layouts(std::slice::from_ref(&set))
                .push_constant_ranges(&push);
            let layout = self.d.create_pipeline_layout(&layout, None).unwrap();
            let entry = |k| vk::SpecializationMapEntry {
                constant_id: k,
                offset: k * 4,
                size: 4,
            };
            let entries: Vec<_> = (0..s.constants.len() as u32).map(entry).collect();
            let data = bytes(s.constants);
            let special = vk::SpecializationInfo::default()
                .map_entries(&entries)
                .data(&data);
            let stage =
                vk::PipelineShaderStageCreateInfo::default().stage(vk::ShaderStageFlags::COMPUTE);
            let stage = stage
                .module(module)
                .name(c"main")
                .specialization_info(&special);
            let info = [vk::ComputePipelineCreateInfo::default()
                .stage(stage)
                .layout(layout)];
            let p = self
                .d
                .create_compute_pipelines(vk::PipelineCache::null(), &info, None)
                .unwrap()[0];
            Pipeline {
                p,
                layout,
                set,
                kind: s.kind,
            }
        }
    }

    /// A set of whole buffers, or parts: each a buffer, from, bytes.
    fn set(&self, p: &Pipeline, buffers: &[(Buffer, u64, u64)]) -> vk::DescriptorSet {
        unsafe {
            let info = vk::DescriptorSetAllocateInfo::default().descriptor_pool(self.sets);
            let set = self
                .d
                .allocate_descriptor_sets(&info.set_layouts(&[p.set]))
                .unwrap()[0];
            for (k, (b, at, n)) in buffers.iter().enumerate() {
                let info = [vk::DescriptorBufferInfo {
                    buffer: b.b,
                    offset: *at,
                    range: *n,
                }];
                let w = vk::WriteDescriptorSet::default()
                    .dst_set(set)
                    .dst_binding(k as u32);
                self.d
                    .update_descriptor_sets(&[w.descriptor_type(p.kind).buffer_info(&info)], &[]);
            }
            set
        }
    }

    /// Records commands, runs them and waits.
    fn run(&self, record: impl FnOnce(vk::CommandBuffer)) {
        unsafe {
            let info = vk::CommandBufferAllocateInfo::default()
                .command_pool(self.pool)
                .command_buffer_count(1);
            let c = self.d.allocate_command_buffers(&info).unwrap();
            self.d
                .begin_command_buffer(c[0], &Default::default())
                .unwrap();
            record(c[0]);
            self.d.end_command_buffer(c[0]).unwrap();
            let fence = self.d.create_fence(&Default::default(), None).unwrap();
            self.d
                .queue_submit(
                    self.queue,
                    &[vk::SubmitInfo::default().command_buffers(&c)],
                    fence,
                )
                .unwrap();
            self.d
                .wait_for_fences(&[fence], true, 30_000_000_000)
                .unwrap();
            self.d.destroy_fence(fence, None);
        }
    }

    fn dispatch(
        &self,
        c: vk::CommandBuffer,
        p: &Pipeline,
        set: vk::DescriptorSet,
        offsets: &[u32],
        push: &[u32],
        groups: u32,
    ) {
        let point = vk::PipelineBindPoint::COMPUTE;
        unsafe {
            self.d.cmd_bind_pipeline(c, point, p.p);
            self.d
                .cmd_bind_descriptor_sets(c, point, p.layout, 0, &[set], offsets);
            if !push.is_empty() {
                self.d.cmd_push_constants(
                    c,
                    p.layout,
                    vk::ShaderStageFlags::COMPUTE,
                    0,
                    &bytes(push),
                );
            }
            self.d.cmd_dispatch(c, groups, 1, 1);
        }
    }
}

fn whole(b: Buffer) -> (Buffer, u64, u64) {
    (b, 0, vk::WHOLE_SIZE)
}

#[test]
fn it_is_one_gpu_with_a_queue_for_compute() {
    let Some(v) = Vulkan::open() else { return };
    unsafe {
        let p = v.instance.get_physical_device_properties(v.gpu);
        assert!(!p.device_name_as_c_str().unwrap().is_empty());
        assert_eq!(p.api_version, vk::API_VERSION_1_2);
        assert!(p.limits.max_compute_work_group_invocations >= 128);
        let q = v
            .instance
            .get_physical_device_queue_family_properties(v.gpu);
        assert!(q.len() == 1 && q[0].queue_flags.contains(vk::QueueFlags::COMPUTE));
        // Older programs ask for a function by the name of the extension it came with
        let f = v
            .instance
            .get_device_proc_addr(v.d.handle(), c"vkGetBufferMemoryRequirements2KHR".as_ptr());
        assert!(f.is_some());
        assert!(v
            .instance
            .get_device_proc_addr(v.d.handle(), c"vkNoSuchThing".as_ptr())
            .is_none());
    }
}

#[test]
fn constants_and_push_constants_reach_the_shader() {
    let Some(v) = Vulkan::open() else { return };
    let n = 1000;
    let (a, b) = (v.buffer(n * 4, HOST), v.buffer(n * 4, HOST));
    let input: Vec<u32> = (0..n as u32).collect();
    a.put(&bytes(&input));
    // Items in a workgroup, and what each square is multiplied by
    let p = v.pipeline(&Shader {
        constants: &[32, 3],
        ..Shader::new(SQUARE, 2)
    });
    let set = v.set(&p, &[whole(a), whole(b)]);
    v.run(|c| v.dispatch(c, &p, set, &[], &[n as u32 - 1, 5], 32));
    let mut want: Vec<u32> = input.iter().map(|x| x * x * 3 + 5).collect();
    want[n - 1] = 0;
    assert_eq!(b.words(), want);
}

#[test]
fn numbers_of_8_and_16_bits_in_buffers() {
    let Some(v) = Vulkan::open() else { return };
    let n = 256;
    let at = [n, n * 2, n * 2, n].map(|bytes| v.buffer(bytes, HOST));
    let a: Vec<u8> = (0..n).map(|x| x as u8).collect();
    let b: Vec<u16> = (0..n).map(|x| (x * 257) as u16).collect();
    at[0].put(&a);
    at[1].put(&b.iter().flat_map(|x| x.to_le_bytes()).collect::<Vec<_>>());
    let p = v.pipeline(&Shader::new(SMALL, 4));
    let set = v.set(&p, &at.map(whole));
    v.run(|c| v.dispatch(c, &p, set, &[], &[], 4));
    let c: Vec<u8> = a
        .iter()
        .flat_map(|x| (*x as i8 as i16 * 3 - 7).to_le_bytes())
        .collect();
    assert_eq!(at[2].get(), c);
    assert_eq!(
        at[3].get(),
        b.iter().map(|x| (x >> 4) as u8).collect::<Vec<_>>()
    );
}

#[test]
fn a_group_shares_memory_and_waits_at_a_barrier() {
    let Some(v) = Vulkan::open() else { return };
    let groups = 16;
    let (a, b) = (v.buffer(groups * 256, HOST), v.buffer(4 + groups * 4, HOST));
    let input: Vec<u32> = (0..groups as u32 * 64).map(|x| x * 7).collect();
    a.put(&bytes(&input));
    let p = v.pipeline(&Shader::new(SHARED, 2));
    let set = v.set(&p, &[whole(a), whole(b)]);
    v.run(|c| v.dispatch(c, &p, set, &[], &[], groups as u32));
    let sums: Vec<u32> = input
        .chunks(64)
        .map(|g| g.iter().map(|x| x + 1).sum())
        .collect();
    let got = b.words();
    assert_eq!(got[0], sums.iter().sum::<u32>());
    assert_eq!(got[1..], sums);
}

/// Some of a group skip the rest of a loop's round and are back for the next one's barrier.
#[test]
fn a_barrier_in_a_loop_whose_rounds_end_early_for_some() {
    let Some(v) = Vulkan::open() else { return };
    let (a, b) = (v.buffer(4, HOST), v.buffer(8 * 4, HOST));
    let (rows, rounds) = (6, 4);
    a.put(&bytes(&[rows]));
    let p = v.pipeline(&Shader::new(SKIPS, 2));
    let set = v.set(&p, &[whole(a), whole(b)]);
    v.run(|c| v.dispatch(c, &p, set, &[], &[rounds], 1));
    let sum = |at: u32| -> u32 {
        let round = |r: u32| match at {
            _ if at >= rows => 1000,
            0 if r == 1 => 0,
            _ => r * 10 + (at + 1) % rows + (0..at).filter(|k| *k != 1).count() as u32 * 100_000,
        };
        (0..rounds).map(round).sum()
    };
    assert_eq!(b.words(), (0..8).map(sum).collect::<Vec<_>>());
}

/// WebGPU refuses memory bound twice where one side may write: the driver gives the shader a copy.
#[test]
fn one_buffer_bound_to_read_and_to_write() {
    let Some(v) = Vulkan::open() else { return };
    let (a, c) = (v.buffer(256, HOST), v.buffer(256, HOST));
    let input: Vec<u32> = (0..64).collect();
    a.put(&bytes(&input));
    c.put(&bytes(&[1; 64]));
    let p = v.pipeline(&Shader::new(SHIFT, 3));
    // c = a + c, reading c through a binding of its own
    let set = v.set(&p, &[whole(c), whole(a), whole(c)]);
    v.run(|cmd| v.dispatch(cmd, &p, set, &[], &[], 1));
    assert_eq!(c.words(), input.iter().map(|x| x + 1).collect::<Vec<_>>());
}

#[test]
fn offsets_given_as_a_set_is_bound() {
    let Some(v) = Vulkan::open() else { return };
    let (a, b) = (v.buffer(1024, HOST), v.buffer(1024, HOST));
    a.put(&bytes(&(0..256).collect::<Vec<u32>>()));
    let p = v.pipeline(&Shader {
        kind: vk::DescriptorType::STORAGE_BUFFER_DYNAMIC,
        constants: &[64, 1],
        ..Shader::new(SQUARE, 2)
    });
    let set = v.set(&p, &[(a, 0, 256), (b, 0, 256)]);
    v.run(|c| v.dispatch(c, &p, set, &[512, 256], &[64, 0], 1));
    let want = (0..256u32).map(|i| if (64..128).contains(&i) { (i + 64) * (i + 64) } else { 0 });
    assert_eq!(b.words(), want.collect::<Vec<_>>());
}

#[test]
fn copies_fills_and_updates_in_the_order_recorded() {
    let Some(v) = Vulkan::open() else { return };
    let (a, gpu, b) = (
        v.buffer(4096, HOST),
        v.buffer(4096, LOCAL),
        v.buffer(4096, HOST),
    );
    a.put(&bytes(&(0..1024).collect::<Vec<u32>>()));
    v.run(|c| unsafe {
        let part = |src_offset, dst_offset, size| vk::BufferCopy {
            src_offset,
            dst_offset,
            size,
        };
        v.d.cmd_copy_buffer(c, a.b, gpu.b, &[part(0, 0, 4096)]);
        v.d.cmd_fill_buffer(c, gpu.b, 1024, 1024, 7);
        v.d.cmd_update_buffer(c, gpu.b, 2048, &bytes(&[9, 9]));
        // Within one buffer
        v.d.cmd_copy_buffer(c, gpu.b, gpu.b, &[part(0, 3072, 512)]);
        v.d.cmd_copy_buffer(c, gpu.b, b.b, &[part(0, 0, 4096)]);
        // Recorded last: what b was given is from before
        v.d.cmd_fill_buffer(c, gpu.b, 0, vk::WHOLE_SIZE, 1);
    });
    let mut want: Vec<u32> = (0..1024).collect();
    want[256..512].fill(7);
    want[512..514].fill(9);
    want.copy_within(0..128, 768);
    assert_eq!(b.words(), want);
}

/// Memory stays mapped: what the program writes between two runs reaches the second, and what it
/// did not touch keeps what the GPU wrote.
#[test]
fn mapped_memory_goes_both_ways() {
    let Some(v) = Vulkan::open() else { return };
    let n = 4096;
    let (a, b) = (v.buffer(n * 4, HOST), v.buffer(n * 4, HOST));
    let p = v.pipeline(&Shader {
        constants: &[64, 1],
        ..Shader::new(SQUARE, 2)
    });
    let set = v.set(&p, &[whole(a), whole(b)]);
    for round in 1..5u32 {
        a.put(&bytes(&[round; 10]));
        v.run(|c| v.dispatch(c, &p, set, &[], &[n as u32, round], 64));
        let want = (0..n).map(|i| round + if i < 10 { round * round } else { 0 });
        assert_eq!(b.words(), want.collect::<Vec<_>>(), "round {round}");
    }
}

#[test]
fn a_wait_ends_in_time_and_a_timeline_counts_up() {
    let Some(v) = Vulkan::open() else { return };
    unsafe {
        let fence = v.d.create_fence(&Default::default(), None).unwrap();
        assert_eq!(
            v.d.wait_for_fences(&[fence], true, 1_000_000),
            Err(vk::Result::TIMEOUT)
        );
        let mut kind = vk::SemaphoreTypeCreateInfo::default()
            .semaphore_type(vk::SemaphoreType::TIMELINE)
            .initial_value(3);
        let s =
            v.d.create_semaphore(
                &vk::SemaphoreCreateInfo::default().push_next(&mut kind),
                None,
            )
            .unwrap();
        assert_eq!(v.d.get_semaphore_counter_value(s), Ok(3));
        let (all, four) = ([s], [4]);
        let wait = vk::SemaphoreWaitInfo::default()
            .semaphores(&all)
            .values(&four);
        assert_eq!(
            v.d.wait_semaphores(&wait, 1_000_000),
            Err(vk::Result::TIMEOUT)
        );
        let mut values = vk::TimelineSemaphoreSubmitInfo::default().signal_semaphore_values(&four);
        let submit = vk::SubmitInfo::default()
            .signal_semaphores(&all)
            .push_next(&mut values);
        v.d.queue_submit(v.queue, &[submit], fence).unwrap();
        v.d.wait_semaphores(&wait, u64::MAX).unwrap();
        v.d.wait_for_fences(&[fence], true, u64::MAX).unwrap();
        assert_eq!(v.d.get_semaphore_counter_value(s), Ok(4));
    }
}

type Kind = vk::DescriptorType;
/// Descriptor sets: each its number and its bindings, of a kind and of so many buffers.
type Sets<'a> = &'a [(u32, &'a [(u32, Kind, &'a [Buffer])])];

impl Vulkan {
    /// Runs one workgroup of a shader whose sets are not just set 0's storage buffers.
    fn run_with(&self, code: &[u8], sets: Sets) {
        unsafe {
            let last = sets.iter().map(|s| s.0).max().unwrap();
            let mut layouts = vec![];
            for n in 0..=last {
                let set = sets.iter().find(|s| s.0 == n).map_or(&[][..], |s| s.1);
                let bindings: Vec<_> = set
                    .iter()
                    .map(|(b, kind, buffers)| {
                        vk::DescriptorSetLayoutBinding::default()
                            .binding(*b)
                            .descriptor_type(*kind)
                            .descriptor_count(buffers.len() as u32)
                            .stage_flags(vk::ShaderStageFlags::COMPUTE)
                    })
                    .collect();
                let info = vk::DescriptorSetLayoutCreateInfo::default().bindings(&bindings);
                layouts.push(self.d.create_descriptor_set_layout(&info, None).unwrap());
            }
            let info = vk::PipelineLayoutCreateInfo::default().set_layouts(&layouts);
            let layout = self.d.create_pipeline_layout(&info, None).unwrap();
            let code = ash::util::read_spv(&mut std::io::Cursor::new(code)).unwrap();
            let info = vk::ShaderModuleCreateInfo::default().code(&code);
            let module = self.d.create_shader_module(&info, None).unwrap();
            let stage = vk::PipelineShaderStageCreateInfo::default()
                .stage(vk::ShaderStageFlags::COMPUTE)
                .module(module)
                .name(c"main");
            let info = [vk::ComputePipelineCreateInfo::default()
                .stage(stage)
                .layout(layout)];
            let p = self
                .d
                .create_compute_pipelines(vk::PipelineCache::null(), &info, None)
                .unwrap()[0];
            let info = vk::DescriptorSetAllocateInfo::default()
                .descriptor_pool(self.sets)
                .set_layouts(&layouts);
            let made = self.d.allocate_descriptor_sets(&info).unwrap();
            for (n, bindings) in sets {
                for (b, kind, buffers) in *bindings {
                    let info: Vec<_> = buffers
                        .iter()
                        .map(|b| vk::DescriptorBufferInfo {
                            buffer: b.b,
                            offset: 0,
                            range: vk::WHOLE_SIZE,
                        })
                        .collect();
                    let w = vk::WriteDescriptorSet::default()
                        .dst_set(made[*n as usize])
                        .dst_binding(*b)
                        .descriptor_type(*kind)
                        .buffer_info(&info);
                    self.d.update_descriptor_sets(&[w], &[]);
                }
            }
            self.run(|c| {
                let point = vk::PipelineBindPoint::COMPUTE;
                self.d.cmd_bind_pipeline(c, point, p);
                self.d
                    .cmd_bind_descriptor_sets(c, point, layout, 0, &made, &[]);
                self.d.cmd_dispatch(c, 1, 1, 1);
            });
        }
    }
}

#[test]
fn layouts_wgsl_cannot_say_and_arrays_of_buffers() {
    let Some(v) = Vulkan::open() else { return };
    let (u, o) = (v.buffer(112, HOST), v.buffer(108, HOST));
    let many = [v.buffer(16, HOST), v.buffer(24, HOST)];
    let f = |x: f32| x.to_bits();
    let mut input = vec![0; 28];
    for i in 0..4 {
        input[i * 4] = 10 + i as u32;
    }
    // By rows: 1 2 3, 4 5 6
    input[16..19].copy_from_slice(&[1.0, 2.0, 3.0].map(f));
    input[20..23].copy_from_slice(&[4.0, 5.0, 6.0].map(f));
    input[24..28].copy_from_slice(&[7.0, 8.0, 9.0, 0.5].map(f));
    u.put(&bytes(&input));
    many[0].put(&bytes(&[0, 0, 0, 4]));
    many[1].put(&bytes(&[0, 0, 0, 2, 0, 0]));
    v.run_with(
        LAYOUT,
        &[
            (
                0,
                &[
                    (0, Kind::UNIFORM_BUFFER, &[u]),
                    (1, Kind::STORAGE_BUFFER, &[o]),
                ],
            ),
            (5, &[(7, Kind::STORAGE_BUFFER, &many)]),
        ],
    );
    let got = o.words();
    assert_eq!(got[0..3], [2.0, 4.0, 6.0].map(f));
    assert_eq!(got[4..7], [8.0, 10.0, 13.0].map(f));
    assert_eq!([got[8], got[12], got[16], got[20]], [13, 12, 11, 10]);
    assert_eq!(got[24..27], [f(9.5), 402, 6]);
}

#[test]
fn operations_wgsl_has_otherwise_or_not_at_all() {
    let Some(v) = Vulkan::open() else { return };
    let (a, b) = (v.buffer(32, HOST), v.buffer(48, HOST));
    let (x, y) = (-123_456_789i32, 987_654_321i32);
    let floats = [f32::NAN, f32::INFINITY, -12.0, 0.0].map(f32::to_bits);
    let mut input = vec![x as u32, y as u32, 40, 0];
    input.extend(floats);
    a.put(&bytes(&input));
    v.run_with(
        NUMBERS,
        &[(
            0,
            &[
                (0, Kind::STORAGE_BUFFER, &[a]),
                (1, Kind::STORAGE_BUFFER, &[b]),
            ],
        )],
    );
    let product = x as i64 * y as i64;
    let (sum, carry) = (x as u32).overflowing_add(x as u32);
    assert_eq!(
        b.words(),
        [
            (product >> 32) as u32,
            product as u32,
            sum,
            carry as u32,
            x.count_ones(),
            3,
            1 + 2,
            (-0.75f32).to_bits(),
            4,
            (-1f32).to_bits(),
            84f32.to_bits(),
            (-36f32).to_bits(),
        ]
    );
}

#[test]
fn atomic_operations_know_a_sign() {
    let Some(v) = Vulkan::open() else { return };
    let (a, b) = (v.buffer(64, HOST), v.buffer(20, HOST));
    let input: Vec<i8> = (0..64).map(|i| 20 - 2 * i as i8).collect();
    a.put(&input.iter().map(|x| *x as u8).collect::<Vec<_>>());
    b.put(&[0; 20]);
    v.run_with(
        ATOMICS,
        &[(
            0,
            &[
                (0, Kind::STORAGE_BUFFER, &[a]),
                (1, Kind::STORAGE_BUFFER, &[b]),
            ],
        )],
    );
    let all: Vec<i32> = input.iter().map(|x| *x as i32 * 3).collect();
    let (least, sum) = (*all.iter().min().unwrap(), all.iter().sum::<i32>());
    let most_unsigned = all.iter().map(|x| *x as u32).max().unwrap();
    assert_eq!(
        b.words(),
        [least as u32, 60, sum as u32, most_unsigned, 10 >> 1]
    );
}

/// Work handed in before what it waits for, which the program itself says has come.
#[test]
fn work_waits_for_the_program() {
    let Some(v) = Vulkan::open() else { return };
    unsafe {
        let mut kind =
            vk::SemaphoreTypeCreateInfo::default().semaphore_type(vk::SemaphoreType::TIMELINE);
        let info = vk::SemaphoreCreateInfo::default().push_next(&mut kind);
        let s = [v.d.create_semaphore(&info, None).unwrap()];
        let b = v.buffer(4, HOST);
        b.put(&[0; 4]);
        let info = vk::CommandBufferAllocateInfo::default()
            .command_pool(v.pool)
            .command_buffer_count(1);
        let c = v.d.allocate_command_buffers(&info).unwrap();
        v.d.begin_command_buffer(c[0], &Default::default()).unwrap();
        v.d.cmd_fill_buffer(c[0], b.b, 0, 4, 7);
        v.d.end_command_buffer(c[0]).unwrap();
        let (one, two) = ([1], [2]);
        let mut values = vk::TimelineSemaphoreSubmitInfo::default()
            .wait_semaphore_values(&one)
            .signal_semaphore_values(&two);
        let submit = vk::SubmitInfo::default()
            .wait_semaphores(&s)
            .wait_dst_stage_mask(&[vk::PipelineStageFlags::TRANSFER])
            .command_buffers(&c)
            .signal_semaphores(&s)
            .push_next(&mut values);
        v.d.queue_submit(v.queue, &[submit], vk::Fence::null())
            .unwrap();
        let wait = vk::SemaphoreWaitInfo::default().semaphores(&s).values(&two);
        assert_eq!(
            v.d.wait_semaphores(&wait, 5_000_000),
            Err(vk::Result::TIMEOUT)
        );
        assert_eq!(b.words(), [0]);
        let signal = vk::SemaphoreSignalInfo::default().semaphore(s[0]).value(1);
        v.d.signal_semaphore(&signal).unwrap();
        v.d.wait_semaphores(&wait, 30_000_000_000).unwrap();
        assert_eq!(b.words(), [7]);
    }
}

/// Two buffers in one piece of memory, copies of any number of bytes from anywhere, and a dispatch
/// whose size is in a buffer.
#[test]
fn memory_is_shared_and_copied_by_the_byte() {
    let Some(v) = Vulkan::open() else { return };
    unsafe {
        let usage = vk::BufferUsageFlags::STORAGE_BUFFER;
        let info = vk::BufferCreateInfo::default().size(1024).usage(usage);
        let two = [(); 2].map(|()| v.d.create_buffer(&info, None).unwrap());
        let info = vk::MemoryAllocateInfo::default()
            .allocation_size(4096)
            .memory_type_index(LOCAL);
        let m = v.d.allocate_memory(&info, None).unwrap();
        v.d.bind_buffer_memory(two[0], m, 0).unwrap();
        v.d.bind_buffer_memory(two[1], m, 512).unwrap();
        let (a, b) = (v.buffer(64, HOST), v.buffer(64, HOST));
        a.put(&(0..64).collect::<Vec<u8>>());
        b.put(&[255; 64]);
        v.run(|c| {
            let part = |src_offset, dst_offset, size| vk::BufferCopy {
                src_offset,
                dst_offset,
                size,
            };
            v.d.cmd_copy_buffer(c, a.b, two[0], &[part(3, 512 + 1, 21)]);
            v.d.cmd_copy_buffer(c, two[1], b.b, &[part(1, 6, 21)]);
            v.d.cmd_copy_buffer(c, a.b, b.b, &[part(0, 32, 5)]);
        });
        let mut want = [255; 64];
        want[6..27].copy_from_slice(&(3..24).collect::<Vec<u8>>());
        want[32..37].copy_from_slice(&[0, 1, 2, 3, 4]);
        assert_eq!(b.get(), want);

        let n = v.buffer(12, HOST);
        n.put(&bytes(&[2, 1, 1]));
        let p = v.pipeline(&Shader {
            constants: &[8, 1],
            ..Shader::new(SQUARE, 2)
        });
        let (a, b) = (v.buffer(128, HOST), v.buffer(128, HOST));
        a.put(&bytes(&[3; 32]));
        let set = v.set(&p, &[whole(a), whole(b)]);
        v.run(|c| {
            v.dispatch(c, &p, set, &[], &[32, 0], 0);
            v.d.cmd_dispatch_indirect(c, n.b, 0);
        });
        let want = (0..32).map(|i| if i < 16 { 9 } else { 0 });
        assert_eq!(b.words(), want.collect::<Vec<_>>());
    }
}

/// Only what a submission uses is looked at for the program's changes: one written before a
/// submission that does not use it still reaches the one that does.
#[test]
fn what_the_program_wrote_reaches_the_submission_that_uses_it() {
    let Some(v) = Vulkan::open() else { return };
    let [a, b, other, c] = [0; 4].map(|_| v.buffer(8192, HOST));
    let copy = |from: Buffer, to: Buffer| {
        let whole = [vk::BufferCopy::default().size(8192)];
        v.run(|c| unsafe { v.d.cmd_copy_buffer(c, from.b, to.b, &whole) });
    };
    for turn in 1..4 {
        a.put(&[turn; 8192]);
        copy(other, c);
        copy(a, b);
        assert_eq!(b.get(), [turn; 8192]);
    }
}

/// Two submissions with no wait between them, and in between the program writes beside what the
/// first one wrote, on the same page: neither loses the other's.
#[test]
fn both_sides_write_to_one_page() {
    let Some(v) = Vulkan::open() else { return };
    let (a, b) = (v.buffer(64, HOST), v.buffer(64, HOST));
    unsafe {
        let info = vk::CommandBufferAllocateInfo::default()
            .command_pool(v.pool)
            .command_buffer_count(2);
        let c = v.d.allocate_command_buffers(&info).unwrap();
        for c in &c {
            v.d.begin_command_buffer(*c, &Default::default()).unwrap();
        }
        v.d.cmd_fill_buffer(c[0], a.b, 0, 32, 0x0707_0707);
        v.d.cmd_copy_buffer(c[1], a.b, b.b, &[vk::BufferCopy::default().size(64)]);
        let submit = |c: &vk::CommandBuffer| {
            v.d.end_command_buffer(*c).unwrap();
            let c = [*c];
            let info = [vk::SubmitInfo::default().command_buffers(&c)];
            v.d.queue_submit(v.queue, &info, vk::Fence::null()).unwrap();
        };
        submit(&c[0]);
        std::ptr::write_bytes(a.p.add(32), 9, 32);
        submit(&c[1]);
        v.d.device_wait_idle().unwrap();
    }
    assert_eq!(b.get(), [[7; 32], [9; 32]].concat());
}
