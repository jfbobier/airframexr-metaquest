//! Lobby data that survives a reconnect. Values on disk are per eye and per stream.
use alvr_session::CodecType;
use serde::{Deserialize, Serialize};

pub const HEIGHT_OFFSET_RANGE_CM: std::ops::RangeInclusive<i32> = -50..=50;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct HeightPresets {
    // Keep the original field name so an existing offset becomes the selected seated value.
    #[serde(rename = "height_offset_cm")]
    seated_offset_cm: i32,
    standing_offset_cm: i32,
    pub standing: bool,
}

impl HeightPresets {
    pub fn offset(self) -> i32 {
        let value = if self.standing {
            self.standing_offset_cm
        } else {
            self.seated_offset_cm
        };
        value.clamp(
            *HEIGHT_OFFSET_RANGE_CM.start(),
            *HEIGHT_OFFSET_RANGE_CM.end(),
        )
    }

    pub fn set_offset(&mut self, cm: i32) {
        let value = cm.clamp(
            *HEIGHT_OFFSET_RANGE_CM.start(),
            *HEIGHT_OFFSET_RANGE_CM.end(),
        );
        if self.standing {
            self.standing_offset_cm = value;
        } else {
            self.seated_offset_cm = value;
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LastSession {
    pub width: u32,
    pub height: u32,
    pub hz: u32,
    // Old clients saved only the size here. Their separate bandwidth values can be stale.
    #[serde(default)]
    pub report: Option<StreamReport>,
}

impl LastSession {
    pub fn resolution(self) -> String {
        // The negotiated view is already per eye.
        format!("2× {} × {} @ {} Hz", self.width, self.height, self.hz)
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct StreamReport {
    pub seconds: u64,
    pub codec: Option<CodecType>,
    pub requested_mbps: Option<u32>,
    pub received_mbps: Option<u32>,
    // Tenths of a millisecond. 1000 includes everything at or above 100 ms.
    pub decode_p95: Option<u32>,
    pub queue_p95: Option<u32>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn presets_are_independent_and_bounded() {
        let mut p = HeightPresets::default();
        assert_eq!(p.offset(), 0);
        p.set_offset(38);
        p.standing = true;
        assert_eq!(p.offset(), 0);
        p.set_offset(-70);
        assert_eq!(p.offset(), -50);
        p.standing = false;
        assert_eq!(p.offset(), 38);
        p.set_offset(51);
        assert_eq!(p.offset(), 50);
        p.set_offset(0);
        p.standing = true;
        assert_eq!(p.offset(), -50);
    }

    #[test]
    fn sizes_are_per_eye_and_preserve_all_digits() {
        let s = LastSession {
            width: 2912,
            height: 2560,
            hz: 90,
            report: None,
        };
        assert_eq!(s.resolution(), "2× 2912 × 2560 @ 90 Hz");
    }
}
