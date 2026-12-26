#[cfg(target_os = "android")]
mod android;
#[cfg_attr(not(any(target_os = "android", test)), allow(dead_code))]
mod queue;
pub use queue::QueueDrops;
#[cfg(any(all(target_os = "android", feature = "endpoint-test"), test))]
mod picture_history;

use alvr_common::anyhow::Result;
use alvr_session::{CodecType, MediacodecProperty};
use std::time::Duration;

#[derive(Clone, Default, PartialEq)]
pub struct VideoDecoderConfig {
    pub codec: CodecType,
    pub force_software_decoder: bool,
    pub max_buffering_frames: f32,
    pub buffering_history_weight: f32,
    pub options: Vec<(String, MediacodecProperty)>,
    pub config_buffer: Vec<u8>,
}

pub struct VideoDecoderSink {
    #[cfg(target_os = "android")]
    inner: android::VideoDecoderSink,
}

impl VideoDecoderSink {
    // returns true if frame has been successfully enqueued
    #[allow(unused_variables)]
    pub fn push_nal(&mut self, timestamp: Duration, nal: &[u8]) -> bool {
        self.push_with_kind(timestamp, nal, alvr_packets::picture::PictureKind::Unknown)
    }

    #[allow(unused_variables)]
    pub fn push_with_kind(
        &mut self,
        timestamp: Duration,
        nal: &[u8],
        kind: alvr_packets::picture::PictureKind,
    ) -> bool {
        #[cfg(target_os = "android")]
        {
            alvr_common::show_err(self.inner.push_frame_nal(timestamp, nal, kind)).unwrap_or(false)
        }
        #[cfg(not(target_os = "android"))]
        false
    }
}

pub struct VideoDecoderSource {
    #[cfg(target_os = "android")]
    inner: android::VideoDecoderSource,
}

impl VideoDecoderSource {
    /// Release the previous borrow and poll without blocking (also used by the C API).
    pub fn get_frame(&mut self) -> Option<(Duration, *mut std::ffi::c_void)> {
        self.get_frame_until(None).0
    }

    /// Move the last successful dequeue into the renderer's completion callback.
    /// The C API keeps its original borrow-until-next-call semantics.
    pub fn take_frame_owner(&mut self) -> impl Send + 'static {
        #[cfg(target_os = "android")]
        {
            self.inner.take_frame_owner()
        }
    }

    /// The returned hardware buffer remains borrowed until the next request
    /// unless ownership is transferred with take_frame_owner.
    pub fn get_frame_until(
        &mut self,
        deadline: Option<std::time::Instant>,
    ) -> (Option<(Duration, *mut std::ffi::c_void)>, QueueDrops) {
        #[cfg(target_os = "android")]
        {
            self.inner.dequeue_frame(deadline)
        }
        #[cfg(not(target_os = "android"))]
        {
            let _ = deadline;
            (None, QueueDrops::default())
        }
    }
}

// report_frame_decoded: (target_timestamp: Duration) -> ()
#[allow(unused_variables)]
pub fn create_decoder(
    config: VideoDecoderConfig,
    report_frame_decoded: impl Fn(Result<Duration>) + Send + Sync + 'static,
) -> (VideoDecoderSink, VideoDecoderSource) {
    #[cfg(target_os = "android")]
    {
        let (sink, source) = android::video_decoder_split(
            config.clone(),
            config.config_buffer,
            report_frame_decoded,
        )
        .unwrap();

        (
            VideoDecoderSink { inner: sink },
            VideoDecoderSource { inner: source },
        )
    }
    #[cfg(not(target_os = "android"))]
    (VideoDecoderSink {}, VideoDecoderSource {})
}
