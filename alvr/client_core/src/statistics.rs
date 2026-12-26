pub(crate) mod ticks;

use alvr_common::SlidingWindowAverage;
use alvr_graphics::StreamReport;
use alvr_packets::ClientStatistics;
use alvr_session::CodecType;
use std::{
    collections::VecDeque,
    time::{Duration, Instant},
};

struct HistoryFrame {
    input_acquired: Instant,
    video_packet_received: Instant,
    client_stats: ClientStatistics,
    progress: FrameProgress,
}

#[derive(PartialEq, Eq)]
enum FrameProgress {
    Input,
    Received,
    Decoded,
    Picked,
}

// Count completed timings as entries age out of the existing history. No allocation,
// additional locks, percentile scans or file writes on a display tick.
#[derive(Clone)]
struct TimingBins {
    counts: [u32; 1001],
    total: u32,
}

impl TimingBins {
    fn new() -> Self {
        Self {
            counts: [0; 1001],
            total: 0,
        }
    }

    fn record(&mut self, value: Duration) {
        let index = ((value.as_micros() + 50) / 100).min(1000) as usize;
        self.counts[index] += 1;
        self.total += 1;
    }

    fn p95(&self) -> Option<u32> {
        if self.total == 0 {
            return None;
        }
        let mut remaining = self.total - self.total / 20;
        for (index, &count) in self.counts.iter().enumerate() {
            if count >= remaining {
                return Some(index as u32);
            }
            remaining -= count;
        }
        None
    }
}

#[derive(Clone)]
struct Timings {
    decode: TimingBins,
    queue: TimingBins,
}

impl Timings {
    fn include(&mut self, frame: &HistoryFrame) {
        if frame.progress == FrameProgress::Picked {
            self.decode.record(frame.client_stats.video_decode);
            self.queue.record(frame.client_stats.video_decoder_queue);
        }
    }
}

pub struct StatisticsManager {
    history_buffer: VecDeque<HistoryFrame>,
    max_history_size: usize,
    prev_vsync: Instant,
    video_bytes: u64,
    codec: Option<CodecType>,
    timings: Timings,
    total_pipeline_latency_average: SlidingWindowAverage<Duration>,
    steamvr_pipeline_latency: Duration,
}

impl StatisticsManager {
    pub fn new(
        max_history_size: usize,
        nominal_server_frame_interval: Duration,
        steamvr_pipeline_frames: f32,
    ) -> Self {
        Self {
            max_history_size,
            history_buffer: VecDeque::new(),
            prev_vsync: Instant::now(),
            video_bytes: 0,
            codec: None,
            timings: Timings {
                decode: TimingBins::new(),
                queue: TimingBins::new(),
            },
            total_pipeline_latency_average: SlidingWindowAverage::new(
                Duration::ZERO,
                max_history_size,
            ),
            steamvr_pipeline_latency: Duration::from_secs_f32(
                steamvr_pipeline_frames * nominal_server_frame_interval.as_secs_f32(),
            ),
        }
    }

    pub fn report_input_acquired(&mut self, target_timestamp: Duration) {
        if !self
            .history_buffer
            .iter()
            .any(|frame| frame.client_stats.target_timestamp == target_timestamp)
        {
            self.history_buffer.push_front(HistoryFrame {
                input_acquired: Instant::now(),
                progress: FrameProgress::Input,
                // this is just a placeholder because Instant does not have a default value
                video_packet_received: Instant::now(),
                client_stats: ClientStatistics {
                    target_timestamp,
                    ..Default::default()
                },
            });
        }

        if self.history_buffer.len() > self.max_history_size {
            if let Some(frame) = self.history_buffer.pop_back() {
                self.timings.include(&frame);
            }
        }
    }

    pub fn set_codec(&mut self, codec: CodecType) {
        self.codec = Some(codec);
    }

    pub fn stream_report(
        &self,
        elapsed: Duration,
        requested_mbps: Option<u32>,
    ) -> Option<StreamReport> {
        // A handshake that never delivered video should not erase the last stream.
        if self.video_bytes == 0 {
            return None;
        }
        let mut timings = self.timings.clone();
        for frame in &self.history_buffer {
            timings.include(frame);
        }
        Some(StreamReport {
            seconds: elapsed.as_secs(),
            codec: self.codec,
            requested_mbps,
            received_mbps: (elapsed.as_secs() >= 10).then(|| {
                (self.video_bytes as f64 * 8.0 / elapsed.as_secs_f64() / 1e6).round() as u32
            }),
            decode_p95: timings.decode.p95(),
            queue_p95: timings.queue.p95(),
        })
    }

    pub fn report_video_packet_received(&mut self, target_timestamp: Duration, bytes: usize) {
        self.video_bytes += bytes as u64;
        if let Some(frame) = self
            .history_buffer
            .iter_mut()
            .find(|frame| frame.client_stats.target_timestamp == target_timestamp)
        {
            frame.video_packet_received = Instant::now();
            frame.progress = FrameProgress::Received;
        }
    }

    pub fn report_frame_decoded(&mut self, target_timestamp: Duration) {
        if let Some(frame) = self
            .history_buffer
            .iter_mut()
            .find(|frame| frame.client_stats.target_timestamp == target_timestamp)
        {
            if frame.progress == FrameProgress::Received {
                frame.progress = FrameProgress::Decoded;
            }
            frame.client_stats.video_decode =
                Instant::now().saturating_duration_since(frame.video_packet_received);
        }
    }

    pub fn report_compositor_start(&mut self, target_timestamp: Duration) {
        if let Some(frame) = self
            .history_buffer
            .iter_mut()
            .find(|frame| frame.client_stats.target_timestamp == target_timestamp)
        {
            if frame.progress == FrameProgress::Decoded {
                frame.progress = FrameProgress::Picked;
            }
            frame.client_stats.video_decoder_queue = Instant::now().saturating_duration_since(
                frame.video_packet_received + frame.client_stats.video_decode,
            );
        }
    }

    // vsync_queue is the latency between this call and the vsync. it cannot be measured by ALVR and
    // should be reported by the VR runtime
    pub fn report_submit(
        &mut self,
        target_timestamp: Duration,
        vsync_queue: Duration,
    ) -> Option<(ClientStatistics, bool)> {
        let now = Instant::now();

        if let Some(frame) = self
            .history_buffer
            .iter_mut()
            .find(|frame| frame.client_stats.target_timestamp == target_timestamp)
        {
            frame.client_stats.rendering = now.saturating_duration_since(
                frame.video_packet_received
                    + frame.client_stats.video_decode
                    + frame.client_stats.video_decoder_queue,
            );
            frame.client_stats.vsync_queue = vsync_queue;
            frame.client_stats.total_pipeline_latency =
                now.saturating_duration_since(frame.input_acquired) + vsync_queue;
            self.total_pipeline_latency_average
                .submit_sample(frame.client_stats.total_pipeline_latency);

            let vsync = now + vsync_queue;
            frame.client_stats.frame_interval = vsync.saturating_duration_since(self.prev_vsync);
            self.prev_vsync = vsync;

            // Reuse the same history lookup for the outgoing packet and telemetry.
            Some((
                frame.client_stats.clone(),
                frame.progress == FrameProgress::Picked,
            ))
        } else {
            None
        }
    }

    // latency used for head prediction
    pub fn average_total_pipeline_latency(&self) -> Duration {
        self.total_pipeline_latency_average.get_average()
    }

    pub fn prediction_offsets(&self, limit: Duration) -> (Duration, Duration) {
        let latency = self.average_total_pipeline_latency();
        let tracker = latency.saturating_sub(self.steamvr_pipeline_latency);
        (latency.min(limit), tracker.min(limit))
    }
}

#[cfg(test)]
mod report_tests {
    use super::*;

    #[test]
    fn controllers_subtract_pipeline_latency_before_clamping() {
        let ms = Duration::from_millis;
        let mut m = StatisticsManager::new(1, ms(10), 1.0);
        assert_eq!(m.prediction_offsets(ms(20)), (ms(0), ms(0)));
        m.total_pipeline_latency_average.submit_sample(ms(25));
        assert_eq!(m.prediction_offsets(ms(20)), (ms(20), ms(15)));
        m.total_pipeline_latency_average.submit_sample(ms(50));
        assert_eq!(m.prediction_offsets(ms(20)), (ms(20), ms(20)));
    }

    #[test]
    fn only_matched_timings_are_eligible_for_the_debug_window() {
        let mut m = StatisticsManager::new(8, Duration::ZERO, 0.);
        for i in 1..=4 {
            let t = Duration::from_millis(i);
            m.report_input_acquired(t);
            if i != 1 {
                m.report_video_packet_received(t, 1200);
            }
            if i != 2 {
                m.report_frame_decoded(t);
            }
            if i != 3 {
                m.report_compositor_start(t);
            }
            let (stats, matched) = m.report_submit(t, Duration::ZERO).unwrap();
            assert_eq!(stats.target_timestamp, t);
            assert_eq!(matched, i == 4);
        }
        assert!(m.report_submit(Duration::ZERO, Duration::ZERO).is_none());
    }

    #[test]
    fn a_short_stream_or_an_empty_stream_has_no_average() {
        let mut m = StatisticsManager::new(2, Duration::ZERO, 0.0);
        let secs = Duration::from_secs(10);
        assert_eq!(m.stream_report(secs, None), None);
        m.report_video_packet_received(Duration::ZERO, 250_000_000);
        m.set_codec(CodecType::AV1);
        assert_eq!(
            m.stream_report(Duration::from_millis(9999), None)
                .unwrap()
                .received_mbps,
            None
        );
        let report = m.stream_report(secs, Some(220)).unwrap();
        assert_eq!(report.received_mbps, Some(200));
        assert_eq!(report.requested_mbps, Some(220));
        assert_eq!(report.codec, Some(CodecType::AV1));
        assert_eq!(report.queue_p95, None);
        assert_eq!(
            StatisticsManager::new(1, secs, 0.0).stream_report(secs, None),
            None
        );
    }

    #[test]
    fn percentile_includes_evicted_and_buffered_matches_once() {
        let mut m = StatisticsManager::new(3, Duration::ZERO, 0.0);
        for i in 0..20 {
            let t = Duration::from_millis(i);
            m.report_input_acquired(t);
            m.report_video_packet_received(t, 10);
            m.report_frame_decoded(t);
            m.report_compositor_start(t);
            let f = &mut m.history_buffer.front_mut().unwrap().client_stats;
            f.video_decode = Duration::from_micros(if i == 19 { 50_000 } else { 2390 });
            f.video_decoder_queue = Duration::from_millis(i + 1);
        }
        let t = Duration::from_secs(1);
        m.report_input_acquired(t);
        m.report_compositor_start(t); // no matched decode
        let a = m.stream_report(t, None).unwrap();
        assert_eq!(a.decode_p95, Some(24));
        assert_eq!(a.queue_p95, Some(190));
        assert_eq!(a, m.stream_report(t, None).unwrap());
    }
}
