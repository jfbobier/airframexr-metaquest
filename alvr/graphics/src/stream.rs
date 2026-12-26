use super::{GraphicsContext, StreamRenderer, MAX_PUSH_CONSTANTS_SIZE};
use alvr_common::{
    glam::{Mat4, UVec2, Vec3, Vec4},
    ViewParams,
};
use alvr_session::{FoveatedEncodingConfig, PassthroughMode, UpscalingConfig};
use std::{collections::HashMap, mem, rc::Rc};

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
pub(crate) const PUSH_CONSTANTS_SIZE: u32 = CK_CHANNEL2_CONST_OFFSET + VEC4_SIZE;

const _: () = assert!(
    PUSH_CONSTANTS_SIZE <= MAX_PUSH_CONSTANTS_SIZE,
    "Push constants size exceeds the maximum size"
);

pub struct StreamViewParams {
    pub input_view_params: ViewParams,
    pub output_view_params: ViewParams,
}

// Entries are indexed by the GLSL specialization IDs in stream.frag.
const SPECIALIZATION: [&str; 23] = [
    "ENABLE_SRGB_CORRECTION",
    "ENCODING_GAMMA",
    "ENABLE_UPSCALING",
    "UPSCALE_USE_EDGE_DIRECTION",
    "UPSCALE_EDGE_THRESHOLD",
    "UPSCALE_EDGE_SHARPNESS",
    "ENABLE_FFE",
    "EDGE_RATIO_X",
    "EDGE_RATIO_Y",
    "LO_BOUND_X",
    "LO_BOUND_Y",
    "HI_BOUND_X",
    "HI_BOUND_Y",
    "OFFSET_X",
    "OFFSET_Y",
    "SCALE_X",
    "SCALE_Y",
    "LEFT_CURVE_X",
    "LEFT_CURVE_Y",
    "RIGHT_CURVE_X",
    "RIGHT_CURVE_Y",
    "EYE_WIDTH",
    "EYE_HEIGHT",
];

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
        let mut constants = HashMap::new();

        constants.extend([
            (
                "ENABLE_SRGB_CORRECTION".into(),
                enable_srgb_correction.into(),
            ),
            ("ENCODING_GAMMA".into(), encoding_gamma.into()),
        ]);

        let packed_resolution = if let Some(foveated_encoding) = foveated_encoding {
            let (packed_resolution, ffe_constants) =
                foveated_encoding_shader_constants(base_view_resolution, foveated_encoding);
            constants.extend(ffe_constants);

            packed_resolution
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

        constants.insert("EYE_WIDTH".into(), packed_resolution.x as f64);
        constants.insert("EYE_HEIGHT".into(), packed_resolution.y as f64);
        let values = SPECIALIZATION.map(|name| constants.get(name).copied().unwrap_or(0.) as f32);
        Self::from_swapchains(
            context,
            swapchain_textures,
            target_format,
            target_view_resolution,
            declared_full_range_bt709,
            values.to_vec(),
        )
    }
}

pub(crate) type PushConstants = [u8; PUSH_CONSTANTS_SIZE as usize];

pub(crate) fn push_constants(
    view_idx: u32,
    view_params: &StreamViewParams,
    config: Option<&PassthroughMode>,
) -> PushConstants {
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
    let model_mat = Mat4::from_translation(Vec3 {
        x: 0.0,
        y: 0.0,
        z: -quad_depth * 0.5,
    }) * Mat4::from_scale(Vec3::new(quad_depth, quad_depth, quad_depth * 0.5))
        * Mat4::from_translation(Vec3::new(width / 2.0 + tanl, height / 2.0 + tand, -1.0))
        * Mat4::from_scale(Vec3::new(width, height, 1.));
    let view_mat = output_mat4.inverse() * input_mat4;
    let proj_mat = super::projection_from_fov(view_params.output_view_params.fov);

    let transform = proj_mat * view_mat * model_mat;

    let transform_bytes = transform.to_cols_array().map(f32::to_le_bytes);
    let mut bytes = [0; PUSH_CONSTANTS_SIZE as usize];
    bytes[TRANSFORM_CONST_OFFSET as usize..VIEW_INDEX_CONST_OFFSET as usize]
        .copy_from_slice(transform_bytes.as_flattened());
    set_u32(&mut bytes, VIEW_INDEX_CONST_OFFSET, view_idx);
    set_passthrough_push_constants(&mut bytes, config);
    bytes
}

fn set_u32(bytes: &mut PushConstants, offset: u32, value: u32) {
    bytes[offset as usize..offset as usize + 4].copy_from_slice(&value.to_le_bytes());
}

fn set_passthrough_push_constants(bytes: &mut PushConstants, config: Option<&PassthroughMode>) {
    const DEG_TO_NORM: f32 = 1. / 360.;

    fn set_float(bytes: &mut PushConstants, offset: u32, value: f32) {
        set_u32(bytes, offset, value.to_bits());
    }

    fn set_vec4(bytes: &mut PushConstants, offset: u32, value: Vec4) {
        let data = value.to_array().map(f32::to_le_bytes);
        bytes[offset as usize..(offset + VEC4_SIZE) as usize].copy_from_slice(data.as_flattened());
    }

    match config {
        None => {
            set_u32(bytes, PASSTHROUGH_MODE_OFFSET, 0);
            set_float(bytes, ALPHA_CONST_OFFSET, 1.);
        }
        Some(PassthroughMode::Blend { threshold, .. }) => {
            set_u32(bytes, PASSTHROUGH_MODE_OFFSET, 0);
            set_float(bytes, ALPHA_CONST_OFFSET, 1. - threshold);
        }
        Some(PassthroughMode::RgbChromaKey(config)) => {
            set_u32(bytes, PASSTHROUGH_MODE_OFFSET, 1);

            let norm = |v| v as f32 / 255.;

            let red = norm(config.red);
            let green = norm(config.green);
            let blue = norm(config.blue);

            let thresh = norm(config.distance_threshold);

            let up_feather = 1. + config.feathering;
            let down_feather = 1. - config.feathering;

            let range_vec =
                thresh * Vec4::new(-up_feather, -down_feather, down_feather, up_feather);

            set_vec4(bytes, CK_CHANNEL0_CONST_OFFSET, red + range_vec);
            set_vec4(bytes, CK_CHANNEL1_CONST_OFFSET, green + range_vec);
            set_vec4(bytes, CK_CHANNEL2_CONST_OFFSET, blue + range_vec);
        }
        Some(PassthroughMode::HsvChromaKey(config)) => {
            set_u32(bytes, PASSTHROUGH_MODE_OFFSET, 2);

            set_vec4(
                bytes,
                CK_CHANNEL0_CONST_OFFSET,
                Vec4::new(
                    config.hue_start_max_deg,
                    config.hue_start_min_deg,
                    config.hue_end_min_deg,
                    config.hue_end_max_deg,
                ) * DEG_TO_NORM,
            );

            set_vec4(
                bytes,
                CK_CHANNEL1_CONST_OFFSET,
                Vec4::new(
                    config.saturation_start_max,
                    config.saturation_start_min,
                    config.saturation_end_min,
                    config.saturation_end_max,
                ),
            );

            set_vec4(
                bytes,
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
    fn specialization_ids_match_the_fragment_shader() {
        let shader = include_str!("../resources/stream.frag");
        for (id, name) in SPECIALIZATION.iter().enumerate() {
            assert!(shader.contains(&format!("layout(constant_id = {id}) const float {name} =")));
        }
        assert_eq!(
            shader.matches("layout(constant_id").count(),
            SPECIALIZATION.len()
        );
    }

    #[test]
    fn stereo_push_constants_match_the_shader_layout() {
        let params = ViewParams {
            fov: alvr_common::Fov {
                left: -0.6,
                right: 0.7,
                up: 0.9,
                down: -0.8,
            },
            ..Default::default()
        };
        let view = StreamViewParams {
            input_view_params: params,
            output_view_params: params,
        };
        let left = push_constants(0, &view, None);
        let right = push_constants(
            1,
            &view,
            Some(&PassthroughMode::Blend {
                threshold: 0.75,
                premultiplied_alpha: false,
            }),
        );
        assert_eq!(left.len(), 128);
        assert_eq!(&left[..64], &right[..64]);
        assert_eq!(&left[64..68], &0u32.to_le_bytes());
        assert_eq!(&right[64..68], &1u32.to_le_bytes());
        assert_eq!(&left[72..76], &1f32.to_le_bytes());
        assert_eq!(&right[72..76], &0.25f32.to_le_bytes());

        let rgb = PassthroughMode::RgbChromaKey(alvr_session::RgbChromaKeyConfig {
            red: 0,
            green: 255,
            blue: 0,
            distance_threshold: 0,
            feathering: 0.,
        });
        let keyed = push_constants(0, &view, Some(&rgb));
        assert_eq!(&keyed[68..72], &1u32.to_le_bytes());
        assert_eq!(&keyed[80..96], &[0; 16]);
        assert_eq!(&keyed[96..112], &1f32.to_le_bytes().repeat(4));
        assert_eq!(&keyed[112..128], &[0; 16]);
    }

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
