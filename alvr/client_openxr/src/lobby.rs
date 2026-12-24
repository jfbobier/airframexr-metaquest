use crate::{
    graphics::{self, ProjectionLayerAlphaConfig, ProjectionLayerBuilder},
    interaction::{self, InteractionContext},
};
use alvr_common::{
    glam::{UVec2, Vec3},
    parking_lot::RwLock,
    Pose, LEFT_TRIGGER_VALUE_ID, RIGHT_TRIGGER_VALUE_ID,
};
use alvr_graphics::{
    panel_hit, GraphicsContext, LobbyPointer, LobbyRenderer, LobbyViewParams, PanelButton,
    PanelPage, PanelState, SDR_FORMAT_VK,
};
use openxr as xr;
use std::{
    rc::Rc,
    sync::Arc,
    time::{Duration, Instant},
};

const TRIGGER_DOWN: f32 = 0.7;
const TRIGGER_UP: f32 = 0.4;

// Holding minus or plus repeats it
const REPEAT_DELAY: Duration = Duration::from_millis(450);
const REPEAT_INTERVAL: Duration = Duration::from_millis(70);
// The headset height readout is redrawn at most this often
const HEIGHT_READOUT_INTERVAL: Duration = Duration::from_millis(250);
// The Wi-Fi reading (a few JNI calls) is refreshed this often
const WIFI_INTERVAL: Duration = Duration::from_secs(2);

struct Pointer {
    origin: Vec3,
    hit_point: Vec3,
    button: Option<PanelButton>,
    pressed: bool,
    just_pressed: bool,
    hand_idx: usize,
}

#[derive(Default)]
struct PanelInput {
    active: Option<(usize, PanelButton)>,
    repeat_at: Option<Instant>,
}

impl PanelInput {
    fn update(&mut self, panel: &mut PanelState, pointers: &[Pointer], now: Instant) {
        // A new click wins. Otherwise keep a held button on its original controller.
        let chosen = pointers
            .iter()
            .filter(|p| p.button.is_some())
            .max_by_key(|p| {
                (
                    p.just_pressed,
                    p.pressed && self.active.is_some_and(|(i, _)| p.hand_idx == i),
                    p.pressed,
                )
            });
        let held = chosen
            .filter(|p| p.pressed)
            .and_then(|p| p.button.map(|b| (p.hand_idx, b)));
        let page = panel.page;
        if let Some((_, button)) = held.filter(|_| chosen.is_some_and(|p| p.just_pressed)) {
            panel.activate(button);
            self.active = held;
            self.repeat_at = button.repeats().then(|| now + REPEAT_DELAY);
        } else if held != self.active {
            *self = Self::default();
        } else if let (Some((_, button)), Some(due)) = (held, self.repeat_at) {
            if now >= due {
                panel.activate(button);
                self.repeat_at = Some(now + REPEAT_INTERVAL);
            }
        }
        // Wi-Fi and Back overlap. A held trigger must not click through a page change.
        if panel.page != page {
            *self = Self::default();
            panel.hovered = None;
        } else {
            panel.hovered = chosen.and_then(|p| p.button);
        }
        panel.pressed = self.active.map(|(_, b)| b);
    }
}

pub struct Lobby {
    xr_session: xr::Session<xr::Vulkan>,
    interaction_ctx: Arc<RwLock<InteractionContext>>,
    reference_space: xr::Space,
    swapchains: [xr::Swapchain<xr::Vulkan>; 2],
    view_resolution: UVec2,
    reference_space_type: xr::ReferenceSpaceType,
    renderer: LobbyRenderer,

    // Welcome panel
    panel_state: PanelState,
    drawn_panel_state: PanelState,
    offset_unsaved: bool,
    input: PanelInput,
    last_height_readout: Option<Instant>,
    last_wifi_read: Option<Instant>,
    trigger_down: [bool; 2],
}

impl Lobby {
    pub fn new(
        xr_session: xr::Session<xr::Vulkan>,
        gfx_ctx: Rc<GraphicsContext>,
        interaction_ctx: Arc<RwLock<InteractionContext>>,
        view_resolution: UVec2,
        initial_hud_message: &str,
    ) -> Self {
        let reference_space_type = if xr_session.instance().exts().ext_local_floor.is_some() {
            xr::ReferenceSpaceType::LOCAL_FLOOR_EXT
        } else {
            // The Quest 1 doesn't support LOCAL_FLOOR_EXT, recentering is required for AppLab, but
            // the Quest 1 is excluded from AppLab anyway.
            xr::ReferenceSpaceType::STAGE
        };

        let reference_space = interaction::get_reference_space(&xr_session, reference_space_type);

        let swapchains = [
            graphics::create_swapchain(&xr_session, &gfx_ctx, view_resolution, SDR_FORMAT_VK, None),
            graphics::create_swapchain(&xr_session, &gfx_ctx, view_resolution, SDR_FORMAT_VK, None),
        ];

        let mut panel_state = PanelState {
            heights: alvr_client_core::height_presets(),
            last_session: alvr_client_core::last_session(),
            ..Default::default()
        };
        panel_state.set_hud_message(initial_hud_message);

        let renderer = LobbyRenderer::new(
            gfx_ctx,
            view_resolution,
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
            &panel_state,
        );

        Self {
            xr_session,
            interaction_ctx,
            reference_space,
            swapchains,
            view_resolution,
            reference_space_type,
            renderer,
            drawn_panel_state: panel_state.clone(),
            panel_state,
            offset_unsaved: false,
            input: PanelInput::default(),
            last_height_readout: None,
            last_wifi_read: None,
            trigger_down: [false; 2],
        }
    }

    pub fn update_reference_space(&mut self) {
        self.reference_space =
            interaction::get_reference_space(&self.xr_session, self.reference_space_type);
    }

    pub fn refresh_last_session(&mut self) {
        self.panel_state.last_session = alvr_client_core::last_session();
        self.panel_state.page = PanelPage::Home;
        self.panel_state.hovered = None;
        self.panel_state.pressed = None;
        self.panel_state.headset_height_cm = None;
        self.last_wifi_read = None;
        self.last_height_readout = None;
        self.input = PanelInput::default();
        // Wait for a release if a trigger is still down when the game ends.
        self.trigger_down = [true; 2];
    }

    pub fn save_height(&mut self) {
        if self.offset_unsaved {
            alvr_client_core::save_height_presets(self.panel_state.heights);
            self.offset_unsaved = false;
        }
    }

    pub fn update_hud_message(&mut self, message: &str) {
        self.panel_state.set_hud_message(message);
    }

    // Whether the controller trigger (with a little hysteresis) is held
    fn trigger_pressed(&self, hand_idx: usize) -> bool {
        let id = if hand_idx == 0 {
            *LEFT_TRIGGER_VALUE_ID
        } else {
            *RIGHT_TRIGGER_VALUE_ID
        };

        let value = match self.interaction_ctx.read().button_actions.get(&id) {
            Some(interaction::ButtonAction::Scalar(action)) => action
                .state(&self.xr_session, xr::Path::NULL)
                .map(|state| state.current_state)
                .unwrap_or(0.0),
            _ => 0.0,
        };

        if self.trigger_down[hand_idx] {
            value > TRIGGER_UP
        } else {
            value > TRIGGER_DOWN
        }
    }

    // Pointing rays of the controllers (aim pose, trigger), each with the panel button it lands on.
    fn pointers(&mut self, vsync_time: Duration) -> Vec<Pointer> {
        let mut pointers = vec![];

        for hand_idx in 0..2 {
            // Controller
            let aim_pose = interaction::get_aim_pose(
                &self.xr_session,
                &self.reference_space,
                vsync_time,
                &self.interaction_ctx.read().hands_interaction[hand_idx],
            );
            let trigger = self.trigger_pressed(hand_idx);
            let just_pressed = trigger && !self.trigger_down[hand_idx];
            self.trigger_down[hand_idx] = trigger;
            if let Some(pose) = aim_pose {
                let dir = pose.orientation * -Vec3::Z;
                if let Some(hit) = panel_hit(pose.position, dir, &self.panel_state) {
                    pointers.push(Pointer {
                        origin: pose.position,
                        hit_point: hit.point,
                        button: hit.button,
                        pressed: trigger,
                        just_pressed,
                        hand_idx,
                    });
                }
            }
        }

        pointers
    }

    pub fn render(&mut self, vsync_time: Duration) -> ProjectionLayerBuilder<'_> {
        let xr_vsync_time = xr::Time::from_nanos(vsync_time.as_nanos() as _);

        let (flags, maybe_views) = self
            .xr_session
            .locate_views(
                xr::ViewConfigurationType::PRIMARY_STEREO,
                xr_vsync_time,
                &self.reference_space,
            )
            .unwrap();

        let views = if flags.contains(xr::ViewStateFlags::ORIENTATION_VALID) {
            maybe_views
        } else {
            vec![crate::default_view(), crate::default_view()]
        };

        self.xr_session
            .sync_actions(&[(&self.interaction_ctx.read().action_set).into()])
            .ok();

        // Controllers only: the lobby draws no hand skeleton and no body
        let hand_data: [(Option<alvr_common::DeviceMotion>, Option<[Pose; 26]>); 2] =
            [(None, None), (None, None)];
        let additional_motions: Option<Vec<alvr_common::DeviceMotion>> = None;

        // Welcome panel: pointing, clicking, the height offset
        let head = Pose {
            position: (crate::from_xr_pose(views[0].pose).position
                + crate::from_xr_pose(views[1].pose).position)
                / 2.0,
            orientation: crate::from_xr_pose(views[0].pose).orientation,
        };
        let pointers = self.pointers(vsync_time);

        let now = Instant::now();
        let before = self.panel_state.heights;
        self.input.update(&mut self.panel_state, &pointers, now);
        self.offset_unsaved |= before != self.panel_state.heights;
        // Coalesce held +/- into one write. Preset selections and Reset save immediately.
        if self.input.repeat_at.is_none() {
            self.save_height();
        }

        if self.panel_state.page == PanelPage::Home
            && self
                .last_height_readout
                .is_none_or(|t| now.duration_since(t) > HEIGHT_READOUT_INTERVAL)
        {
            self.last_height_readout = Some(now);
            self.panel_state.headset_height_cm = flags
                .contains(
                    xr::ViewStateFlags::POSITION_VALID | xr::ViewStateFlags::ORIENTATION_VALID,
                )
                .then(|| (head.position.y * 100.0).round() as i32);
        }
        if self.panel_state.page != PanelPage::Report
            && self
                .last_wifi_read
                .is_none_or(|t| now.duration_since(t) > WIFI_INTERVAL)
        {
            self.last_wifi_read = Some(now);
            self.panel_state.wifi = alvr_system_info::wifi_link().map(|w| {
                (
                    w.frequency_mhz as u32,
                    w.rssi_dbm,
                    w.link_mbps.max(0) as u32,
                )
            });
        }

        if self.panel_state != self.drawn_panel_state {
            self.renderer.update_panel(&self.panel_state);
            self.drawn_panel_state = self.panel_state.clone();
        }

        let lobby_pointers = pointers
            .iter()
            .map(|p| LobbyPointer {
                origin: p.origin,
                end: p.hit_point,
                pressed: p.pressed,
            })
            .collect::<Vec<_>>();

        let left_swapchain_idx = self.swapchains[0].acquire_image().unwrap();
        let right_swapchain_idx = self.swapchains[1].acquire_image().unwrap();

        self.swapchains[0]
            .wait_image(xr::Duration::INFINITE)
            .unwrap();
        self.swapchains[1]
            .wait_image(xr::Duration::INFINITE)
            .unwrap();

        self.renderer.render(
            [
                LobbyViewParams {
                    pose: crate::from_xr_pose(views[0].pose),
                    fov: crate::from_xr_fov(views[0].fov),
                    swapchain_index: left_swapchain_idx,
                },
                LobbyViewParams {
                    pose: crate::from_xr_pose(views[1].pose),
                    fov: crate::from_xr_fov(views[1].fov),
                    swapchain_index: right_swapchain_idx,
                },
            ],
            hand_data,
            additional_motions,
            None,
            None,
            &lobby_pointers,
            false,
            cfg!(debug_assertions),
        );

        self.swapchains[0].release_image().unwrap();
        self.swapchains[1].release_image().unwrap();

        let rect = xr::Rect2Di {
            offset: xr::Offset2Di { x: 0, y: 0 },
            extent: xr::Extent2Di {
                width: self.view_resolution.x as _,
                height: self.view_resolution.y as _,
            },
        };

        ProjectionLayerBuilder::new(
            &self.reference_space,
            [
                xr::CompositionLayerProjectionView::new()
                    .pose(views[0].pose)
                    .fov(views[0].fov)
                    .sub_image(
                        xr::SwapchainSubImage::new()
                            .swapchain(&self.swapchains[0])
                            .image_array_index(0)
                            .image_rect(rect),
                    ),
                xr::CompositionLayerProjectionView::new()
                    .pose(views[1].pose)
                    .fov(views[1].fov)
                    .sub_image(
                        xr::SwapchainSubImage::new()
                            .swapchain(&self.swapchains[1])
                            .image_array_index(0)
                            .image_rect(rect),
                    ),
            ],
            Some(ProjectionLayerAlphaConfig {
                premultiplied: true,
            }),
            None,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use PanelButton::*;

    fn pointer(hand_idx: usize, button: PanelButton, just_pressed: bool) -> Pointer {
        Pointer {
            origin: Vec3::ZERO,
            hit_point: Vec3::ZERO,
            button: Some(button),
            pressed: true,
            hand_idx,
            just_pressed,
        }
    }

    #[test]
    fn one_pull_cannot_open_and_close_wifi() {
        let mut panel = PanelState::default();
        let mut input = PanelInput::default();
        let now = Instant::now();
        input.update(&mut panel, &[pointer(0, Wifi, true)], now);
        assert_eq!(panel.page, PanelPage::Wifi);
        assert!(panel.pressed.is_none());
        input.update(&mut panel, &[pointer(0, Back, false)], now + REPEAT_DELAY);
        assert_eq!(panel.page, PanelPage::Wifi);
        input.update(&mut panel, &[], now + REPEAT_DELAY);
        input.update(&mut panel, &[pointer(0, Back, true)], now + REPEAT_DELAY);
        assert_eq!(panel.page, PanelPage::Home);
    }

    #[test]
    fn repeat_requires_the_same_controller_and_target() {
        let mut panel = PanelState::default();
        let mut input = PanelInput::default();
        let now = Instant::now();
        input.update(&mut panel, &[pointer(1, Plus, true)], now);
        assert_eq!(panel.heights.offset(), 1);
        let due = now + REPEAT_DELAY;
        input.update(
            &mut panel,
            &[pointer(1, Plus, false)],
            due - Duration::from_millis(1),
        );
        assert_eq!(panel.heights.offset(), 1);
        input.update(&mut panel, &[pointer(1, Plus, false)], due);
        assert_eq!(panel.heights.offset(), 2);
        input.update(
            &mut panel,
            &[pointer(1, Plus, false)],
            due + REPEAT_INTERVAL,
        );
        assert_eq!(panel.heights.offset(), 3);
        input.update(
            &mut panel,
            &[pointer(0, Plus, false)],
            due + REPEAT_INTERVAL * 2,
        );
        assert!(input.repeat_at.is_none());
        input.update(
            &mut panel,
            &[pointer(0, Reset, false)],
            due + REPEAT_INTERVAL * 3,
        );
        assert_eq!(panel.heights.offset(), 3);
    }
}
