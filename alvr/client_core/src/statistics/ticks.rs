//! Render-thread counters. Reuse the lobby's 0.1 ms timing bins, but reset
//! these at each ten-second boundary independently of the last-stream report.
use super::TimingBins;
use crate::video_decoder::QueueDrops;
use alvr_packets::ClientStatistics;
use serde_json::{json, Value};
use std::time::{Duration, Instant};

struct Detail {
    wait_us: u64,
    import_errors: u32,
    peak_in_flight: u32,
    gpu_waits: u32,
    timed: u32,
    late: u32,
    decode: TimingBins,
    queue: TimingBins,
    submit: TimingBins,
}

impl Detail {
    fn new() -> Self {
        Self {
            wait_us: 0,
            import_errors: 0,
            peak_in_flight: 0,
            gpu_waits: 0,
            timed: 0,
            late: 0,
            decode: TimingBins::new(),
            queue: TimingBins::new(),
            submit: TimingBins::new(),
        }
    }
}

pub struct DisplayTicks {
    start: Instant,
    ticks: u32,
    fresh: u32,
    drops: QueueDrops,
    detail: Option<Box<Detail>>,
}

impl DisplayTicks {
    pub fn new(enabled: bool) -> Self {
        Self {
            start: Instant::now(),
            ticks: 0,
            fresh: 0,
            drops: QueueDrops::default(),
            detail: enabled.then(|| Box::new(Detail::new())),
        }
    }

    pub fn enabled(&self) -> bool {
        self.detail.is_some()
    }

    pub fn record_direct(&mut self, in_flight: u32, waited: bool) {
        if let Some(d) = self.detail.as_mut() {
            d.peak_in_flight = d.peak_in_flight.max(in_flight);
            d.gpu_waits += u32::from(waited);
        }
    }

    pub fn record_import_failure(&mut self) {
        if let Some(d) = self.detail.as_mut() {
            d.import_errors += 1;
        }
    }

    pub fn record(
        &mut self,
        fresh: bool,
        drops: QueueDrops,
        wait: Duration,
        late: Option<bool>,
        matched: Option<&ClientStatistics>,
    ) {
        self.ticks += 1;
        self.fresh += u32::from(fresh);
        self.drops.trims += drops.trims;
        self.drops.overflow += drops.overflow;
        self.drops.errors += drops.errors;
        let Some(d) = self.detail.as_mut() else {
            return;
        };
        d.wait_us += wait.as_micros() as u64;
        if let Some(late) = late {
            d.timed += 1;
            d.late += u32::from(late);
        }
        if let Some(frame) = matched {
            d.decode.record(frame.video_decode);
            d.queue.record(frame.video_decoder_queue);
            d.submit.record(frame.rendering);
        }
    }

    // Run after xrEndFrame. No formatting or percentile scans during rendering.
    pub fn report(&mut self, now: Instant) -> Option<Value> {
        let elapsed = now.duration_since(self.start);
        if elapsed < Duration::from_secs(10) || self.ticks == 0 {
            return None;
        }
        let mut report = json!({
            "v": 1, "client": "quest", "t": elapsed.as_millis() as f64 / 1000.0,
            "ticks": self.ticks, "fresh": self.fresh, "none": self.ticks - self.fresh,
            "resubmit": 0, "reprojected": 0,
            "drops": self.drops.trims + self.drops.overflow + self.drops.errors,
        });
        if let Some(d) = self.detail.as_deref_mut() {
            report["perf"] = json!({
                "direct": self.fresh, "import_errors": d.import_errors,
                "in_flight": d.peak_in_flight, "gpu_waits": d.gpu_waits,
                "wait_us": d.wait_us / u64::from(self.ticks),
                "samples": d.decode.total,
                "decode95_us": d.decode.p95().map(|n| 100 * n),
                "queue95_us": d.queue.p95().map(|n| 100 * n),
                "submit95_us": d.submit.p95().map(|n| 100 * n),
                "late": d.late, "timed": d.timed,
                "trims": self.drops.trims, "overflow": self.drops.overflow,
            });
            *d = Detail::new();
        }
        self.start = now;
        self.ticks = 0;
        self.fresh = 0;
        self.drops = QueueDrops::default();
        Some(report)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn one_line_per_window_and_no_detail_without_opt_in() {
        for enabled in [true, false] {
            let mut w = DisplayTicks::new(enabled);
            let t = w.start;
            let frame = ClientStatistics {
                video_decode: Duration::from_micros(3820),
                video_decoder_queue: Duration::from_micros(870),
                rendering: Duration::from_micros(1210),
                ..Default::default()
            };
            w.record_direct(2, true);
            w.record(
                true,
                QueueDrops {
                    trims: 1,
                    overflow: 2,
                    errors: 1,
                },
                Duration::from_micros(500),
                Some(true),
                Some(&frame),
            );
            w.record_import_failure();
            w.record(
                false,
                QueueDrops::default(),
                Duration::from_micros(1500),
                None,
                None,
            );
            assert!(w.report(t + Duration::from_millis(9999)).is_none());
            let v = w.report(t + Duration::from_secs(10)).unwrap();
            assert_eq!(v["ticks"], 2);
            assert_eq!(v["none"], 1);
            assert_eq!(v["fresh"], 1);
            assert_eq!(v["drops"], 4);
            if enabled {
                assert_eq!(
                    v["perf"],
                    json!({"direct":1, "import_errors":1, "in_flight":2, "gpu_waits":1, "wait_us":1000, "samples":1, "decode95_us":3800,
                    "queue95_us":900, "submit95_us":1200, "late":1, "timed":1, "trims":1, "overflow":2})
                );
            } else {
                assert!(v.get("perf").is_none());
            }
            w.record(false, QueueDrops::default(), Duration::ZERO, None, None);
            let empty = w.report(t + Duration::from_secs(20)).unwrap();
            assert_eq!(empty["drops"], 0);
            assert_eq!(empty["fresh"], 0);
            if enabled {
                assert_eq!(empty["perf"]["samples"], 0);
                for field in ["late", "direct", "import_errors", "in_flight", "gpu_waits"] {
                    assert_eq!(empty["perf"][field], 0);
                }
                assert!(empty["perf"]["decode95_us"].is_null());
            }
        }
    }
}
