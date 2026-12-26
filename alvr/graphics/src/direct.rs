//! Sample a MediaCodec hardware buffer directly in each OpenXR eye pass.
//! wgpu owns the queue and completion callbacks. The raw Vulkan commands
//! use only our imported image and OpenXR images, outside wgpu texture tracking.

use crate::{
    stream::{push_constants, PUSH_CONSTANTS_SIZE},
    GraphicsContext, StreamViewParams,
};
use alvr_common::{error, glam::UVec2};
use alvr_session::PassthroughMode;
use ash::{
    android::external_memory_android_hardware_buffer as ahb_ext,
    vk::{self, Handle},
};
use std::{
    collections::VecDeque,
    ffi::c_void,
    rc::Rc,
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc,
    },
};
use wgpu::{hal::api, Maintain};

const VERTEX_SHADER: &[u8] = include_bytes!("../resources/stream.vert.spv");
const FRAGMENT_SHADER: &[u8] = include_bytes!("../resources/stream.frag.spv");

// Reserve room in ImageReader for the pending queue and the incoming image.
pub const MAX_FRAMES_IN_FLIGHT: usize = 3;

fn ck<T>(result: ash::prelude::VkResult<T>, what: &str) -> T {
    match result {
        Ok(value) => value,
        Err(e) => {
            error!("Vulkan error in {what}: {e:?}");
            panic!("Vulkan error in {what}: {e:?}");
        }
    }
}

fn spirv_words(bytes: &[u8]) -> Vec<u32> {
    assert!(bytes.len() % 4 == 0);
    bytes
        .chunks_exact(4)
        .map(|c| u32::from_le_bytes([c[0], c[1], c[2], c[3]]))
        .collect()
}

#[cfg(target_os = "android")]
fn describe_buffer(buffer: *mut c_void) -> (u32, u32) {
    let mut desc = unsafe { std::mem::zeroed::<ndk_sys::AHardwareBuffer_Desc>() };
    unsafe { ndk_sys::AHardwareBuffer_describe(buffer.cast(), &mut desc) };
    (desc.width, desc.height)
}

#[cfg(not(target_os = "android"))]
fn describe_buffer(_buffer: *mut c_void) -> (u32, u32) {
    unimplemented!("AHardwareBuffer is Android only")
}

/// Everything that decides the YCbCr conversion; the sampler, the descriptor layout and the
/// pipeline are rebuilt when the decoder starts producing a different format.
#[derive(Clone, Copy, PartialEq, Debug)]
struct YcbcrKey {
    format: i32,
    external_format: u64,
    model: i32,
    range: i32,
    x_chroma_offset: i32,
    y_chroma_offset: i32,
    components: [i32; 4],
    linear_chroma_filter: bool,
}

struct YcbcrState {
    key: YcbcrKey,
    conversion: vk::SamplerYcbcrConversion,
    sampler: vk::Sampler,
    set_layout: vk::DescriptorSetLayout,
    pipeline_layout: vk::PipelineLayout,
    pipeline: vk::Pipeline,
    descriptor_pool: vk::DescriptorPool,
}

/// One imported decoder buffer, alive until the GPU is done with the frame that sampled it.
struct FrameResources {
    id: u64,
    image: vk::Image,
    memory: vk::DeviceMemory,
    view: vk::ImageView,
    descriptor_set: vk::DescriptorSet,
}

struct Target {
    view: vk::ImageView,
    framebuffer: vk::Framebuffer,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StreamDraw {
    Fresh { in_flight: u32, waited: bool },
    Clear,
    Repeat,
}

pub struct StreamRenderer {
    context: Rc<GraphicsContext>,
    device: ash::Device,
    ahb_fn: ahb_ext::Device,
    memory_properties: vk::PhysicalDeviceMemoryProperties,
    queue_family_index: u32,

    declared_full_range_bt709: bool,
    constants: Vec<f32>,
    extent: vk::Extent2D,

    render_pass: vk::RenderPass,
    vertex_module: vk::ShaderModule,
    fragment_module: vk::ShaderModule,

    targets: [Vec<Target>; 2],
    ycbcr: Option<YcbcrState>,
    frames: VecDeque<(wgpu::SubmissionIndex, FrameResources)>,
    next_id: u64,
    completed_id: Arc<AtomicU64>,
    initialized: bool,
    import_error_logged: bool,
}

impl StreamRenderer {
    pub(crate) fn from_swapchains(
        context: Rc<GraphicsContext>,
        swapchain_textures: [Vec<u64>; 2],
        target_format: u32,
        view_resolution: UVec2,
        declared_full_range_bt709: bool,
        constants: Vec<f32>,
    ) -> Self {
        let (instance, device, queue_family_index, physical_device) = unsafe {
            context.device.as_hal::<api::Vulkan, _, _>(|device| {
                let device = device.expect("the wgpu device is not a Vulkan device");
                (
                    device.shared_instance().raw_instance().clone(),
                    device.raw_device().clone(),
                    device.queue_family_index(),
                    device.raw_physical_device(),
                )
            })
        };
        let memory_properties =
            unsafe { instance.get_physical_device_memory_properties(physical_device) };
        let ahb_fn = ahb_ext::Device::new(&instance, &device);

        let target_format = vk::Format::from_raw(target_format as i32);
        let extent = vk::Extent2D {
            width: view_resolution.x,
            height: view_resolution.y,
        };

        // OpenXR supplies an acquired, waited image. Clear the uncovered
        // border and leave the result in the runtime's color attachment layout.
        let attachments = [vk::AttachmentDescription::default()
            .format(target_format)
            .samples(vk::SampleCountFlags::TYPE_1)
            .load_op(vk::AttachmentLoadOp::CLEAR)
            .store_op(vk::AttachmentStoreOp::STORE)
            .stencil_load_op(vk::AttachmentLoadOp::DONT_CARE)
            .stencil_store_op(vk::AttachmentStoreOp::DONT_CARE)
            .initial_layout(vk::ImageLayout::UNDEFINED)
            .final_layout(vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL)];
        let color_refs = [vk::AttachmentReference::default()
            .attachment(0)
            .layout(vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL)];
        let subpasses = [vk::SubpassDescription::default()
            .pipeline_bind_point(vk::PipelineBindPoint::GRAPHICS)
            .color_attachments(&color_refs)];
        let dependencies = [vk::SubpassDependency::default()
            .src_subpass(vk::SUBPASS_EXTERNAL)
            .dst_subpass(0)
            .src_stage_mask(vk::PipelineStageFlags::COLOR_ATTACHMENT_OUTPUT)
            .dst_stage_mask(vk::PipelineStageFlags::COLOR_ATTACHMENT_OUTPUT)
            .dst_access_mask(vk::AccessFlags::COLOR_ATTACHMENT_WRITE)];
        let render_pass = ck(
            unsafe {
                device.create_render_pass(
                    &vk::RenderPassCreateInfo::default()
                        .attachments(&attachments)
                        .subpasses(&subpasses)
                        .dependencies(&dependencies),
                    None,
                )
            },
            "vkCreateRenderPass",
        );

        let create_module = |bytes: &[u8]| {
            let words = spirv_words(bytes);
            ck(
                unsafe {
                    device.create_shader_module(
                        &vk::ShaderModuleCreateInfo::default().code(&words),
                        None,
                    )
                },
                "vkCreateShaderModule",
            )
        };
        let vertex_module = create_module(VERTEX_SHADER);
        let fragment_module = create_module(FRAGMENT_SHADER);

        let targets = swapchain_textures.map(|images| {
            images
                .into_iter()
                .map(|handle| {
                    let image = vk::Image::from_raw(handle);
                    let view = ck(
                        unsafe {
                            device.create_image_view(
                                &vk::ImageViewCreateInfo::default()
                                    .image(image)
                                    .view_type(vk::ImageViewType::TYPE_2D)
                                    .format(target_format)
                                    .subresource_range(color_range()),
                                None,
                            )
                        },
                        "vkCreateImageView (OpenXR)",
                    );
                    let views = [view];
                    let framebuffer = ck(
                        unsafe {
                            device.create_framebuffer(
                                &vk::FramebufferCreateInfo::default()
                                    .render_pass(render_pass)
                                    .attachments(&views)
                                    .width(extent.width)
                                    .height(extent.height)
                                    .layers(1),
                                None,
                            )
                        },
                        "vkCreateFramebuffer",
                    );
                    Target { view, framebuffer }
                })
                .collect()
        });

        Self {
            context,
            device,
            ahb_fn,
            memory_properties,
            queue_family_index,
            declared_full_range_bt709,
            constants,
            extent,
            render_pass,
            vertex_module,
            fragment_module,
            targets,
            ycbcr: None,
            frames: VecDeque::with_capacity(MAX_FRAMES_IN_FLIGHT),
            next_id: 1,
            completed_id: Arc::new(AtomicU64::new(0)),
            initialized: false,
            import_error_logged: false,
        }
    }

    /// Release finished decoder images even on ticks with no new picture.
    pub fn poll(&mut self) {
        self.context.device.poll(Maintain::Poll);
        self.reclaim_completed_frames();
    }

    pub fn wait_for_gpu(&mut self) {
        self.context.device.poll(Maintain::Wait);
        self.reclaim_completed_frames();
    }

    /// Acquire both swapchains only after importing the source successfully.
    /// Return Clear on the first empty tick so the runtime has valid images.
    ///
    /// # Safety
    /// The pointer must belong to the accompanying acquired Android Image.
    /// Its owner must prevent decoder reuse until the owner is dropped.
    pub unsafe fn render<L: Send + 'static>(
        &mut self,
        source: Option<(*mut c_void, L)>,
        views: [StreamViewParams; 2],
        passthrough: Option<&PassthroughMode>,
        acquire: impl FnOnce() -> [u32; 2],
    ) -> StreamDraw {
        // The GPU may have finished while the display thread waited for
        // MediaCodec. At capacity, wait only for the oldest image to retire.
        if source.is_some() && self.frames.len() >= MAX_FRAMES_IN_FLIGHT {
            self.poll();
        }
        let waited = source.is_some() && self.frames.len() >= MAX_FRAMES_IN_FLIGHT;
        if waited {
            let oldest = self.frames[0].0.clone();
            self.context
                .device
                .poll(Maintain::WaitForSubmissionIndex(oldest));
            self.reclaim_completed_frames();
        }
        let imported =
            source.and_then(|(buffer, owner)| self.import(buffer).map(|frame| (frame, owner)));
        if imported.is_none() && self.initialized {
            return StreamDraw::Repeat;
        }

        let indices = acquire();
        let mut encoder = self
            .context
            .device
            .create_command_encoder(&Default::default());
        encoder.as_hal_mut::<api::Vulkan, _, _>(|encoder| {
            let cmd = encoder.expect("Vulkan encoder").raw_handle();
            self.record(
                cmd,
                imported.as_ref().map(|(f, _)| f),
                indices,
                &views,
                passthrough,
            );
        });
        let submission = self.context.queue.submit([encoder.finish()]);
        self.initialized = true;

        let Some((frame, owner)) = imported else {
            return StreamDraw::Clear;
        };
        let id = frame.id;
        self.frames.push_back((submission, frame));
        let completed_id = Arc::clone(&self.completed_id);
        self.context.queue.on_submitted_work_done(move || {
            // VkDeviceMemory retains the allocation. The acquired Image also
            // keeps MediaCodec from overwriting its contents during sampling.
            drop(owner);
            completed_id.fetch_max(id, Ordering::Release);
        });
        StreamDraw::Fresh {
            in_flight: self.frames.len() as u32,
            waited,
        }
    }

    fn reclaim_completed_frames(&mut self) {
        let completed = self.completed_id.load(Ordering::Acquire);
        while self.frames.front().is_some_and(|(_, f)| f.id <= completed) {
            let (_, frame) = self.frames.pop_front().unwrap();
            unsafe { self.destroy_frame(self.ycbcr.as_ref(), &frame) };
        }
    }

    unsafe fn destroy_frame(&self, ycbcr: Option<&YcbcrState>, frame: &FrameResources) {
        if let Some(ycbcr) = ycbcr {
            self.device
                .free_descriptor_sets(ycbcr.descriptor_pool, &[frame.descriptor_set])
                .ok();
        }
        self.device.destroy_image_view(frame.view, None);
        self.device.destroy_image(frame.image, None);
        self.device.free_memory(frame.memory, None);
    }

    unsafe fn destroy_ycbcr(&self, ycbcr: &YcbcrState) {
        // destroying the pool frees its sets
        self.device
            .destroy_descriptor_pool(ycbcr.descriptor_pool, None);
        self.device.destroy_pipeline(ycbcr.pipeline, None);
        self.device
            .destroy_pipeline_layout(ycbcr.pipeline_layout, None);
        self.device
            .destroy_descriptor_set_layout(ycbcr.set_layout, None);
        self.device.destroy_sampler(ycbcr.sampler, None);
        self.device
            .destroy_sampler_ycbcr_conversion(ycbcr.conversion, None);
    }

    unsafe fn create_ycbcr_state(&self, key: YcbcrKey) -> YcbcrState {
        let device = &self.device;

        let external_format = key.external_format != 0;
        let mut external_format_info =
            vk::ExternalFormatANDROID::default().external_format(key.external_format);
        let mut conversion_info = vk::SamplerYcbcrConversionCreateInfo::default()
            .format(vk::Format::from_raw(key.format))
            .ycbcr_model(vk::SamplerYcbcrModelConversion::from_raw(key.model))
            .ycbcr_range(vk::SamplerYcbcrRange::from_raw(key.range))
            .components(vk::ComponentMapping {
                r: vk::ComponentSwizzle::from_raw(key.components[0]),
                g: vk::ComponentSwizzle::from_raw(key.components[1]),
                b: vk::ComponentSwizzle::from_raw(key.components[2]),
                a: vk::ComponentSwizzle::from_raw(key.components[3]),
            })
            .x_chroma_offset(vk::ChromaLocation::from_raw(key.x_chroma_offset))
            .y_chroma_offset(vk::ChromaLocation::from_raw(key.y_chroma_offset))
            .chroma_filter(chroma_filter(key.linear_chroma_filter))
            .force_explicit_reconstruction(false);
        if external_format {
            conversion_info = conversion_info.push_next(&mut external_format_info);
        }
        let conversion = ck(
            device.create_sampler_ycbcr_conversion(&conversion_info, None),
            "vkCreateSamplerYcbcrConversion",
        );

        // Match chroma and luma filters even without separate reconstruction support.
        let mut sampler_conversion_info =
            vk::SamplerYcbcrConversionInfo::default().conversion(conversion);
        let filter = chroma_filter(key.linear_chroma_filter);
        let sampler = ck(
            device.create_sampler(
                &vk::SamplerCreateInfo::default()
                    .mag_filter(filter)
                    .min_filter(filter)
                    .mipmap_mode(vk::SamplerMipmapMode::NEAREST)
                    .address_mode_u(vk::SamplerAddressMode::CLAMP_TO_EDGE)
                    .address_mode_v(vk::SamplerAddressMode::CLAMP_TO_EDGE)
                    .address_mode_w(vk::SamplerAddressMode::CLAMP_TO_EDGE)
                    .max_lod(0.0)
                    .unnormalized_coordinates(false)
                    .push_next(&mut sampler_conversion_info),
                None,
            ),
            "vkCreateSampler (ycbcr)",
        );

        let immutable_samplers = [sampler];
        let bindings = [vk::DescriptorSetLayoutBinding::default()
            .binding(0)
            .descriptor_type(vk::DescriptorType::COMBINED_IMAGE_SAMPLER)
            .descriptor_count(1)
            .stage_flags(vk::ShaderStageFlags::FRAGMENT)
            .immutable_samplers(&immutable_samplers)];
        let set_layout = ck(
            device.create_descriptor_set_layout(
                &vk::DescriptorSetLayoutCreateInfo::default().bindings(&bindings),
                None,
            ),
            "vkCreateDescriptorSetLayout",
        );

        let set_layouts = [set_layout];
        let push_constant_ranges = [vk::PushConstantRange::default()
            .stage_flags(vk::ShaderStageFlags::VERTEX | vk::ShaderStageFlags::FRAGMENT)
            .offset(0)
            .size(PUSH_CONSTANTS_SIZE)];
        let pipeline_layout = ck(
            device.create_pipeline_layout(
                &vk::PipelineLayoutCreateInfo::default()
                    .set_layouts(&set_layouts)
                    .push_constant_ranges(&push_constant_ranges),
                None,
            ),
            "vkCreatePipelineLayout",
        );

        let entries: Vec<_> = (0..self.constants.len() as u32)
            .map(|id| {
                vk::SpecializationMapEntry::default()
                    .constant_id(id)
                    .offset(id * 4)
                    .size(4)
            })
            .collect();
        let data: Vec<_> = self
            .constants
            .iter()
            .flat_map(|f| f.to_ne_bytes())
            .collect();
        let spec = vk::SpecializationInfo::default()
            .map_entries(&entries)
            .data(&data);
        let stages = [
            vk::PipelineShaderStageCreateInfo::default()
                .stage(vk::ShaderStageFlags::VERTEX)
                .module(self.vertex_module)
                .name(c"main"),
            vk::PipelineShaderStageCreateInfo::default()
                .stage(vk::ShaderStageFlags::FRAGMENT)
                .module(self.fragment_module)
                .specialization_info(&spec)
                .name(c"main"),
        ];
        let vertex_input = vk::PipelineVertexInputStateCreateInfo::default();
        let input_assembly = vk::PipelineInputAssemblyStateCreateInfo::default()
            .topology(vk::PrimitiveTopology::TRIANGLE_STRIP);
        let viewport_state = vk::PipelineViewportStateCreateInfo::default()
            .viewport_count(1)
            .scissor_count(1);
        let rasterization = vk::PipelineRasterizationStateCreateInfo::default()
            .polygon_mode(vk::PolygonMode::FILL)
            .cull_mode(vk::CullModeFlags::NONE)
            .front_face(vk::FrontFace::COUNTER_CLOCKWISE)
            .line_width(1.0);
        let multisample = vk::PipelineMultisampleStateCreateInfo::default()
            .rasterization_samples(vk::SampleCountFlags::TYPE_1);
        let blend_attachments = [vk::PipelineColorBlendAttachmentState::default()
            .blend_enable(false)
            .color_write_mask(vk::ColorComponentFlags::RGBA)];
        let color_blend =
            vk::PipelineColorBlendStateCreateInfo::default().attachments(&blend_attachments);
        let dynamic_states = [vk::DynamicState::VIEWPORT, vk::DynamicState::SCISSOR];
        let dynamic_state =
            vk::PipelineDynamicStateCreateInfo::default().dynamic_states(&dynamic_states);

        let pipelines = device
            .create_graphics_pipelines(
                vk::PipelineCache::null(),
                &[vk::GraphicsPipelineCreateInfo::default()
                    .stages(&stages)
                    .vertex_input_state(&vertex_input)
                    .input_assembly_state(&input_assembly)
                    .viewport_state(&viewport_state)
                    .rasterization_state(&rasterization)
                    .multisample_state(&multisample)
                    .color_blend_state(&color_blend)
                    .dynamic_state(&dynamic_state)
                    .layout(pipeline_layout)
                    .render_pass(self.render_pass)
                    .subpass(0)],
                None,
            )
            .map_err(|(_, e)| e);
        let pipeline = ck(pipelines, "vkCreateGraphicsPipelines")[0];

        let pool_sizes = [vk::DescriptorPoolSize::default()
            .ty(vk::DescriptorType::COMBINED_IMAGE_SAMPLER)
            // A combined multi-planar sampler can consume up to three slots.
            .descriptor_count(3 * MAX_FRAMES_IN_FLIGHT as u32)];
        let descriptor_pool = ck(
            device.create_descriptor_pool(
                &vk::DescriptorPoolCreateInfo::default()
                    .flags(vk::DescriptorPoolCreateFlags::FREE_DESCRIPTOR_SET)
                    .max_sets(MAX_FRAMES_IN_FLIGHT as u32)
                    .pool_sizes(&pool_sizes),
                None,
            ),
            "vkCreateDescriptorPool",
        );

        YcbcrState {
            key,
            conversion,
            sampler,
            set_layout,
            pipeline_layout,
            pipeline,
            descriptor_pool,
        }
    }

    // A broken decoder can fail every tick. Log once per streak and
    // account for every failure in opt-in HMD telemetry.
    fn log_import_failure(&mut self, message: std::fmt::Arguments<'_>) {
        if !self.import_error_logged {
            error!("{message}");
            self.import_error_logged = true;
        }
    }

    unsafe fn import(&mut self, hardware_buffer: *mut c_void) -> Option<FrameResources> {
        if hardware_buffer.is_null() {
            return None;
        }
        // 1. What did the decoder give us?
        let mut format_properties = vk::AndroidHardwareBufferFormatPropertiesANDROID::default();
        let mut buffer_properties =
            vk::AndroidHardwareBufferPropertiesANDROID::default().push_next(&mut format_properties);
        if let Err(e) = self.ahb_fn.get_android_hardware_buffer_properties(
            hardware_buffer.cast::<vk::AHardwareBuffer>().cast_const(),
            &mut buffer_properties,
        ) {
            self.log_import_failure(format_args!(
                "vkGetAndroidHardwareBufferPropertiesANDROID failed: {e:?}, repeating frame"
            ));
            return None;
        }
        let allocation_size = buffer_properties.allocation_size;
        let memory_type_bits = buffer_properties.memory_type_bits;

        let linear_chroma_filter = format_properties.format_features.contains(
            vk::FormatFeatureFlags::SAMPLED_IMAGE_YCBCR_CONVERSION_LINEAR_FILTER
                | vk::FormatFeatureFlags::SAMPLED_IMAGE_FILTER_LINEAR,
        );
        // The stream declares its own colour space (VUI: BT.709, full range; the NVENC conversion was
        // measured to match). GLES let the driver pick and fixed its limited-range guess in the
        // shader; here the declared values are used directly, so there is nothing to fix. Without a
        // declaration (HDR, limited range) the driver's suggestion is kept, as GLES did.
        let (model, range) = if self.declared_full_range_bt709 {
            (
                vk::SamplerYcbcrModelConversion::YCBCR_709,
                vk::SamplerYcbcrRange::ITU_FULL,
            )
        } else {
            (
                format_properties.suggested_ycbcr_model,
                format_properties.suggested_ycbcr_range,
            )
        };
        let key = YcbcrKey {
            // VkExternalFormatANDROID requires an undefined VkFormat even
            // when Android also reports an equivalent standard format.
            format: if format_properties.external_format != 0 {
                vk::Format::UNDEFINED.as_raw()
            } else {
                format_properties.format.as_raw()
            },
            external_format: format_properties.external_format,
            model: model.as_raw(),
            range: range.as_raw(),
            x_chroma_offset: format_properties.suggested_x_chroma_offset.as_raw(),
            y_chroma_offset: format_properties.suggested_y_chroma_offset.as_raw(),
            components: [
                format_properties
                    .sampler_ycbcr_conversion_components
                    .r
                    .as_raw(),
                format_properties
                    .sampler_ycbcr_conversion_components
                    .g
                    .as_raw(),
                format_properties
                    .sampler_ycbcr_conversion_components
                    .b
                    .as_raw(),
                format_properties
                    .sampler_ycbcr_conversion_components
                    .a
                    .as_raw(),
            ],
            linear_chroma_filter,
        };

        // 2. (Re)build the conversion dependent objects if the format changed
        let key_changed = self.ycbcr.as_ref().is_none_or(|state| state.key != key);
        if key_changed {
            alvr_common::info!(
                "Direct: decoder buffer format {key:?} (driver suggested model {:?} range {:?})",
                format_properties.suggested_ycbcr_model,
                format_properties.suggested_ycbcr_range
            );

            // Frames in flight reference the old objects
            self.wait_for_gpu();
            if let Some(old) = self.ycbcr.take() {
                self.destroy_ycbcr(&old);
            }
            self.ycbcr = Some(self.create_ycbcr_state(key));
        }
        let (width, height) = describe_buffer(hardware_buffer);
        let ycbcr = self.ycbcr.as_ref().unwrap();

        // 3. Import this buffer with dedicated memory and a matching conversion view.
        let mut external_memory_info = vk::ExternalMemoryImageCreateInfo::default()
            .handle_types(vk::ExternalMemoryHandleTypeFlags::ANDROID_HARDWARE_BUFFER_ANDROID);
        let mut external_format_info =
            vk::ExternalFormatANDROID::default().external_format(key.external_format);
        let mut image_info = vk::ImageCreateInfo::default()
            .image_type(vk::ImageType::TYPE_2D)
            .format(vk::Format::from_raw(key.format))
            .extent(vk::Extent3D {
                width,
                height,
                depth: 1,
            })
            .mip_levels(1)
            .array_layers(1)
            .samples(vk::SampleCountFlags::TYPE_1)
            .tiling(vk::ImageTiling::OPTIMAL)
            .usage(vk::ImageUsageFlags::SAMPLED)
            .sharing_mode(vk::SharingMode::EXCLUSIVE)
            .initial_layout(vk::ImageLayout::UNDEFINED)
            .push_next(&mut external_memory_info);
        if key.external_format != 0 {
            image_info = image_info.push_next(&mut external_format_info);
        }
        let image = match self.device.create_image(&image_info, None) {
            Ok(image) => image,
            Err(e) => {
                self.log_import_failure(format_args!(
                    "vkCreateImage (AHardwareBuffer) failed: {e:?}, repeating frame"
                ));
                return None;
            }
        };

        let memory_type_index = (0..self.memory_properties.memory_type_count)
            .filter(|i| memory_type_bits & (1 << i) != 0)
            .max_by_key(|&i| {
                self.memory_properties.memory_types[i as usize]
                    .property_flags
                    .contains(vk::MemoryPropertyFlags::DEVICE_LOCAL)
            });
        let Some(memory_type_index) = memory_type_index else {
            self.log_import_failure(format_args!(
                "No memory type for the AHardwareBuffer, repeating frame"
            ));
            self.device.destroy_image(image, None);
            return None;
        };

        let mut dedicated_info = vk::MemoryDedicatedAllocateInfo::default().image(image);
        let mut import_info = vk::ImportAndroidHardwareBufferInfoANDROID::default()
            .buffer(hardware_buffer.cast::<vk::AHardwareBuffer>());
        let memory = match self.device.allocate_memory(
            &vk::MemoryAllocateInfo::default()
                .allocation_size(allocation_size)
                .memory_type_index(memory_type_index)
                .push_next(&mut dedicated_info)
                .push_next(&mut import_info),
            None,
        ) {
            Ok(memory) => memory,
            Err(e) => {
                self.log_import_failure(format_args!(
                    "vkAllocateMemory (AHardwareBuffer import) failed: {e:?}, repeating frame"
                ));
                self.device.destroy_image(image, None);
                return None;
            }
        };
        if let Err(e) = self.device.bind_image_memory(image, memory, 0) {
            self.log_import_failure(format_args!(
                "vkBindImageMemory failed: {e:?}, repeating frame"
            ));
            self.device.destroy_image(image, None);
            self.device.free_memory(memory, None);
            return None;
        }

        let mut view_conversion_info =
            vk::SamplerYcbcrConversionInfo::default().conversion(ycbcr.conversion);
        let view = match self.device.create_image_view(
            &vk::ImageViewCreateInfo::default()
                .image(image)
                .view_type(vk::ImageViewType::TYPE_2D)
                .format(vk::Format::from_raw(key.format))
                .subresource_range(color_range())
                .push_next(&mut view_conversion_info),
            None,
        ) {
            Ok(view) => view,
            Err(e) => {
                self.log_import_failure(format_args!(
                    "vkCreateImageView (AHardwareBuffer) failed: {e:?}, repeating frame"
                ));
                self.device.destroy_image(image, None);
                self.device.free_memory(memory, None);
                return None;
            }
        };

        let set_layouts = [ycbcr.set_layout];
        let descriptor_set = match self.device.allocate_descriptor_sets(
            &vk::DescriptorSetAllocateInfo::default()
                .descriptor_pool(ycbcr.descriptor_pool)
                .set_layouts(&set_layouts),
        ) {
            Ok(sets) => sets[0],
            Err(e) => {
                self.log_import_failure(format_args!(
                    "vkAllocateDescriptorSets failed: {e:?}, repeating frame"
                ));
                self.device.destroy_image_view(view, None);
                self.device.destroy_image(image, None);
                self.device.free_memory(memory, None);
                return None;
            }
        };
        // the sampler is immutable
        let image_infos = [vk::DescriptorImageInfo::default()
            .image_view(view)
            .image_layout(vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL)];
        self.device.update_descriptor_sets(
            &[vk::WriteDescriptorSet::default()
                .dst_set(descriptor_set)
                .dst_binding(0)
                .descriptor_type(vk::DescriptorType::COMBINED_IMAGE_SAMPLER)
                .image_info(&image_infos)],
            &[],
        );

        self.import_error_logged = false;
        let id = self.next_id;
        self.next_id += 1;
        Some(FrameResources {
            id,
            image,
            memory,
            view,
            descriptor_set,
        })
    }

    unsafe fn record(
        &self,
        command_buffer: vk::CommandBuffer,
        frame: Option<&FrameResources>,
        indices: [u32; 2],
        views: &[StreamViewParams; 2],
        passthrough: Option<&PassthroughMode>,
    ) {
        if let Some(frame) = frame {
            // ImageReader's synchronous acquire already waited on the producer.
            let acquire_barrier = vk::ImageMemoryBarrier::default()
                .src_access_mask(vk::AccessFlags::empty())
                .dst_access_mask(vk::AccessFlags::SHADER_READ)
                .old_layout(vk::ImageLayout::GENERAL)
                .new_layout(vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL)
                .src_queue_family_index(vk::QUEUE_FAMILY_FOREIGN_EXT)
                .dst_queue_family_index(self.queue_family_index)
                .image(frame.image)
                .subresource_range(color_range());
            self.device.cmd_pipeline_barrier(
                command_buffer,
                vk::PipelineStageFlags::TOP_OF_PIPE,
                vk::PipelineStageFlags::FRAGMENT_SHADER,
                vk::DependencyFlags::empty(),
                &[],
                &[],
                &[acquire_barrier],
            );
        }
        let clear = [vk::ClearValue {
            color: vk::ClearColorValue {
                float32: [0., 0., 0., 1.],
            },
        }];
        for (eye, index) in indices.into_iter().enumerate() {
            let target = &self.targets[eye][index as usize];
            self.device.cmd_begin_render_pass(
                command_buffer,
                &vk::RenderPassBeginInfo::default()
                    .render_pass(self.render_pass)
                    .framebuffer(target.framebuffer)
                    .clear_values(&clear)
                    .render_area(vk::Rect2D {
                        offset: vk::Offset2D { x: 0, y: 0 },
                        extent: self.extent,
                    }),
                vk::SubpassContents::INLINE,
            );
            if let Some(frame) = frame {
                let ycbcr = self.ycbcr.as_ref().unwrap();
                self.device.cmd_bind_pipeline(
                    command_buffer,
                    vk::PipelineBindPoint::GRAPHICS,
                    ycbcr.pipeline,
                );
                self.device.cmd_set_viewport(
                    command_buffer,
                    0,
                    &[vk::Viewport {
                        x: 0.0,
                        y: 0.0,
                        width: self.extent.width as f32,
                        height: self.extent.height as f32,
                        min_depth: 0.0,
                        max_depth: 1.0,
                    }],
                );
                self.device.cmd_set_scissor(
                    command_buffer,
                    0,
                    &[vk::Rect2D {
                        offset: vk::Offset2D { x: 0, y: 0 },
                        extent: self.extent,
                    }],
                );
                self.device.cmd_bind_descriptor_sets(
                    command_buffer,
                    vk::PipelineBindPoint::GRAPHICS,
                    ycbcr.pipeline_layout,
                    0,
                    &[frame.descriptor_set],
                    &[],
                );
                self.device.cmd_push_constants(
                    command_buffer,
                    ycbcr.pipeline_layout,
                    vk::ShaderStageFlags::VERTEX | vk::ShaderStageFlags::FRAGMENT,
                    0,
                    &push_constants(eye as u32, &views[eye], passthrough),
                );
                self.device.cmd_draw(command_buffer, 4, 1, 0, 0);
            }
            self.device.cmd_end_render_pass(command_buffer);
        }

        if let Some(frame) = frame {
            let release = vk::ImageMemoryBarrier::default()
                .src_access_mask(vk::AccessFlags::SHADER_READ)
                .old_layout(vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL)
                .new_layout(vk::ImageLayout::GENERAL)
                .src_queue_family_index(self.queue_family_index)
                .dst_queue_family_index(vk::QUEUE_FAMILY_FOREIGN_EXT)
                .image(frame.image)
                .subresource_range(color_range());
            self.device.cmd_pipeline_barrier(
                command_buffer,
                vk::PipelineStageFlags::FRAGMENT_SHADER,
                vk::PipelineStageFlags::BOTTOM_OF_PIPE,
                vk::DependencyFlags::empty(),
                &[],
                &[],
                &[release],
            );
        }
    }
}

impl Drop for StreamRenderer {
    fn drop(&mut self) {
        self.wait_for_gpu();
        unsafe {
            if let Some(ycbcr) = &self.ycbcr {
                self.destroy_ycbcr(ycbcr);
            }
            for target in self.targets.iter().flatten() {
                self.device.destroy_framebuffer(target.framebuffer, None);
                self.device.destroy_image_view(target.view, None);
            }
            self.device.destroy_render_pass(self.render_pass, None);
            self.device.destroy_shader_module(self.vertex_module, None);
            self.device
                .destroy_shader_module(self.fragment_module, None);
        }
    }
}

fn color_range() -> vk::ImageSubresourceRange {
    vk::ImageSubresourceRange::default()
        .aspect_mask(vk::ImageAspectFlags::COLOR)
        .base_mip_level(0)
        .level_count(1)
        .base_array_layer(0)
        .layer_count(1)
}

fn chroma_filter(linear: bool) -> vk::Filter {
    if linear {
        vk::Filter::LINEAR
    } else {
        vk::Filter::NEAREST
    }
}
