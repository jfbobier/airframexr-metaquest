//! Per-decoder association. MediaCodec can skip or reorder output. Look up image
//! timestamps only on a compulsory trim, never pop metadata in decode order.
use alvr_packets::picture::PictureKind;
use std::time::Duration;

#[derive(Default)]
pub(super) struct PictureHistory {
    slots: [Option<(Duration, PictureKind)>; 32],
    next: usize,
}

impl PictureHistory {
    pub fn record(&mut self, ts: Duration, kind: PictureKind) {
        self.slots[self.next] = Some((ts, kind));
        self.next = (self.next + 1) % self.slots.len();
    }

    fn kind(&self, ts: Duration) -> PictureKind {
        let mut hits = self
            .slots
            .iter()
            .flatten()
            .filter(|(stamp, _)| *stamp == ts);
        match (hits.next(), hits.next()) {
            (Some((_, kind)), None) => *kind,
            _ => PictureKind::Unknown,
        }
    }

    pub fn victim(&self, stamps: [Duration; 3]) -> usize {
        use PictureKind::*;
        usize::from(
            stamps[0] < stamps[1]
                && stamps[1] < stamps[2]
                && stamps.map(|t| self.kind(t)) == [Real, Generated, Real],
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use PictureKind::*;

    #[test]
    fn only_a_confirmed_middle_interpolation_can_step_aside() {
        let kinds = [Unknown, Real, Generated, Resend];
        let t = [1, 3, 4].map(Duration::from_nanos);
        for a in kinds {
            for b in kinds {
                for c in kinds {
                    let mut h = PictureHistory::default();
                    h.record(t[0], a);
                    h.record(Duration::from_nanos(2), Real); // decoder skipped this picture
                    h.record(t[1], b);
                    assert_eq!(h.victim(t), 0);
                    h.record(t[2], c);
                    assert_eq!(
                        h.victim(t),
                        usize::from([a, b, c] == [Real, Generated, Real])
                    );
                    assert_eq!(h.victim([t[2], t[1], t[0]]), 0);
                    h.record(t[1], Generated); // ambiguous
                    assert_eq!(h.victim(t), 0);
                }
            }
        }
    }

    #[test]
    fn history_is_bounded() {
        let mut h = PictureHistory::default();
        for n in 0..100 {
            h.record(Duration::from_nanos(n), Generated);
        }
        assert_eq!(h.kind(Duration::from_nanos(0)), Unknown);
        assert_eq!(h.kind(Duration::from_nanos(99)), Generated);
    }
}
