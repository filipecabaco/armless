//! `shade FILE [WIDTH HEIGHT [FRAMES]]` draws a shader with Vulkan, and draws the new one each time
//! the file is saved. It is an ordinary Vulkan program: nothing in it knows of armless or WebGPU.
//!
//! The file has `void mainImage(out vec4 color, in vec2 pixel)`, with `iTime`, `iResolution` and
//! `iMouse`. `glslangValidator` compiles it, a compute shader draws it into a buffer, and each
//! frame goes to stdout: "FRM4", u16 width, u16 height, then RGBA. Messages go to stderr. From
//! stdin comes the pointer: 'm' and two i16 (0 and 0 once it has left), and its end ends the
//! program. The first second's 60 frames are a 60th of a second of the shader's time apart, however
//! long they take, so that two runs draw the same; its time goes on from there with the clock. With
//! FRAMES it draws that many, all of them so.

use std::error::Error;
use std::io::{Read, Write};
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering::Relaxed};
use std::time::{Duration, Instant, SystemTime};

use ash::vk;

const HEAD: &str = "#version 450
layout(local_size_x = 8, local_size_y = 8) in;
layout(std430, binding = 0) writeonly buffer Out_ { uint px_[]; };
layout(push_constant) uniform P_ { vec2 iResolution; float iTime; float iFrame; vec4 iMouse; };
#line 1
";
const TAIL: &str = "
void main() {
  uvec2 p = gl_GlobalInvocationID.xy, r = uvec2(iResolution);
  if (p.x >= r.x || p.y >= r.y) return;
  vec4 c = vec4(0);
  mainImage(c, vec2(p.x, r.y - 1u - p.y) + 0.5);
  px_[p.y * r.x + p.x] = packUnorm4x8(vec4(clamp(c.rgb, 0.0, 1.0), 1.0));
}
";

/// Frames of the first second, the same in each run.
const STEADY: u32 = 60;

/// Where the pointer is (x and y, 16 bits each), and whether stdin has ended.
static POINTER: AtomicU32 = AtomicU32::new(0);
static ENDED: AtomicBool = AtomicBool::new(false);

type Result<T> = std::result::Result<T, Box<dyn Error>>;

/// Vulkan, and what every frame uses.
struct Gpu {
    d: ash::Device,
    queue: vk::Queue,
    layout: vk::PipelineLayout,
    set: vk::DescriptorSet,
    commands: vk::CommandBuffer,
    fence: vk::Fence,
    pixels: *const u8,
    bytes: usize,
}

// SAFETY, for the unsafe blocks below: the calls keep to Vulkan's rules for valid use. Every object
// is made before it is used, none is used by the GPU when it is changed or freed (each frame is
// waited for), and what is never freed goes with the process.
impl Gpu {
    fn open(entry: &ash::Entry, bytes: usize) -> Result<Gpu> {
        unsafe {
            let app = vk::ApplicationInfo::default().api_version(vk::API_VERSION_1_2);
            let info = vk::InstanceCreateInfo::default().application_info(&app);
            let instance = entry.create_instance(&info, None)?;
            let found = instance.enumerate_physical_devices()?;
            let gpu = *found.first().ok_or("Vulkan has no GPU here")?;
            let name = instance.get_physical_device_properties(gpu);
            eprintln!(
                "Vulkan on {}",
                name.device_name_as_c_str()?.to_string_lossy()
            );

            let queues = [vk::DeviceQueueCreateInfo::default().queue_priorities(&[1.0])];
            let info = vk::DeviceCreateInfo::default().queue_create_infos(&queues);
            let d = instance.create_device(gpu, &info, None)?;
            let queue = d.get_device_queue(0, 0);

            // The picture: a buffer the shader writes and this program reads
            let info = vk::BufferCreateInfo::default()
                .size(bytes as u64)
                .usage(vk::BufferUsageFlags::STORAGE_BUFFER);
            let buffer = d.create_buffer(&info, None)?;
            let needs = d.get_buffer_memory_requirements(buffer);
            let types = instance.get_physical_device_memory_properties(gpu);
            let wanted =
                vk::MemoryPropertyFlags::HOST_VISIBLE | vk::MemoryPropertyFlags::HOST_COHERENT;
            let kind = (0..types.memory_type_count)
                .find(|&i| {
                    needs.memory_type_bits & (1 << i) != 0
                        && types.memory_types[i as usize]
                            .property_flags
                            .contains(wanted)
                })
                .ok_or("no memory both the GPU and the program see")?;
            let info = vk::MemoryAllocateInfo::default()
                .allocation_size(needs.size)
                .memory_type_index(kind);
            let memory = d.allocate_memory(&info, None)?;
            d.bind_buffer_memory(buffer, memory, 0)?;
            let pixels = d.map_memory(memory, 0, vk::WHOLE_SIZE, vk::MemoryMapFlags::empty())?;

            let storage = vk::DescriptorType::STORAGE_BUFFER;
            let compute = vk::ShaderStageFlags::COMPUTE;
            let bindings = [vk::DescriptorSetLayoutBinding::default()
                .descriptor_type(storage)
                .descriptor_count(1)
                .stage_flags(compute)];
            let info = vk::DescriptorSetLayoutCreateInfo::default().bindings(&bindings);
            let sets = [d.create_descriptor_set_layout(&info, None)?];
            let push = [vk::PushConstantRange::default()
                .stage_flags(compute)
                .size(32)];
            let info = vk::PipelineLayoutCreateInfo::default()
                .set_layouts(&sets)
                .push_constant_ranges(&push);
            let layout = d.create_pipeline_layout(&info, None)?;
            let sizes = [vk::DescriptorPoolSize::default()
                .ty(storage)
                .descriptor_count(1)];
            let info = vk::DescriptorPoolCreateInfo::default()
                .max_sets(1)
                .pool_sizes(&sizes);
            let pool = d.create_descriptor_pool(&info, None)?;
            let info = vk::DescriptorSetAllocateInfo::default()
                .descriptor_pool(pool)
                .set_layouts(&sets);
            let set = d.allocate_descriptor_sets(&info)?[0];
            let whole = [vk::DescriptorBufferInfo::default()
                .buffer(buffer)
                .range(vk::WHOLE_SIZE)];
            let write = vk::WriteDescriptorSet::default()
                .dst_set(set)
                .descriptor_type(storage)
                .buffer_info(&whole);
            d.update_descriptor_sets(&[write], &[]);

            let info = vk::CommandPoolCreateInfo::default()
                .flags(vk::CommandPoolCreateFlags::RESET_COMMAND_BUFFER);
            let pool = d.create_command_pool(&info, None)?;
            let info = vk::CommandBufferAllocateInfo::default()
                .command_pool(pool)
                .command_buffer_count(1);
            let commands = d.allocate_command_buffers(&info)?[0];
            let fence = d.create_fence(&vk::FenceCreateInfo::default(), None)?;
            Ok(Gpu {
                d,
                queue,
                layout,
                set,
                commands,
                fence,
                pixels: pixels.cast(),
                bytes,
            })
        }
    }

    /// The file as a pipeline, through the GLSL compiler.
    fn pipeline(&self, file: &str) -> Result<vk::Pipeline> {
        let start = Instant::now();
        let (glsl, spirv) = ("/tmp/shade.comp", "/tmp/shade.spv");
        std::fs::write(glsl, [HEAD, &std::fs::read_to_string(file)?, TAIL].concat())?;
        let ran = Command::new("glslangValidator")
            .args(["--quiet", "-V", glsl, "-o", spirv])
            .output()?;
        if !ran.status.success() {
            return Err(format!(
                "it does not compile\n{}",
                String::from_utf8_lossy(&ran.stdout)
            )
            .into());
        }
        let code = ash::util::read_spv(&mut std::fs::File::open(spirv)?)?;
        let compiled = start.elapsed();
        let pipeline = unsafe {
            let module = self
                .d
                .create_shader_module(&vk::ShaderModuleCreateInfo::default().code(&code), None)?;
            let stage = vk::PipelineShaderStageCreateInfo::default()
                .stage(vk::ShaderStageFlags::COMPUTE)
                .module(module)
                .name(c"main");
            let info = vk::ComputePipelineCreateInfo::default()
                .stage(stage)
                .layout(self.layout);
            let made = self
                .d
                .create_compute_pipelines(vk::PipelineCache::null(), &[info], None);
            self.d.destroy_shader_module(module, None);
            made.map_err(|(_, e)| e)?[0]
        };
        let whole = start.elapsed();
        eprintln!(
            "{file}: compiled in {} ms, pipeline in {} ms",
            compiled.as_millis(),
            (whole - compiled).as_millis()
        );
        Ok(pipeline)
    }

    /// One frame, drawn and waited for.
    fn draw(
        &self,
        pipeline: vk::Pipeline,
        (w, h): (u16, u16),
        time: f32,
        frame: u32,
    ) -> Result<&[u8]> {
        let pointer = POINTER.load(Relaxed);
        let (x, y) = (pointer as u16 as f32, h as f32 - (pointer >> 16) as f32);
        let mouse = if pointer == 0 { (0.0, 0.0) } else { (x, y) };
        let push: Vec<u8> = [
            w as f32,
            h as f32,
            time,
            frame as f32,
            mouse.0,
            mouse.1,
            0.0,
            0.0,
        ]
        .iter()
        .flat_map(|v| v.to_le_bytes())
        .collect();
        unsafe {
            let (d, c) = (&self.d, self.commands);
            let once = vk::CommandBufferUsageFlags::ONE_TIME_SUBMIT;
            d.begin_command_buffer(c, &vk::CommandBufferBeginInfo::default().flags(once))?;
            d.cmd_bind_pipeline(c, vk::PipelineBindPoint::COMPUTE, pipeline);
            d.cmd_bind_descriptor_sets(
                c,
                vk::PipelineBindPoint::COMPUTE,
                self.layout,
                0,
                &[self.set],
                &[],
            );
            d.cmd_push_constants(c, self.layout, vk::ShaderStageFlags::COMPUTE, 0, &push);
            d.cmd_dispatch(c, w.div_ceil(8).into(), h.div_ceil(8).into(), 1);
            let written = vk::MemoryBarrier::default()
                .src_access_mask(vk::AccessFlags::SHADER_WRITE)
                .dst_access_mask(vk::AccessFlags::HOST_READ);
            let (from, to) = (
                vk::PipelineStageFlags::COMPUTE_SHADER,
                vk::PipelineStageFlags::HOST,
            );
            d.cmd_pipeline_barrier(
                c,
                from,
                to,
                vk::DependencyFlags::empty(),
                &[written],
                &[],
                &[],
            );
            d.end_command_buffer(c)?;
            d.queue_submit(
                self.queue,
                &[vk::SubmitInfo::default().command_buffers(&[c])],
                self.fence,
            )?;
            d.wait_for_fences(&[self.fence], true, u64::MAX)?;
            d.reset_fences(&[self.fence])?;
            Ok(std::slice::from_raw_parts(self.pixels, self.bytes))
        }
    }
}

fn pointer() {
    let (mut stdin, mut m) = (std::io::stdin().lock(), [0u8; 5]);
    while stdin.read_exact(&mut m).is_ok() {
        // (0 is a pointer that is not there)
        POINTER.store(u32::from_le_bytes([m[1], m[2], m[3], m[4]]), Relaxed);
    }
    ENDED.store(true, Relaxed);
}

fn run() -> Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let file = args
        .first()
        .ok_or("usage: shade FILE [WIDTH HEIGHT [FRAMES]]")?;
    let number = |i: usize, or: u16| args.get(i).map_or(Ok(or), |a| a.parse());
    let (w, h, limit) = (number(1, 640)?, number(2, 400)?, u32::from(number(3, 0)?));

    let entry = unsafe { ash::Entry::load() }?;
    let gpu = Gpu::open(&entry, w as usize * h as usize * 4)?;
    let header = [&b"FRM4"[..], &w.to_le_bytes(), &h.to_le_bytes()].concat();
    let mut out = std::io::stdout().lock();
    std::thread::spawn(pointer);

    let mut saved = SystemTime::UNIX_EPOCH;
    let mut shader = None;
    let (start, mut last, mut frame) = (Instant::now(), Instant::now(), 0);
    let mut clock = start; // when the first second was over
    loop {
        // The file again, if it was saved. The shader before goes on if the new one is no good
        let now = std::fs::metadata(file)
            .and_then(|m| m.modified())
            .unwrap_or(saved);
        if now != saved {
            saved = now;
            match gpu.pipeline(file) {
                Ok(new) => {
                    if let Some(old) = shader.replace(new) {
                        unsafe { gpu.d.destroy_pipeline(old, None) };
                    }
                },
                Err(e) => eprintln!("{file}: {e}"),
            }
        }
        if limit == 0 && ENDED.load(Relaxed) {
            return Ok(());
        }
        let Some(shader) = shader else {
            if limit != 0 {
                return Err("nothing to draw".into());
            }
            std::thread::sleep(Duration::from_millis(100));
            continue;
        };
        if frame == STEADY {
            clock = Instant::now();
        }
        let time = if limit != 0 || frame < STEADY {
            frame as f32 / 60.0
        } else {
            1.0 + clock.elapsed().as_secs_f32()
        };
        let picture = gpu.draw(shader, (w, h), time, frame)?;
        if out
            .write_all(&header)
            .and_then(|()| out.write_all(picture))
            .and_then(|()| out.flush())
            .is_err()
        {
            return Ok(()); // nobody is looking
        }
        frame += 1;
        if frame == limit {
            eprintln!(
                "{frame} frames, {:.1} a second",
                frame as f32 / start.elapsed().as_secs_f32()
            );
            return Ok(());
        }
        if limit == 0 {
            std::thread::sleep(Duration::from_micros(16_667).saturating_sub(last.elapsed()));
            last = Instant::now();
        }
    }
}

fn main() {
    if let Err(e) = run() {
        eprintln!("shade: {e}");
        std::process::exit(1);
    }
}
