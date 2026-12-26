use crate::{
    graphics::{self, ProjectionLayerAlphaConfig, ProjectionLayerBuilder},
    interaction::{self, InteractionContext},
};
use alvr_client_core::{
    video_decoder::{self, VideoDecoderConfig, VideoDecoderSource},
    ClientCoreContext, DisplayTicks,
};
use alvr_common::{
    anyhow::Result,
    error,
    glam::{UVec2, Vec2},
    info,
    parking_lot::RwLock,
    Pose, RelaxedAtomic, ViewParams, HAND_LEFT_ID, HAND_RIGHT_ID, HEAD_ID,
};
use alvr_graphics::{
    compute_target_view_resolution, GraphicsContext, StreamDraw, StreamRenderer, StreamViewParams,
};
use alvr_packets::{RealTimeConfig, StreamConfig, Tracking};
use alvr_session::{
    ClientsideFoveationConfig, ClientsideFoveationMode, ClientsidePostProcessingConfig, CodecType,
    FoveatedEncodingConfig, MediacodecProperty, PassthroughMode, UpscalingConfig,
};
use openxr as xr;
use std::{
    rc::Rc,
    sync::Arc,
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

// Preserve the original 80% ceiling and the remaining fifth for the renderer
// even if xrWaitFrame returned late. Instants and XR times have different epochs.
fn decoder_budget(period: Duration, until_display: Option<Duration>) -> Duration {
    let reserve = period / 5;
    until_display
        .unwrap_or(period)
        .min(period)
        .saturating_sub(reserve)
}

pub struct ParsedStreamConfig {
    pub headset_telemetry: bool,
    pub view_resolution: UVec2,
    pub refresh_rate_hint: f32,
    pub use_full_range: bool,
    pub encoding_gamma: f32,
    pub enable_hdr: bool,
    pub passthrough: Option<PassthroughMode>,
    pub foveated_encoding_config: Option<FoveatedEncodingConfig>,
    pub clientside_foveation_config: Option<ClientsideFoveationConfig>,
    pub clientside_post_processing: Option<ClientsidePostProcessingConfig>,
    pub upscaling: Option<UpscalingConfig>,
    pub force_software_decoder: bool,
    pub max_buffering_frames: f32,
    pub buffering_history_weight: f32,
    pub decoder_options: Vec<(String, MediacodecProperty)>,
}

impl ParsedStreamConfig {
    pub fn new(config: &StreamConfig) -> Self {
        Self {
            headset_telemetry: config.negotiated_config.headset_telemetry == Some(true),
            view_resolution: config.negotiated_config.view_resolution,
            refresh_rate_hint: config.negotiated_config.refresh_rate_hint,
            use_full_range: config.negotiated_config.use_full_range,
            encoding_gamma: config.negotiated_config.encoding_gamma,
            enable_hdr: config.negotiated_config.enable_hdr,
            passthrough: config.settings.video.passthrough.as_option().cloned(),
            foveated_encoding_config: config
                .negotiated_config
                .enable_foveated_encoding
                .then(|| config.settings.video.foveated_encoding.as_option().cloned())
                .flatten(),
            clientside_foveation_config: config
                .settings
                .video
                .clientside_foveation
                .as_option()
                .cloned(),
            clientside_post_processing: config
                .settings
                .video
                .clientside_post_processing
                .as_option()
                .cloned(),
            upscaling: config.settings.video.upscaling.as_option().cloned(),
            force_software_decoder: config.settings.video.force_software_decoder,
            max_buffering_frames: config.settings.video.max_buffering_frames,
            buffering_history_weight: config.settings.video.buffering_history_weight,
            decoder_options: config.settings.video.mediacodec_extra_options.clone(),
        }
    }
}

pub struct StreamContext {
    core_context: Arc<ClientCoreContext>,
    xr_session: xr::Session<xr::Vulkan>,
    interaction_context: Arc<RwLock<InteractionContext>>,
    stage_reference_space: Arc<xr::Space>,
    view_reference_space: Arc<xr::Space>,
    // The user's floor height offset (welcome panel), read when the stream starts and kept for its
    // whole duration: the stage space is lowered by it, see `interaction::get_offset_reference_space`
    height_offset_m: f32,
    // Rust drops fields in declaration order. Drain the GPU and destroy
    // Vulkan views before OpenXR destroys the swapchain images.
    renderer: StreamRenderer,
    swapchains: [xr::Swapchain<xr::Vulkan>; 2],
    last_good_view_params: [ViewParams; 2],
    last_passthrough: Option<PassthroughMode>,
    ticks: DisplayTicks,
    input_thread: Option<JoinHandle<()>>,
    input_thread_running: Arc<RelaxedAtomic>,
    config: ParsedStreamConfig,
    target_view_resolution: UVec2,
    decoder: Option<(VideoDecoderConfig, VideoDecoderSource)>,
}

impl StreamContext {
    pub fn new(
        core_ctx: Arc<ClientCoreContext>,
        xr_session: xr::Session<xr::Vulkan>,
        gfx_ctx: Rc<GraphicsContext>,
        interaction_ctx: Arc<RwLock<InteractionContext>>,
        config: ParsedStreamConfig,
    ) -> StreamContext {
        let xr_exts = xr_session.instance().exts();

        if xr_exts.fb_display_refresh_rate.is_some() {
            xr_session
                .request_display_refresh_rate(config.refresh_rate_hint)
                .unwrap();
        }

        let foveation_profile = if let Some(config) = &config.clientside_foveation_config {
            if xr_exts.fb_swapchain_update_state.is_some()
                && xr_exts.fb_foveation.is_some()
                && xr_exts.fb_foveation_configuration.is_some()
            {
                let level;
                let dynamic;
                match config.mode {
                    ClientsideFoveationMode::Static { level: lvl } => {
                        level = lvl;
                        dynamic = false;
                    }
                    ClientsideFoveationMode::Dynamic { max_level } => {
                        level = max_level;
                        dynamic = true;
                    }
                };

                xr_session
                    .create_foveation_profile(Some(xr::FoveationLevelProfile {
                        level: xr::FoveationLevelFB::from_raw(level as i32),
                        vertical_offset: config.vertical_offset_deg,
                        dynamic: xr::FoveationDynamicFB::from_raw(dynamic as i32),
                    }))
                    .ok()
            } else {
                None
            }
        } else {
            None
        };

        let target_view_resolution =
            compute_target_view_resolution(config.view_resolution, &config.upscaling);
        let format = graphics::swapchain_format(&gfx_ctx, &xr_session, config.enable_hdr);

        let swapchains = [
            graphics::create_swapchain(
                &xr_session,
                &gfx_ctx,
                target_view_resolution,
                format,
                foveation_profile.as_ref(),
            ),
            graphics::create_swapchain(
                &xr_session,
                &gfx_ctx,
                target_view_resolution,
                format,
                foveation_profile.as_ref(),
            ),
        ];

        let renderer = StreamRenderer::new(
            gfx_ctx,
            config.view_resolution,
            target_view_resolution,
            [
                swapchains[0]
                    .enumerate_images()
                    .unwrap()
                    .iter()
                    .map(|i| *i as _)
                    .collect(),
                swapchains[1]
                    .enumerate_images()
                    .unwrap()
                    .iter()
                    .map(|i| *i as _)
                    .collect(),
            ],
            format,
            config.foveated_encoding_config.clone(),
            true,                                        // sRGB correction in the shader
            config.use_full_range && !config.enable_hdr, // the stream declares BT.709 full range (SDR only); HDR keeps the driver's values like GLES
            config.encoding_gamma,
            config.upscaling.clone(),
        );

        core_ctx.send_active_interaction_profile(
            *HAND_LEFT_ID,
            interaction_ctx.read().hands_interaction[0].controllers_profile_id,
        );
        core_ctx.send_active_interaction_profile(
            *HAND_RIGHT_ID,
            interaction_ctx.read().hands_interaction[1].controllers_profile_id,
        );

        let input_thread_running = Arc::new(RelaxedAtomic::new(false));

        let height_offset_m = alvr_client_core::height_offset_cm() as f32 / 100.0;
        info!("Floor height offset: {height_offset_m} m");

        let stage_reference_space = Arc::new(interaction::get_offset_reference_space(
            &xr_session,
            xr::ReferenceSpaceType::STAGE,
            height_offset_m,
        ));
        let view_reference_space = Arc::new(interaction::get_reference_space(
            &xr_session,
            xr::ReferenceSpaceType::VIEW,
        ));

        let mut this = StreamContext {
            core_context: core_ctx,
            xr_session,
            interaction_context: interaction_ctx,
            stage_reference_space,
            view_reference_space,
            height_offset_m,
            swapchains,
            last_good_view_params: [ViewParams::default(); 2],
            last_passthrough: None,
            ticks: DisplayTicks::new(config.headset_telemetry),
            input_thread: None,
            input_thread_running,
            config,
            target_view_resolution,
            renderer,
            decoder: None,
        };

        this.update_reference_space();

        this
    }

    pub fn report_ticks(&mut self) {
        if let Some(report) = self.ticks.report(Instant::now()) {
            // The host recognizes this line and excludes it from error counts.
            alvr_common::error!("va_ticks {report}");
        }
    }

    pub fn uses_passthrough(&self) -> bool {
        self.config.passthrough.is_some()
    }

    pub fn update_reference_space(&mut self) {
        self.input_thread_running.set(false);

        self.stage_reference_space = Arc::new(interaction::get_offset_reference_space(
            &self.xr_session,
            xr::ReferenceSpaceType::STAGE,
            self.height_offset_m,
        ));
        self.view_reference_space = Arc::new(interaction::get_reference_space(
            &self.xr_session,
            xr::ReferenceSpaceType::VIEW,
        ));

        self.core_context.send_playspace(
            self.xr_session
                .reference_space_bounds_rect(xr::ReferenceSpaceType::STAGE)
                .unwrap()
                .map(|a| Vec2::new(a.width, a.height)),
        );

        if let Some(running) = self.input_thread.take() {
            running.join().ok();
        }

        self.input_thread_running.set(true);

        self.input_thread = Some(thread::spawn({
            let core_ctx = Arc::clone(&self.core_context);
            let xr_session = self.xr_session.clone();
            let interaction_ctx = Arc::clone(&self.interaction_context);
            let stage_reference_space = Arc::clone(&self.stage_reference_space);
            let view_reference_space = Arc::clone(&self.view_reference_space);
            let refresh_rate = self.config.refresh_rate_hint;
            let running = Arc::clone(&self.input_thread_running);
            move || {
                stream_input_loop(
                    &core_ctx,
                    xr_session,
                    &interaction_ctx,
                    &stage_reference_space,
                    &view_reference_space,
                    refresh_rate,
                    running,
                )
            }
        }));
    }

    pub fn maybe_initialize_decoder(&mut self, codec: CodecType, config_nal: Vec<u8>) {
        let new_config = VideoDecoderConfig {
            codec,
            force_software_decoder: self.config.force_software_decoder,
            max_buffering_frames: self.config.max_buffering_frames,
            buffering_history_weight: self.config.buffering_history_weight,
            options: self.config.decoder_options.clone(),
            config_buffer: config_nal,
        };

        let maybe_config = if let Some((config, _)) = &self.decoder {
            (new_config != *config).then_some(new_config)
        } else {
            Some(new_config)
        };

        if let Some(config) = maybe_config {
            self.renderer.wait_for_gpu();
            let (mut sink, source) = video_decoder::create_decoder(config.clone(), {
                let ctx = Arc::clone(&self.core_context);
                move |maybe_timestamp: Result<Duration>| match maybe_timestamp {
                    Ok(timestamp) => ctx.report_frame_decoded(timestamp),
                    Err(e) => ctx.report_fatal_decoder_error(&e.to_string()),
                }
            });
            self.decoder = Some((config, source));

            self.core_context.set_decoder_input_callback(Box::new(
                move |timestamp, buffer, kind| -> bool {
                    sink.push_with_kind(timestamp, buffer, kind)
                },
            ));
        }
    }

    pub fn update_real_time_config(&mut self, config: &RealTimeConfig) {
        self.config.passthrough = config.passthrough.clone();
        self.config.clientside_post_processing = config.clientside_post_processing.clone();
    }

    pub fn render(
        &mut self,
        frame_interval: Duration,
        vsync_time: Duration,
    ) -> (ProjectionLayerBuilder<'_>, Duration) {
        self.renderer.poll();
        let (frame_result, drops, wait) = if let Some((_, source)) = &mut self.decoder {
            let start = Instant::now();
            let remaining = crate::xr_runtime_now(self.xr_session.instance())
                .map(|now| vsync_time.saturating_sub(crate::from_xr_time(now)));
            let deadline = start + decoder_budget(frame_interval, remaining);
            let (frame, drops) = source.get_frame_until(Some(deadline));
            let wait = if self.ticks.enabled() {
                start.elapsed()
            } else {
                Duration::ZERO
            };
            let frame = frame.map(|(time, buffer)| (time, buffer, source.take_frame_owner()));
            (frame, drops, wait)
        } else {
            (None, Default::default(), Duration::ZERO)
        };

        let (timestamp, view_params, source) = if let Some((time, buffer, owner)) = frame_result {
            (
                time,
                self.core_context.report_compositor_start(time),
                Some((buffer, owner)),
            )
        } else {
            (vsync_time, self.last_good_view_params, None)
        };

        let had_buffer = source.is_some();
        let swapchains = &mut self.swapchains;
        let draw = unsafe {
            self.renderer.render(
                source,
                view_params.map(|params| StreamViewParams {
                    input_view_params: params,
                    output_view_params: params,
                }),
                self.config.passthrough.as_ref(),
                || {
                    let indices = swapchains.each_mut().map(|s| s.acquire_image().unwrap());
                    for swapchain in swapchains.iter_mut() {
                        swapchain.wait_image(xr::Duration::INFINITE).unwrap();
                    }
                    indices
                },
            )
        };
        if draw != StreamDraw::Repeat {
            for swapchain in swapchains {
                swapchain.release_image().unwrap();
            }
        }
        // Reuse both last released images together with their original poses
        // and alpha convention. No swapchain cycling on decoder misses.
        let fresh = if let StreamDraw::Fresh { in_flight, waited } = draw {
            self.last_good_view_params = view_params;
            self.last_passthrough.clone_from(&self.config.passthrough);
            self.ticks.record_direct(in_flight, waited);
            true
        } else {
            if had_buffer {
                self.ticks.record_import_failure();
            }
            false
        };
        let output_view_params = self.last_good_view_params;
        let openxr_display_time = if fresh {
            timestamp.max(vsync_time.saturating_sub(Duration::from_secs(1)))
        } else {
            vsync_time
        };

        let mut late = None;
        let mut timings = None;
        if fresh {
            if let Some(now) = crate::xr_runtime_now(self.xr_session.instance()) {
                let now = crate::from_xr_time(now);
                late = Some(now > vsync_time);
                timings = self
                    .core_context
                    .submit_with_timings(timestamp, vsync_time.saturating_sub(now));
            }
        }
        self.ticks
            .record(fresh, drops, wait, late, timings.as_ref());

        let rect = xr::Rect2Di {
            offset: xr::Offset2Di { x: 0, y: 0 },
            extent: xr::Extent2Di {
                width: self.target_view_resolution.x as _,
                height: self.target_view_resolution.y as _,
            },
        };

        let clientside_post_processing = self
            .xr_session
            .instance()
            .exts()
            .fb_composition_layer_settings
            .and(self.config.clientside_post_processing.clone());

        let layer = ProjectionLayerBuilder::new(
            &self.stage_reference_space,
            [
                xr::CompositionLayerProjectionView::new()
                    .pose(crate::to_xr_pose(output_view_params[0].pose))
                    .fov(crate::to_xr_fov(output_view_params[0].fov))
                    .sub_image(
                        xr::SwapchainSubImage::new()
                            .swapchain(&self.swapchains[0])
                            .image_array_index(0)
                            .image_rect(rect),
                    ),
                xr::CompositionLayerProjectionView::new()
                    .pose(crate::to_xr_pose(output_view_params[1].pose))
                    .fov(crate::to_xr_fov(output_view_params[1].fov))
                    .sub_image(
                        xr::SwapchainSubImage::new()
                            .swapchain(&self.swapchains[1])
                            .image_array_index(0)
                            .image_rect(rect),
                    ),
            ],
            self.last_passthrough
                .clone()
                .map(|mode| ProjectionLayerAlphaConfig {
                    premultiplied: matches!(
                        mode,
                        PassthroughMode::Blend {
                            premultiplied_alpha: true,
                            ..
                        } | PassthroughMode::RgbChromaKey(_)
                            | PassthroughMode::HsvChromaKey(_)
                    ),
                }),
            clientside_post_processing,
        );

        (layer, openxr_display_time)
    }
}

impl Drop for StreamContext {
    fn drop(&mut self) {
        self.input_thread_running.set(false);
        self.input_thread.take().unwrap().join().ok();
    }
}

fn stream_input_loop(
    core_ctx: &ClientCoreContext,
    xr_session: xr::Session<xr::Vulkan>,
    interaction_ctx: &RwLock<InteractionContext>,
    stage_reference_space: &xr::Space,
    view_reference_space: &xr::Space,
    refresh_rate: f32,
    running: Arc<RelaxedAtomic>,
) {
    let mut last_controller_poses = [Pose::default(); 2];
    let mut last_view_params = [ViewParams::default(); 2];

    let mut packet = Tracking {
        device_motions: Vec::with_capacity(3),
        ..Default::default()
    };
    let mut deadline = Instant::now();
    let frame_interval = Duration::from_secs_f32(1.0 / refresh_rate);
    let poll_interval = frame_interval / 3;
    while running.value() {
        // Pace failed tracking queries too. Never replay a backlog of missed
        // polls after tracking resumes or sleep while holding the read lock.
        thread::sleep(deadline.saturating_duration_since(Instant::now()));
        if !running.value() {
            break;
        }
        deadline += poll_interval;
        let now = Instant::now();
        if deadline <= now {
            deadline = now + poll_interval;
        }

        let int_ctx = &*interaction_ctx.read();
        // Streaming related inputs are updated here. Make sure every input poll is done in this
        // thread
        if let Err(e) = xr_session.sync_actions(&[(&int_ctx.action_set).into()]) {
            error!("{e}");
            return;
        }

        let Some(now) = crate::xr_runtime_now(xr_session.instance()).map(crate::from_xr_time)
        else {
            error!("Cannot poll tracking: invalid time");
            return;
        };

        let Some((head_motion, local_views)) = interaction::get_head_data(
            &xr_session,
            stage_reference_space,
            view_reference_space,
            now,
            &last_view_params,
        ) else {
            continue;
        };

        if let Some(views) = local_views {
            core_ctx.send_view_params(views);
            last_view_params = views;
        }

        packet.target_timestamp = now;
        let device_motions = &mut packet.device_motions;
        device_motions.clear();

        device_motions.push((*HEAD_ID, head_motion));

        // Controllers only: no hand skeleton, eye, face or body data is read or sent
        for (id, hand_idx) in [(*HAND_LEFT_ID, 0), (*HAND_RIGHT_ID, 1)] {
            if let Some(motion) = crate::interaction::get_controller_motion(
                &xr_session,
                stage_reference_space,
                now,
                &int_ctx.hands_interaction[hand_idx],
                &mut last_controller_poses[hand_idx],
            ) {
                device_motions.push((id, motion));
            }
        }

        core_ctx.send_tracking_packet(&mut packet);

        let button_entries = interaction::update_buttons(&xr_session, &int_ctx.button_actions);
        if !button_entries.is_empty() {
            core_ctx.send_buttons(button_entries);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::decoder_budget;
    use std::time::Duration;

    #[test]
    fn decoder_cannot_spend_the_render_reserve() {
        let ms = Duration::from_millis;
        for (remaining, budget) in [
            (None, 8),
            (Some(50), 8),
            (Some(10), 8),
            (Some(5), 3),
            (Some(2), 0),
            (Some(0), 0),
        ] {
            assert_eq!(decoder_budget(ms(10), remaining.map(ms)), ms(budget));
        }
    }
}
