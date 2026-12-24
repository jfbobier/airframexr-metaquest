//! CPU-rasterized welcome panel. Its hit targets share the four lobby quads' geometry.
//! The static background is baked once. The lobby uploads a new texture on state changes only.
use crate::{HeightPresets, LastSession, HEIGHT_OFFSET_RANGE_CM};
use alvr_common::glam::{Quat, Vec2, Vec3};
use alvr_session::CodecType;
use glyph_brush_layout::{
    ab_glyph::{Font, FontRef, ScaleFont},
    FontId, GlyphPositioner, HorizontalAlign, Layout, SectionGeometry, SectionText, VerticalAlign,
};
use std::f32::consts::FRAC_PI_2;

pub(crate) const HUD_DIST: f32 = 5.0;
pub(crate) const HUD_SIDE: f32 = 3.5;
pub(crate) const HUD_TEXTURE_SIDE: usize = 1024;
const SIDE: i32 = HUD_TEXTURE_SIDE as i32;
const ART: &[u8; 420 * 414 * 4] = include_bytes!("../resources/quest_lobby.rgba");

type Rgba = [u8; 4];
const NAVY: Rgba = [8, 24, 42, 255];
const CARD: Rgba = [16, 37, 60, 255];
const LINE: Rgba = [43, 70, 96, 255];
const BLUE: Rgba = [20, 92, 179, 255];
const ICE: Rgba = [113, 235, 253, 255];
const WHITE: Rgba = [244, 250, 255, 255];
const MUTED: Rgba = [176, 199, 222, 255];
const AMBER: Rgba = [255, 201, 115, 255];
const BUTTON: Rgba = [26, 57, 89, 255];

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum PanelPage {
    #[default]
    Home,
    Wifi,
    Report,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum PanelButton {
    Wifi,
    Seated,
    Standing,
    Minus,
    Plus,
    Reset,
    Report,
    Back,
}

#[derive(Clone, Copy)]
struct Rect {
    x0: f32,
    y0: f32,
    x1: f32,
    y1: f32,
}

const fn rect(x0: f32, y0: f32, x1: f32, y1: f32) -> Rect {
    Rect { x0, y0, x1, y1 }
}

impl PanelButton {
    fn bounds(self) -> Rect {
        match self {
            Self::Wifi => rect(543., 47., 964., 133.),
            Self::Seated => rect(473., 481., 684., 559.),
            Self::Standing => rect(692., 481., 925., 559.),
            Self::Minus => rect(96., 584., 231., 690.),
            Self::Plus => rect(793., 584., 928., 690.),
            Self::Reset => rect(748., 715., 937., 791.),
            Self::Report => rect(60., 828., 964., 941.),
            Self::Back => rect(740., 47., 964., 133.),
        }
    }

    pub fn repeats(self) -> bool {
        matches!(self, Self::Minus | Self::Plus)
    }
}

#[derive(Clone, PartialEq, Default)]
pub struct PanelState {
    pub page: PanelPage,
    pub hostname: String,
    pub ip: String,
    pub status: String,
    pub headset_height_cm: Option<i32>,
    pub heights: HeightPresets,
    pub last_session: Option<LastSession>,
    /// Frequency in MHz, RSSI in dBm and link rate in Mbps.
    pub wifi: Option<(u32, i32, u32)>,
    pub hovered: Option<PanelButton>,
    pub pressed: Option<PanelButton>,
}

impl PanelState {
    pub fn set_hud_message(&mut self, message: &str) {
        let (info, status) = message.split_once("\n\n").unwrap_or(("", message));
        for line in info.lines() {
            if let Some(name) = line.strip_prefix("hostname: ") {
                self.hostname = name.trim().to_owned();
            }
            if let Some(ip) = line.strip_prefix("IP: ") {
                self.ip = ip.trim().to_owned();
            }
        }
        self.status = status.trim().to_owned();
    }

    fn enabled(&self, b: PanelButton) -> bool {
        if self.page != PanelPage::Home {
            return b == PanelButton::Back;
        }
        match b {
            PanelButton::Back => false,
            PanelButton::Report => self.last_session.is_some(),
            PanelButton::Minus => self.heights.offset() > *HEIGHT_OFFSET_RANGE_CM.start(),
            PanelButton::Plus => self.heights.offset() < *HEIGHT_OFFSET_RANGE_CM.end(),
            PanelButton::Reset => self.heights.offset() != 0,
            _ => true,
        }
    }

    pub fn activate(&mut self, button: PanelButton) {
        if !self.enabled(button) {
            return;
        }
        let offset = self.heights.offset();
        match button {
            PanelButton::Wifi => self.page = PanelPage::Wifi,
            PanelButton::Report => self.page = PanelPage::Report,
            PanelButton::Back => self.page = PanelPage::Home,
            PanelButton::Seated => self.heights.standing = false,
            PanelButton::Standing => self.heights.standing = true,
            PanelButton::Minus => self.heights.set_offset(offset - 1),
            PanelButton::Plus => self.heights.set_offset(offset + 1),
            PanelButton::Reset => self.heights.set_offset(0),
        }
    }

    fn pick_button(&self, point: Vec2) -> Option<PanelButton> {
        use PanelButton::*;
        [Wifi, Seated, Standing, Minus, Plus, Reset, Report, Back]
            .into_iter()
            .find(|b| {
                let r = b.bounds();
                // Keep adjacent preset hitboxes disjoint.
                let dx = if matches!(b, Seated | Standing) {
                    3.0
                } else {
                    10.0
                };
                self.enabled(*b)
                    && point.x >= r.x0 - dx
                    && point.x <= r.x1 + dx
                    && point.y >= r.y0 - 10.
                    && point.y <= r.y1 + 10.
            })
    }
}
pub struct PanelHit {
    pub point: Vec3,
    pub distance: f32,
    pub button: Option<PanelButton>,
}

/// Where a ray (in the lobby's reference space) meets the panel, as the four HUD quads are placed:
/// rotated by 90 degrees steps around the user, `HUD_DIST` away, resting on the floor.
pub fn panel_hit(origin: Vec3, dir: Vec3, state: &PanelState) -> Option<PanelHit> {
    let dir = dir.normalize_or_zero();
    let mut best: Option<PanelHit> = None;

    for i in 0..4 {
        let inverse = Quat::from_rotation_y(FRAC_PI_2 * i as f32).inverse();
        let o = inverse * origin;
        let d = inverse * dir;

        if d.z >= -1e-4 {
            continue;
        }
        let t = (-HUD_DIST - o.z) / d.z;
        if t <= 0.0 {
            continue;
        }
        let p = o + d * t;
        if p.x.abs() > HUD_SIDE / 2.0 || p.y < 0.0 || p.y > HUD_SIDE {
            continue;
        }

        let px = Vec2::new(
            (p.x / HUD_SIDE + 0.5) * HUD_TEXTURE_SIDE as f32,
            (0.5 - (p.y - HUD_SIDE / 2.0) / HUD_SIDE) * HUD_TEXTURE_SIDE as f32,
        );
        if best.as_ref().is_none_or(|b| t < b.distance) {
            best = Some(PanelHit {
                point: origin + dir * t,
                distance: t,
                button: state.pick_button(px),
            });
        }
    }

    best
}

struct Canvas {
    px: Vec<u8>,
    font: FontRef<'static>,
}

impl Canvas {
    // Straight-alpha "over" of a colour with an extra coverage factor
    fn blend(&mut self, x: i32, y: i32, color: Rgba, coverage: f32) {
        if x < 0 || y < 0 || x >= SIDE || y >= SIDE {
            return;
        }
        let sa = color[3] as f32 / 255.0 * coverage;
        if sa <= 0.0 {
            return;
        }
        let i = ((y * SIDE + x) * 4) as usize;
        if sa >= 1.0 {
            self.px[i..i + 4].copy_from_slice(&color);
            return;
        }
        let da = self.px[i + 3] as f32 / 255.0;
        let oa = sa + da * (1.0 - sa);
        for k in 0..3 {
            let dst = self.px[i + k] as f32;
            self.px[i + k] = ((color[k] as f32 * sa + dst * da * (1.0 - sa)) / oa).round() as u8;
        }
        self.px[i + 3] = (oa * 255.0).round() as u8;
    }

    fn fill_round_rect(&mut self, r: Rect, radius: f32, color: Rgba) {
        let (cx, cy) = ((r.x0 + r.x1) / 2.0, (r.y0 + r.y1) / 2.0);
        let (hx, hy) = ((r.x1 - r.x0) / 2.0, (r.y1 - r.y0) / 2.0);
        let radius = radius.min(hx).min(hy);

        for y in (r.y0.floor() as i32).max(0)..(r.y1.ceil() as i32).min(SIDE) {
            let x0 = (r.x0.floor() as i32).max(0);
            let x1 = (r.x1.ceil() as i32).min(SIDE);
            // Most of each card is solid. Avoid a distance calculation and blend per pixel.
            if color[3] == 255
                && x0 as f32 == r.x0
                && x1 as f32 == r.x1
                && y as f32 >= r.y0 + radius
                && (y + 1) as f32 <= r.y1 - radius
            {
                let line =
                    &mut self.px[((y * SIDE + x0) * 4) as usize..((y * SIDE + x1) * 4) as usize];
                for px in line.chunks_exact_mut(4) {
                    px.copy_from_slice(&color);
                }
                continue;
            }
            for x in x0..x1 {
                let qx = (x as f32 + 0.5 - cx).abs() - (hx - radius);
                let qy = (y as f32 + 0.5 - cy).abs() - (hy - radius);
                let dist = qx.max(0.0).hypot(qy.max(0.0)) + qx.max(qy).min(0.0) - radius;
                self.blend(x, y, color, (0.5 - dist).clamp(0.0, 1.0));
            }
        }
    }

    // A filled round rectangle with an outline of `border` pixels
    fn framed_round_rect(&mut self, r: Rect, radius: f32, border: f32, fill: Rgba, frame: Rgba) {
        self.fill_round_rect(r, radius, frame);
        self.fill_round_rect(
            rect(r.x0 + border, r.y0 + border, r.x1 - border, r.y1 - border),
            (radius - border).max(0.0),
            fill,
        );
    }

    // The small atlas holds the outlined brand, lobby illustration and eight monochrome icons.
    fn blit(&mut self, x: i32, y: i32, src: (i32, i32, i32, i32), tint: Option<Rgba>) {
        let (left, top, width, height) = src;
        for dy in 0..height {
            for dx in 0..width {
                let i = (((top + dy) * 420 + left + dx) * 4) as usize;
                if ART[i + 3] != 0 {
                    let mut px = tint.unwrap_or([ART[i], ART[i + 1], ART[i + 2], 255]);
                    px[3] = ART[i + 3];
                    self.blend(x + dx, y + dy, px, 1.);
                }
            }
        }
    }

    fn icon(&mut self, id: Icon, x: i32, y: i32, color: Rgba) {
        self.blit(x - 24, y - 24, (id as i32 * 48, 366, 48, 48), Some(color));
    }
    #[expect(clippy::too_many_arguments)]
    fn draw_text(
        &mut self,
        font: &FontRef,
        text: &str,
        size: f32,
        color: Rgba,
        position: (f32, f32),
        h_align: HorizontalAlign,
        v_align: VerticalAlign,
    ) {
        let glyphs = Layout::default()
            .h_align(h_align)
            .v_align(v_align)
            .calculate_glyphs(
                &[font],
                &SectionGeometry {
                    screen_position: position,
                    ..Default::default()
                },
                &[SectionText {
                    text,
                    scale: size.into(),
                    font_id: FontId(0),
                }],
            );

        let scaled_font = font.as_scaled(size);
        for section_glyph in glyphs {
            if let Some(outlined) = scaled_font.outline_glyph(section_glyph.glyph) {
                let bounds = outlined.px_bounds();
                outlined.draw(|x, y, coverage| {
                    self.blend(
                        x as i32 + bounds.min.x as i32,
                        y as i32 + bounds.min.y as i32,
                        color,
                        coverage,
                    );
                });
            }
        }
    }

    /// Keep even unexpected network errors and IPv6 addresses inside their column.
    fn label(
        &mut self,
        text: &str,
        size: f32,
        ink: Rgba,
        at: (f32, f32),
        align: HorizontalAlign,
        max_width: f32,
    ) {
        let font = self.font.clone();
        let scale = font.as_scaled(size);
        let width = |s: &str| {
            s.chars()
                .map(|ch| scale.h_advance(scale.glyph_id(ch)))
                .sum::<f32>()
        };
        let natural = width(text);
        let factor = (max_width / natural.max(1.)).clamp(0.78, 1.);
        let mut shortened = String::new();
        let line = if natural * factor > max_width {
            let mut used = width("…");
            for ch in text.chars() {
                used += scale.h_advance(scale.glyph_id(ch));
                if used * factor > max_width {
                    break;
                }
                shortened.push(ch);
            }
            shortened.push('…');
            shortened.as_str()
        } else {
            text
        };
        self.draw_text(
            &font,
            line,
            size * factor,
            ink,
            at,
            align,
            VerticalAlign::Center,
        );
    }

    fn left(&mut self, text: &str, size: f32, ink: Rgba, x: f32, y: f32, width: f32) {
        self.label(text, size, ink, (x, y), HorizontalAlign::Left, width);
    }
    fn center(&mut self, text: &str, size: f32, ink: Rgba, x: f32, y: f32, width: f32) {
        self.label(text, size, ink, (x, y), HorizontalAlign::Center, width);
    }
    fn right(&mut self, text: &str, size: f32, ink: Rgba, x: f32, y: f32, width: f32) {
        self.label(text, size, ink, (x, y), HorizontalAlign::Right, width);
    }

    fn button(&mut self, state: &PanelState, b: PanelButton, radius: f32, normal: Rgba) -> Rgba {
        let (fill, border, ink) = if !state.enabled(b) {
            (CARD, LINE, [117, 144, 171, 255])
        } else if state.pressed == Some(b) {
            (BLUE, ICE, WHITE)
        } else if state.hovered == Some(b) {
            ([33, 75, 115, 255], ICE, WHITE)
        } else if normal == BLUE {
            (BLUE, [61, 147, 250, 255], WHITE)
        } else {
            (normal, LINE, WHITE)
        };
        self.framed_round_rect(
            b.bounds(),
            radius,
            if border == ICE { 4. } else { 2. },
            fill,
            border,
        );
        ink
    }

    fn row(&mut self, index: u32, title: &str, value: &str) {
        let y = 494. + index as f32 * 83.;
        if index > 0 {
            self.fill_round_rect(rect(98., y - 42., 926., y - 40.), 1., LINE);
        }
        self.left(title, 36., MUTED, 98., y, 363.);
        self.right(value, 37., WHITE, 926., y, 443.);
    }
}

#[derive(Clone, Copy)]
enum Icon {
    Wifi,
    Right,
    Left,
    Arrow,
    Seated,
    Standing,
    Reset,
    History,
}

fn font() -> FontRef<'static> {
    FontRef::try_from_slice(include_bytes!("../resources/Ubuntu-Medium.ttf")).unwrap()
}

pub(crate) fn render_static() -> Vec<u8> {
    let mut c = Canvas {
        px: vec![0; HUD_TEXTURE_SIDE * HUD_TEXTURE_SIDE * 4],
        font: font(),
    };
    c.framed_round_rect(
        rect(18., 18., 1006., 1006.),
        60.,
        2.,
        NAVY,
        [69, 111, 144, 255],
    );
    c.blit(48, 45, (0, 0, 420, 89), None);

    let hero = rect(60., 154., 964., 430.);
    c.framed_round_rect(hero, 36., 2., [13, 45, 79, 255], [46, 84, 123, 255]);
    // Only composite the illustration on lobby creation.
    c.blit(543, 154, (0, 90, 418, 276), None);
    c.framed_round_rect(rect(60., 452., 964., 806.), 36., 2., CARD, LINE);
    c.left("Height offset", 46., WHITE, 96., 520., 350.);
    c.fill_round_rect(rect(465., 473., 933., 567.), 25., [7, 22, 39, 255]);
    c.fill_round_rect(rect(96., 704., 928., 706.), 1., LINE);
    c.center(
        "Height applies at stream start",
        31.,
        MUTED,
        512.,
        966.,
        860.,
    );
    c.px
}

fn band(mhz: u32) -> &'static str {
    match mhz {
        2400..=2500 => "2.4 GHz",
        4900..=5924 => "5 GHz",
        5925..=7125 => "6 GHz",
        _ => "Wi-Fi",
    }
}

fn fallback(s: &str) -> &str {
    if s.is_empty() {
        "Unavailable"
    } else {
        s
    }
}

impl PanelState {
    fn status_text(&self) -> (&str, String, String, Rgba) {
        let first = self.status.lines().next().unwrap_or("");
        match first {
            ""
            | "Searching for the AirFrameXR streamer..."
            | "Trying to connect to localhost..." => (
                "Looking for your PC",
                "On your PC, click Find headset…".into(),
                if self.hostname.is_empty() {
                    "and select this headset.".into()
                } else {
                    format!("and choose {}.", self.hostname)
                },
                ICE,
            ),
            "Successful connection!" | "The stream will begin soon" => (
                "Starting stream",
                "Your PC is connected.".into(),
                "Streaming starts automatically.".into(),
                ICE,
            ),
            "The streamer is restarting" => (
                "PC reconnecting",
                "The streamer is restarting.".into(),
                "Waiting for your PC…".into(),
                ICE,
            ),
            "The streamer has disconnected." => (
                "Stream ended",
                "The PC disconnected.".into(),
                "Waiting for the next stream…".into(),
                MUTED,
            ),
            "Connection error:" => (
                "Connection issue",
                self.status
                    .lines()
                    .nth(1)
                    .unwrap_or("Could not start streaming.")
                    .into(),
                "See the streamer for details.".into(),
                AMBER,
            ),
            "Connection timeout." | "Cannot connect to the streamer." => (
                "Can’t reach your PC",
                "Check that both devices are".into(),
                "on the same network.".into(),
                AMBER,
            ),
            _ => (
                "Connection issue",
                first.into(),
                self.status
                    .lines()
                    .nth(1)
                    .unwrap_or("Check the streamer on your PC.")
                    .into(),
                AMBER,
            ),
        }
    }

    fn draw_home(&self, c: &mut Canvas) {
        use PanelButton::*;
        let ink = c.button(self, Wifi, 43., CARD);
        let link = self
            .wifi
            .map(|(mhz, dbm, _)| format!("{}   ·   {dbm} dBm", band(mhz)))
            .unwrap_or_else(|| "Wi-Fi unavailable".into());
        c.icon(
            Icon::Wifi,
            592,
            90,
            if self.wifi.is_some() { ICE } else { MUTED },
        );
        c.center(&link, 35., ink, 755., 90., 273.);
        c.icon(Icon::Right, 925, 90, MUTED);

        let (title, line1, line2, dot) = self.status_text();
        c.fill_round_rect(rect(93., 203., 113., 223.), 10., dot);
        c.left(title, 58., WHITE, 132., 213., 427.);
        c.left(&line1, 36., MUTED, 96., 281., 465.);
        c.left(&line2, 36., WHITE, 96., 324., 465.);
        let ip = if self.ip.is_empty() {
            "Automatic connection".into()
        } else {
            format!("Headset IP   {}", self.ip)
        };
        c.left(&ip, 30., MUTED, 96., 388., 465.);

        for (b, name, icon, selected) in [
            (Seated, "Seated", Icon::Seated, !self.heights.standing),
            (Standing, "Standing", Icon::Standing, self.heights.standing),
        ] {
            let ink = c.button(
                self,
                b,
                20.,
                if selected { BLUE } else { [10, 26, 44, 255] },
            );
            let x = b.bounds().x0;
            let color = if selected || self.hovered == Some(b) {
                ink
            } else {
                MUTED
            };
            c.icon(icon, x as i32 + 40, 520, color);
            c.left(name, 35., color, x + 69., 520., b.bounds().x1 - x - 81.);
        }

        for b in [Minus, Plus] {
            let ink = c.button(self, b, 26., BUTTON);
            let r = b.bounds();
            let x = (r.x0 + r.x1) * 0.5;
            c.fill_round_rect(rect(x - 25., 633., x + 25., 641.), 4., ink);
            if b == Plus {
                c.fill_round_rect(rect(x - 4., 612., x + 4., 662.), 4., ink);
            }
        }
        let n = self.heights.offset();
        let offset = if n == 0 { "0".into() } else { format!("{n:+}") };
        let scale = c.font.as_scaled(96.);
        let number_width: f32 = offset
            .chars()
            .map(|ch| scale.h_advance(scale.glyph_id(ch)))
            .sum();
        let x = 512. - (number_width + 74.) / 2.;
        c.left(&offset, 96., WHITE, x, 634., 320.);
        c.left("cm", 48., MUTED, x + number_width + 15., 650., 77.);
        if let Some(h) = self.headset_height_cm {
            c.left(
                &format!("Headset  {:.2} m", h as f32 / 100.),
                35.,
                MUTED,
                96.,
                753.,
                254.,
            );
            c.icon(Icon::Arrow, 386, 753, MUTED);
            c.left(
                &format!("In game  ≈ {:.2} m", (h + n) as f32 / 100.),
                35.,
                WHITE,
                425.,
                753.,
                297.,
            );
        } else {
            c.left("Waiting for height tracking…", 35., MUTED, 96., 753., 610.);
        }
        let ink = c.button(self, Reset, 22., CARD);
        c.icon(Icon::Reset, 794, 753, ink);
        c.left("Reset", 34., ink, 831., 753., 91.);

        let ink = c.button(self, Report, 32., CARD);
        c.icon(
            Icon::History,
            117,
            885,
            if self.last_session.is_some() {
                ICE
            } else {
                ink
            },
        );
        c.left("Last stream", 38., ink, 159., 884., 239.);
        if let Some(s) = self.last_session {
            c.right(&s.resolution(), 39., WHITE, 864., 884., 461.);
            c.icon(Icon::Right, 917, 885, MUTED);
        } else {
            c.right("No stream yet", 35., MUTED, 922., 884., 475.);
        }
    }
    fn draw_details(&self, c: &mut Canvas) {
        let ink = c.button(self, PanelButton::Back, 24., BUTTON);
        c.icon(Icon::Left, 787, 90, ink);
        c.left("Back", 37., ink, 832., 90., 105.);
        // Replace just the home content, leaving the logo and outside edge in place.
        c.fill_round_rect(rect(56., 149., 968., 988.), 0., NAVY);
        c.framed_round_rect(
            rect(60., 159., 964., 413.),
            36.,
            2.,
            [13, 48, 83, 255],
            LINE,
        );
        c.framed_round_rect(rect(60., 435., 964., 888.), 36., 2., CARD, LINE);
        if self.page == PanelPage::Wifi {
            c.icon(Icon::Wifi, 117, 220, ICE);
            c.left("Wi-Fi signal", 39., ICE, 160., 220., 645.);
            if let Some((mhz, dbm, rate)) = self.wifi {
                let quality = match dbm {
                    -50.. => "Excellent",
                    -60..=-51 => "Good",
                    -70..=-61 => "Fair",
                    _ => "Weak",
                };
                c.left(
                    &format!("{dbm} dBm   ·   {quality}"),
                    64.,
                    WHITE,
                    96.,
                    296.,
                    803.,
                );
                c.left("Current signal at the headset", 33., MUTED, 96., 362., 826.);
                c.row(0, "Band", band(mhz));
                c.row(1, "Frequency", &format!("{mhz} MHz"));
                c.row(
                    2,
                    "Link speed",
                    &if rate == 0 {
                        "Unavailable".into()
                    } else {
                        format!("{rate} Mbps")
                    },
                );
            } else {
                c.left("Reading unavailable", 59., WHITE, 96., 296., 803.);
                c.left(
                    "A wired connection can still work.",
                    34.,
                    MUTED,
                    96.,
                    362.,
                    826.,
                );
                for (i, key) in ["Band", "Frequency", "Link speed"].into_iter().enumerate() {
                    c.row(i as u32, key, "Unavailable");
                }
            }
            c.row(3, "Headset", fallback(&self.hostname));
            c.row(4, "Local IP", fallback(&self.ip));
        } else if let Some(s) = self.last_session {
            c.icon(Icon::History, 117, 220, ICE);
            c.left("Last stream", 39., ICE, 160., 220., 640.);
            c.left(&s.resolution(), 58., WHITE, 96., 294., 825.);
            if let Some(r) = s.report {
                let time = if r.seconds < 60 {
                    format!("{} s", r.seconds)
                } else {
                    format!("{} min {:02} s", r.seconds / 60, r.seconds % 60)
                };
                c.left(
                    &format!("Per eye   ·   {time}"),
                    34.,
                    MUTED,
                    96.,
                    360.,
                    815.,
                );
                c.row(
                    0,
                    "Video codec",
                    match r.codec {
                        Some(CodecType::AV1) => "AV1",
                        Some(CodecType::Hevc) => "HEVC",
                        Some(CodecType::H264) => "H.264",
                        None => "Unavailable",
                    },
                );
                c.row(
                    1,
                    "Requested bitrate",
                    &r.requested_mbps
                        .map(|v| format!("{v} Mbps"))
                        .unwrap_or_else(|| "Adaptive".into()),
                );
                c.row(
                    2,
                    "Average received",
                    &match r.received_mbps {
                        Some(v) => format!("{v} Mbps"),
                        None if r.seconds < 10 => "Under 10 seconds".into(),
                        None => "Unavailable".into(),
                    },
                );
                c.row(3, "Decode time · p95", &timing(r.decode_p95));
                c.row(4, "Decoder queue · p95", &timing(r.queue_p95));
            } else {
                c.left("Per eye", 34., MUTED, 96., 360., 814.);
                c.center(
                    "Only the stream size and refresh rate",
                    39.,
                    WHITE,
                    512.,
                    614.,
                    830.,
                );
                c.center(
                    "were saved by the previous app.",
                    39.,
                    WHITE,
                    512.,
                    671.,
                    830.,
                );
            }
        }
        let (title, _, _, _) = self.status_text();
        c.center(title, 33., MUTED, 512., 942., 840.);
    }
}

fn timing(v: Option<u32>) -> String {
    match v {
        None => "Unavailable".into(),
        Some(1000..) => "100+ ms".into(),
        Some(t) => format!("{}.{:01} ms", t / 10, t % 10),
    }
}

pub(crate) fn render(base: &[u8], state: &PanelState) -> Vec<u8> {
    let mut c = Canvas {
        px: base.to_vec(),
        font: font(),
    };
    if state.page == PanelPage::Home {
        state.draw_home(&mut c);
    } else {
        state.draw_details(&mut c);
    }
    c.px
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::StreamReport;

    fn sample() -> PanelState {
        let mut s = PanelState {
            headset_height_cm: Some(123),
            last_session: Some(LastSession {
                width: 2912,
                height: 2560,
                hz: 90,
                report: Some(StreamReport {
                    seconds: 1934,
                    codec: Some(CodecType::AV1),
                    requested_mbps: Some(250),
                    received_mbps: Some(204),
                    decode_p95: Some(48),
                    queue_p95: Some(61),
                }),
            }),
            wifi: Some((6055, -52, 2401)),
            ..Default::default()
        };
        s.heights.set_offset(38);
        s.set_hud_message("AirFrameXR client 20.14.1\nhostname: 0073.client\nIP: 192.168.1.12\n\nSearching for the AirFrameXR streamer...\nOn the PC, click \"Find headset...\"\nand pick this headset");
        s
    }

    #[test]
    fn home_controls_and_subpages_have_separate_targets() {
        use PanelButton::*;
        let mut s = sample();
        for b in [Wifi, Seated, Standing, Minus, Plus, Reset, Report] {
            let r = b.bounds();
            let center = Vec2::new((r.x0 + r.x1) * 0.5, (r.y0 + r.y1) * 0.5);
            assert_eq!(s.pick_button(center), Some(b));
            let target = Vec3::new(
                (center.x / SIDE as f32 - 0.5) * HUD_SIDE,
                (1. - center.y / SIDE as f32) * HUD_SIDE,
                -HUD_DIST,
            );
            for i in 0..4 {
                let origin = Vec3::new(0., 1.2, 0.);
                let dir = Quat::from_rotation_y(FRAC_PI_2 * i as f32) * target - origin;
                assert_eq!(panel_hit(origin, dir, &s).unwrap().button, Some(b));
            }
        }
        s.activate(Report);
        assert_eq!(s.pick_button(Vec2::new(843., 90.)), Some(Back));
        assert_eq!(s.pick_button(Vec2::new(161., 630.)), None);
        s.activate(Minus);
        assert_eq!(s.heights.offset(), 38);
        s.activate(Back);
        s.activate(Wifi);
        assert_eq!(s.page, PanelPage::Wifi);
        s.activate(Back);
        s.last_session = None;
        assert_eq!(s.pick_button(Vec2::new(297., 886.)), None);
    }

    #[test]
    fn changing_and_resetting_one_preset_leaves_the_other_alone() {
        use PanelButton::*;
        let mut s = sample();
        s.activate(Standing);
        s.activate(Minus);
        assert_eq!(s.heights.offset(), -1);
        s.activate(Reset);
        s.activate(Seated);
        assert_eq!(s.heights.offset(), 38);
        for _ in 0..20 {
            s.activate(Plus);
        }
        assert_eq!(s.heights.offset(), 50);
        assert!(!s.enabled(Plus));
        assert!(!Seated.repeats() && !Back.repeats() && !Report.repeats());
    }

    #[test]
    fn missing_values_and_connection_errors_are_safe_to_draw() {
        let base = render_static();
        let mut s = PanelState::default();
        s.set_hud_message(
            "hostname: 1234.client\nIP: 192.168.1.123\n\nConnection error:\nConnection refused.",
        );
        assert_eq!(s.status_text().1, "Connection refused.");
        assert_eq!(s.ip, "192.168.1.123");
        assert_eq!(s.hostname, "1234.client");
        let home = render(&base, &s);
        s.activate(PanelButton::Wifi);
        let wifi = render(&base, &s);
        assert!(home != wifi);
        s.activate(PanelButton::Back);
        s.last_session = sample().last_session;
        s.last_session.as_mut().unwrap().report = None;
        s.activate(PanelButton::Report);
        let old = render(&base, &s);
        s.last_session.as_mut().unwrap().report = Some(StreamReport::default());
        assert!(old != render(&base, &s));
        assert_eq!(timing(None), "Unavailable");
        assert_eq!(timing(Some(1000)), "100+ ms");
    }

    #[test]
    fn panel_preview() {
        let Ok(path) = std::env::var("PANEL_PREVIEW") else {
            return;
        };
        let base = render_static();
        let mut s = sample();
        for (page, suffix) in [
            (PanelPage::Home, ""),
            (PanelPage::Wifi, ".wifi"),
            (PanelPage::Report, ".report"),
        ] {
            s.page = page;
            std::fs::write(format!("{path}{suffix}"), render(&base, &s)).unwrap();
        }
        s.page = PanelPage::Home;
        s.heights = HeightPresets::default();
        s.headset_height_cm = None;
        s.last_session = None;
        s.wifi = None;
        s.status = "Cannot connect to the streamer.\nNetwork error.".into();
        std::fs::write(format!("{path}.first"), render(&base, &s)).unwrap();
    }
}
