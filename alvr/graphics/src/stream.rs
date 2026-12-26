use super::{staging::StagingRenderer, GraphicsContext, MAX_PUSH_CONSTANTS_SIZE};
use alvr_common::{
    glam::{Mat4, UVec2, Vec3, Vec4},
    ViewParams,
};
use alvr_session::{FoveatedEncodingConfig, PassthroughMode, UpscalingConfig};
use std::{collections::HashMap, ffi::c_void, iter, mem, rc::Rc};
use wgpu::{
    include_wgsl, BindGroup, BindGroupDescriptor, BindGroupEntry, BindGroupLayoutDescriptor,
    BindGroupLayoutEntry, BindingResource, BindingType, Color, ColorTargetState, ColorWrites,
    FragmentState, LoadOp, PipelineCompilationOptions, PipelineLayoutDescriptor, PrimitiveState,
    PrimitiveTopology, PushConstantRange, RenderPass, RenderPassColorAttachment,
    RenderPassDescriptor, RenderPipeline, RenderPipelineDescriptor, SamplerBindingType,
    SamplerDescriptor, ShaderStages, StoreOp, TextureSampleType, TextureView,
    TextureViewDescriptor, TextureViewDimension, VertexState,
};

const FLOAT_SIZE: u32 = mem::size_of::<f32>() as u32;
const U32_SIZE: u32 = mem::size_of::<u32>() as u32;
const VEC4_SIZE: u32 = mem::size_of::<Vec4>() as u32;
const TRANSFORM_SIZE: u32 = mem::size_of::<Mat4>() as u32;

const TRANSFORM_CONST_OFFSET: u32 = 0;
const VIEW_INDEX_CONST_OFFSET: u32 = TRANSFORM_SIZE;
const PASSTHROUGH_MODE_OFFSET: u32 = VIEW_INDEX_CONST_OFFSET + U32_SIZE;
const ALPHA_CONST_OFFSET: u32 = PASSTHROUGH_MODE_OFFSET + U32_SIZE;
const CK_CHANNEL0_CONST_OFFSET: u32 = ALPHA_CONST_OFFSET + FLOAT_SIZE + U32_SIZE;
const CK_CHANNEL1_CONST_OFFSET: u32 = CK_CHANNEL0_CONST_OFFSET + VEC4_SIZE;
const CK_CHANNEL2_CONST_OFFSET: u32 = CK_CHANNEL1_CONST_OFFSET + VEC4_SIZE;
const PUSH_CONSTANTS_SIZE: u32 = CK_CHANNEL2_CONST_OFFSET + VEC4_SIZE;

const _: () = assert!(
    PUSH_CONSTANTS_SIZE <= MAX_PUSH_CONSTANTS_SIZE,
    "Push constants size exceeds the maximum size"
);

pub struct StreamViewParams {
    pub swapchain_index: u32,
    pub input_view_params: ViewParams,
    pub output_view_params: ViewParams,
}

#[derive(Debug)]
struct ViewObjects {
    bind_group: BindGroup,
    render_target: Vec<TextureView>,
}

pub struct StreamRenderer {
    context: Rc<GraphicsContext>,
    staging_renderer: StagingRenderer,
    pipeline: RenderPipeline,
    views_objects: [ViewObjects; 2],
}

impl StreamRenderer {
    #[expect(clippy::too_many_arguments)]
    pub fn new(
        context: Rc<GraphicsContext>,
        base_view_resolution: UVec2,
        target_view_resolution: UVec2,
        swapchain_textures: [Vec<u64>; 2],
        target_format: u32,
        foveated_encoding: Option<FoveatedEncodingConfig>,
        enable_srgb_correction: bool,
        declared_full_range_bt709: bool,
        encoding_gamma: f32,
        upscaling: Option<UpscalingConfig>,
    ) -> Self {
        let device = &context.device;

        let target_format = super::vk_format_to_wgpu(target_format);

        let bind_group_layout = device.create_bind_group_layout(&BindGroupLayoutDescriptor {
            label: None,
            entries: &[
                BindGroupLayoutEntry {
                    binding: 0,
                    visibility: ShaderStages::FRAGMENT,
                    ty: BindingType::Texture {
                        sample_type: TextureSampleType::Float { filterable: true },
                        view_dimension: TextureViewDimension::D2,
                        multisampled: false,
                    },
                    count: None,
                },
                BindGroupLayoutEntry {
                    binding: 1,
                    visibility: ShaderStages::FRAGMENT,
                    ty: BindingType::Sampler(SamplerBindingType::Filtering),
                    count: None,
                },
            ],
        });

        let shader_module = device.create_shader_module(include_wgsl!("../resources/stream.wgsl"));

        let mut constants = HashMap::new();

        constants.extend([
            (
                "ENABLE_SRGB_CORRECTION".into(),
                enable_srgb_correction.into(),
            ),
            ("ENCODING_GAMMA".into(), encoding_gamma.into()),
        ]);

        let staging_resolution = if let Some(foveated_encoding) = foveated_encoding {
            let (staging_resolution, ffe_constants) =
                foveated_encoding_shader_constants(base_view_resolution, foveated_encoding);
            constants.extend(ffe_constants);

            staging_resolution
        } else {
            base_view_resolution
        };

        if let Some(upscaling) = upscaling {
            constants.extend([
                ("ENABLE_UPSCALING".into(), true.into()),
                (
                    "UPSCALE_USE_EDGE_DIRECTION".into(),
                    upscaling.edge_direction.into(),
                ),
                (
                    "UPSCALE_EDGE_THRESHOLD".into(),
                    (upscaling.edge_threshold / 255.0).into(),
                ),
                (
                    "UPSCALE_EDGE_SHARPNESS".into(),
                    upscaling.edge_sharpness.into(),
                ),
            ]);
        };

        let pipeline = device.create_render_pipeline(&RenderPipelineDescriptor {
            label: None,
            // Note: Layout cannot be inferred because of a bug with push constants
            layout: Some(&device.create_pipeline_layout(&PipelineLayoutDescriptor {
                label: None,
                bind_group_layouts: &[&bind_group_layout],
                push_constant_ranges: &[PushConstantRange {
                    stages: ShaderStages::VERTEX_FRAGMENT,
                    range: 0..PUSH_CONSTANTS_SIZE,
                }],
            })),
            vertex: VertexState {
                module: &shader_module,
                entry_point: None,
                compilation_options: PipelineCompilationOptions {
                    constants: &constants,
                    zero_initialize_workgroup_memory: false,
                },
                buffers: &[],
            },
            primitive: PrimitiveState {
                topology: PrimitiveTopology::TriangleStrip,
                ..Default::default()
            },
            depth_stencil: None,
            multisample: Default::default(),
            fragment: Some(FragmentState {
                module: &shader_module,
                entry_point: None,
                compilation_options: PipelineCompilationOptions {
                    constants: &constants,
                    zero_initialize_workgroup_memory: false,
                },
                targets: &[Some(ColorTargetState {
                    format: target_format,
                    blend: None,
                    write_mask: ColorWrites::ALL,
                })],
            }),
            multiview: None,
            cache: None,
        });

        let sampler = device.create_sampler(&SamplerDescriptor {
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            ..Default::default()
        });

        let mut view_objects = vec![];
        let mut staging_textures = vec![];
        for target_swapchain in &swapchain_textures {
            let staging_texture =
                super::create_staging_texture(device, staging_resolution, target_format);

            let bind_group = device.create_bind_group(&BindGroupDescriptor {
                label: None,
                layout: &bind_group_layout,
                entries: &[
                    BindGroupEntry {
                        binding: 0,
                        resource: BindingResource::TextureView(
                            &staging_texture.create_view(&TextureViewDescriptor::default()),
                        ),
                    },
                    BindGroupEntry {
                        binding: 1,
                        resource: BindingResource::Sampler(&sampler),
                    },
                ],
            });

            let render_target = super::create_vk_swapchain(
                device,
                target_swapchain,
                target_view_resolution,
                target_format,
            );

            view_objects.push(ViewObjects {
                bind_group,
                render_target,
            });
            staging_textures.push(staging_texture);
        }

        let staging_renderer = StagingRenderer::new(
            Rc::clone(&context),
            staging_textures.try_into().unwrap(),
            target_format,
            staging_resolution,
            declared_full_range_bt709,
        );

        Self {
            context,
            staging_renderer,
            pipeline,
            views_objects: view_objects.try_into().unwrap(),
        }
    }

    /// True if the submission staged a new image. Missing buffers and import
    /// failures both reuse the previous staging textures.
    ///
    /// # Safety
    /// A non-null `hardware_buffer` must point to a valid AHardwareBuffer.
    pub unsafe fn render(
        &self,
        hardware_buffer: *mut c_void,
        view_params: [StreamViewParams; 2],
        passthrough: Option<&PassthroughMode>,
    ) -> bool {
        let mut encoder = self
            .context
            .device
            .create_command_encoder(&Default::default());

        // if hardware_buffer is available copy stream to staging texture. In GLES this was executed
        // right away; here it is recorded first in the same command buffer, which keeps the order.
        if !hardware_buffer.is_null() {
            self.staging_renderer.record(&mut encoder, hardware_buffer);
        }

        for (view_idx, view_params) in view_params.iter().enumerate() {
            let mut render_pass = encoder.begin_render_pass(&RenderPassDescriptor {
                label: None,
                color_attachments: &[Some(RenderPassColorAttachment {
                    view: &self.views_objects[view_idx].render_target
                        [view_params.swapchain_index as usize],
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: LoadOp::Clear(Color::BLACK),
                        store: StoreOp::Store,
                    },
                })],
                ..Default::default()
            });

            let input_fov = view_params.input_view_params.fov;

            let tanl = f32::tan(input_fov.left);
            let tanr = f32::tan(input_fov.right);
            let tanu = f32::tan(input_fov.up);
            let tand = f32::tan(input_fov.down);

            let width = tanr - tanl;
            let height = tanu - tand;
            let quad_depth = 1000.0;

            let output_mat4 = Mat4::from_translation(view_params.output_view_params.pose.position)
                * Mat4::from_quat(view_params.output_view_params.pose.orientation);
            let input_mat4 = Mat4::from_translation(view_params.input_view_params.pose.position)
                * Mat4::from_quat(view_params.input_view_params.pose.orientation);

            // The image is at z = -1.0, so we use tangents for the size
            let model_mat =
                Mat4::from_translation(Vec3 {
                    x: 0.0,
                    y: 0.0,
                    z: -quad_depth * 0.5,
                }) * Mat4::from_scale(Vec3::new(quad_depth, quad_depth, quad_depth * 0.5))
                    * Mat4::from_translation(Vec3::new(
                        width / 2.0 + tanl,
                        height / 2.0 + tand,
                        -1.0,
                    ))
                    * Mat4::from_scale(Vec3::new(width, height, 1.));
            let view_mat = output_mat4.inverse() * input_mat4;
            let proj_mat = super::projection_from_fov(view_params.output_view_params.fov);

            let transform = proj_mat * view_mat * model_mat;

            let transform_bytes = transform.to_cols_array().map(f32::to_le_bytes);

            render_pass.set_pipeline(&self.pipeline);
            render_pass.set_push_constants(
                ShaderStages::VERTEX_FRAGMENT,
                TRANSFORM_CONST_OFFSET,
                transform_bytes.as_flattened(),
            );
            render_pass.set_push_constants(
                ShaderStages::VERTEX_FRAGMENT,
                VIEW_INDEX_CONST_OFFSET,
                &(view_idx as u32).to_le_bytes(),
            );
            render_pass.set_bind_group(0, &self.views_objects[view_idx].bind_group, &[]);
            set_passthrough_push_constants(&mut render_pass, passthrough);
            render_pass.draw(0..4, 0..1);
        }

        self.context.queue.submit(iter::once(encoder.finish()));

        self.staging_renderer.after_submit()
    }
}

fn set_passthrough_push_constants(render_pass: &mut RenderPass, config: Option<&PassthroughMode>) {
    const DEG_TO_NORM: f32 = 1. / 360.;

    fn set_u32(render_pass: &mut RenderPass, offset: u32, value: u32) {
        render_pass.set_push_constants(ShaderStages::VERTEX_FRAGMENT, offset, &value.to_le_bytes());
    }

    fn set_float(render_pass: &mut RenderPass, offset: u32, value: f32) {
        render_pass.set_push_constants(ShaderStages::VERTEX_FRAGMENT, offset, &value.to_le_bytes());
    }

    fn set_vec4(render_pass: &mut RenderPass, offset: u32, value: Vec4) {
        render_pass.set_push_constants(
            ShaderStages::VERTEX_FRAGMENT,
            offset,
            &value.x.to_le_bytes(),
        );
        render_pass.set_push_constants(
            ShaderStages::VERTEX_FRAGMENT,
            offset + FLOAT_SIZE,
            &value.y.to_le_bytes(),
        );
        render_pass.set_push_constants(
            ShaderStages::VERTEX_FRAGMENT,
            offset + 2 * FLOAT_SIZE,
            &value.z.to_le_bytes(),
        );
        render_pass.set_push_constants(
            ShaderStages::VERTEX_FRAGMENT,
            offset + 3 * FLOAT_SIZE,
            &value.w.to_le_bytes(),
        );
    }

    match config {
        None => {
            set_u32(render_pass, PASSTHROUGH_MODE_OFFSET, 0);
            set_float(render_pass, ALPHA_CONST_OFFSET, 1.);
        }
        Some(PassthroughMode::Blend { threshold, .. }) => {
            set_u32(render_pass, PASSTHROUGH_MODE_OFFSET, 0);
            set_float(render_pass, ALPHA_CONST_OFFSET, 1. - threshold);
        }
        Some(PassthroughMode::RgbChromaKey(config)) => {
            set_u32(render_pass, PASSTHROUGH_MODE_OFFSET, 1);

            let norm = |v| v as f32 / 255.;

            let red = norm(config.red);
            let green = norm(config.green);
            let blue = norm(config.blue);

            let thresh = norm(config.distance_threshold);

            let up_feather = 1. + config.feathering;
            let down_feather = 1. - config.feathering;

            let range_vec =
                thresh * Vec4::new(-up_feather, -down_feather, down_feather, up_feather);

            set_vec4(render_pass, CK_CHANNEL0_CONST_OFFSET, red + range_vec);
            set_vec4(render_pass, CK_CHANNEL1_CONST_OFFSET, green + range_vec);
            set_vec4(render_pass, CK_CHANNEL2_CONST_OFFSET, blue + range_vec);
        }
        Some(PassthroughMode::HsvChromaKey(config)) => {
            set_u32(render_pass, PASSTHROUGH_MODE_OFFSET, 2);

            set_vec4(
                render_pass,
                CK_CHANNEL0_CONST_OFFSET,
                Vec4::new(
                    config.hue_start_max_deg,
                    config.hue_start_min_deg,
                    config.hue_end_min_deg,
                    config.hue_end_max_deg,
                ) * DEG_TO_NORM,
            );

            set_vec4(
                render_pass,
                CK_CHANNEL1_CONST_OFFSET,
                Vec4::new(
                    config.saturation_start_max,
                    config.saturation_start_min,
                    config.saturation_end_min,
                    config.saturation_end_max,
                ),
            );

            set_vec4(
                render_pass,
                CK_CHANNEL2_CONST_OFFSET,
                Vec4::new(
                    config.value_start_max,
                    config.value_start_min,
                    config.value_end_min,
                    config.value_end_max,
                ),
            );
        }
    }
}

pub fn foveated_encoding_shader_constants(
    expanded_view_resolution: UVec2,
    config: FoveatedEncodingConfig,
) -> (UVec2, HashMap<String, f64>) {
    let mut constants = HashMap::from([("ENABLE_FFE".to_owned(), 1.)]);

    // Match warpAxis in the streamer's FFR.cpp. Rounding the intermediate
    // center or scale at a different step can change the packed size by 32.
    let mut axis = |name: &str, pixels: u32, size: f32, shift: f32, ratio: f32| {
        let n = pixels as f32;
        let r = f64::from(ratio);
        let step = 2. * r;
        let edge = n - size * n;
        let center = (1. - (edge as f64 / step).ceil() * step / n as f64) as f32;
        let aligned = n - center * n;
        let shift = if aligned > 0. {
            (((shift * aligned) as f64 / step).ceil() * step / aligned as f64) as f32
        } else {
            0.
        };
        let center = f64::from(center);
        let scale = center + (1. - center) / r;
        let length = scale as f32 * n;
        let packed = (length / 32.).ceil() * 32.;

        // Bake padding and both edge curvatures into the inverse once per stream.
        let lo = 0.5 * (1. - center) * (1. + shift as f64);
        let hi = lo + center;
        let curve = 4. * r * (r - 1.);
        for (key, value) in [
            ("EDGE_RATIO", r),
            ("LO_BOUND", lo),
            ("HI_BOUND", hi),
            ("OFFSET", lo * (1. - 1. / r)),
            ("SCALE", (length / packed) as f64 / scale),
            ("LEFT_CURVE", curve / lo.max(1e-7)),
            ("RIGHT_CURVE", curve / (1. - hi).max(1e-7)),
        ] {
            constants.insert(format!("{key}_{name}"), value);
        }
        packed as u32
    };

    let width = axis(
        "X",
        expanded_view_resolution.x,
        config.center_size_x,
        config.center_shift_x,
        config.edge_ratio_x,
    );
    let height = axis(
        "Y",
        expanded_view_resolution.y,
        config.center_size_y,
        config.center_shift_y,
        config.edge_ratio_y,
    );
    (UVec2::new(width, height), constants)
}

pub fn compute_target_view_resolution(
    resolution: UVec2,
    upscaling: &Option<UpscalingConfig>,
) -> UVec2 {
    let mut target_resolution = resolution.as_vec2();
    if let Some(upscaling) = upscaling {
        target_resolution *= upscaling.upscale_factor;
    }
    target_resolution.as_uvec2()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn packed_size_matches_streamer_at_rounding_boundaries() {
        // Float-only alignment used to produce 992 × 1440 for this pair.
        let config = FoveatedEncodingConfig {
            force_enable: false,
            center_size_x: 0.8,
            center_size_y: 0.4,
            center_shift_x: 0.4,
            center_shift_y: 0.1,
            edge_ratio_x: 8.,
            edge_ratio_y: 5.,
        };
        let (size, params) = foveated_encoding_shader_constants(UVec2::new(1216, 2720), config);
        assert_eq!(size, UVec2::new(1024, 1408));
        assert!(params.values().all(|v| v.is_finite()));
    }

    #[test]
    fn unit_ratio_and_full_center_are_identity_axes() {
        let config = FoveatedEncodingConfig {
            force_enable: false,
            center_size_x: 0.8,
            center_size_y: 1.,
            center_shift_x: 0.4,
            center_shift_y: 0.1,
            edge_ratio_x: 1.,
            edge_ratio_y: 8.,
        };
        let input = UVec2::new(2048, 2208);
        let (size, params) = foveated_encoding_shader_constants(input, config);
        assert_eq!(size, input);
        assert!(params.values().all(|v| v.is_finite()));
        assert_eq!((params["OFFSET_X"], params["OFFSET_Y"]), (0., 0.));
        assert_eq!((params["SCALE_X"], params["SCALE_Y"]), (1., 1.));
        assert_eq!((params["LEFT_CURVE_X"], params["RIGHT_CURVE_X"]), (0., 0.));
        assert_eq!((params["LO_BOUND_Y"], params["HI_BOUND_Y"]), (0., 1.));
    }
}
