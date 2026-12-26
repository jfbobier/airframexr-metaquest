#[cfg(feature = "endpoint-test")]
use super::picture_history::PictureHistory;
use super::{queue::ImageQueue, QueueDrops, VideoDecoderConfig};
use alvr_common::{
    anyhow::{anyhow, bail, Context, Result},
    error, info,
    parking_lot::Mutex,
    RelaxedAtomic, ToAny,
};
use alvr_packets::picture::PictureKind;
use alvr_session::{CodecType, MediacodecPropType};
use ndk::{
    hardware_buffer::HardwareBufferUsage,
    media::{
        image_reader::{AcquireResult, Image, ImageFormat, ImageReader},
        media_codec::{
            DequeuedInputBufferResult, DequeuedOutputBufferInfoResult, MediaCodec,
            MediaCodecDirection, MediaFormat,
        },
    },
};
use std::{
    ffi::c_void,
    ops::Deref,
    ptr,
    sync::{mpsc, Arc, Weak},
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

struct FakeThreadSafe<T>(T);
unsafe impl<T> Send for FakeThreadSafe<T> {}
unsafe impl<T> Sync for FakeThreadSafe<T> {}

impl<T> Deref for FakeThreadSafe<T> {
    type Target = T;

    fn deref(&self) -> &T {
        &self.0
    }
}

type SharedMediaCodec = Arc<FakeThreadSafe<MediaCodec>>;

pub struct VideoDecoderSink {
    #[cfg(feature = "endpoint-test")]
    history: Arc<Mutex<PictureHistory>>,
    inner: Arc<Mutex<Option<SharedMediaCodec>>>,
}

unsafe impl Send for VideoDecoderSink {}

impl VideoDecoderSink {
    // Block until the buffer has been written or timeout is reached. Returns false if timeout.
    pub fn push_frame_nal(
        &mut self,
        timestamp: Duration,
        data: &[u8],
        _kind: PictureKind,
    ) -> Result<bool> {
        let Some(decoder) = &*self.inner.lock() else {
            // This might happen only during destruction
            return Ok(false);
        };

        match decoder.dequeue_input_buffer(Duration::ZERO) {
            Ok(DequeuedInputBufferResult::Buffer(mut buffer)) => {
                unsafe {
                    ptr::copy_nonoverlapping(
                        data.as_ptr(),
                        buffer.buffer_mut().as_mut_ptr().cast(),
                        data.len(),
                    )
                };

                // NB: the function expects the timestamp in micros, but nanos is used to have
                // complete precision, so when converted back to Duration it can compare correctly
                // to other Durations
                decoder.queue_input_buffer(buffer, 0, data.len(), timestamp.as_nanos() as _, 0)?;
                // Never stall input for an optional hint. A missing association means FIFO.
                #[cfg(feature = "endpoint-test")]
                if _kind != PictureKind::Unknown {
                    if let Some(mut history) = self.history.try_lock() {
                        history.record(timestamp, _kind);
                    }
                }

                Ok(true)
            }
            Ok(DequeuedInputBufferResult::TryAgainLater) => Ok(false),
            Err(e) => bail!("{e}"),
        }
    }
}

struct QueuedImage {
    timestamp: Duration,
    image: Image,
}
unsafe impl Send for QueuedImage {}

// Access the image queue synchronously.
pub struct VideoDecoderSource {
    #[cfg(feature = "endpoint-test")]
    history: Arc<Mutex<PictureHistory>>,
    running: Arc<RelaxedAtomic>,
    dequeue_thread: Option<JoinHandle<()>>,
    image_queue: Arc<ImageQueue<QueuedImage>>,
    config: VideoDecoderConfig,
    buffering_running_average: f32,
}

unsafe impl Send for VideoDecoderSource {}

impl VideoDecoderSource {
    pub fn take_frame_owner(&mut self) -> impl Send + 'static {
        self.image_queue
            .take_borrowed()
            .expect("a successful dequeue")
    }

    // Finish using the buffer or take ownership before the next dequeue.
    pub fn dequeue_frame(
        &mut self,
        deadline: Option<Instant>,
    ) -> (Option<(Duration, *mut c_void)>, QueueDrops) {
        self.image_queue.next(
            deadline,
            |pending| {
                let weight = self.config.buffering_history_weight;
                self.buffering_running_average =
                    self.buffering_running_average * weight + pending.len() as f32 * (1. - weight);
                if self.buffering_running_average <= self.config.max_buffering_frames {
                    return None;
                }
                #[cfg(feature = "endpoint-test")]
                if pending.len() == 3 {
                    if let Some(history) = self.history.try_lock() {
                        return Some(history.victim([0, 1, 2].map(|i| pending[i].timestamp)));
                    }
                }
                Some(0)
            },
            |queued| {
                (
                    queued.timestamp,
                    queued.image.hardware_buffer().unwrap().as_ptr().cast(),
                )
            },
        )
    }
}

impl Drop for VideoDecoderSource {
    fn drop(&mut self) {
        self.running.set(false);

        // Destruction of decoder, buffered images and ImageReader
        self.dequeue_thread.take().map(|t| t.join());
    }
}

fn mime_for_codec(codec: CodecType) -> &'static str {
    match codec {
        CodecType::H264 => "video/avc",
        CodecType::Hevc => "video/hevc",
        CodecType::AV1 => "video/av01",
    }
}

// Attempts to create a MediaCodec, and then configure and start it.
fn decoder_attempt_setup(
    codec_type: CodecType,
    is_software: bool,
    format: &MediaFormat,
    image_reader: &ImageReader,
) -> Result<MediaCodec> {
    let decoder = if is_software {
        let sw_codec_name = match codec_type {
            CodecType::H264 => "OMX.google.h264.decoder",
            CodecType::Hevc => "OMX.google.hevc.decoder",
            CodecType::AV1 => bail!("AV1 is not supported for software decoding"),
        };
        MediaCodec::from_codec_name(&sw_codec_name)
            .ok_or(anyhow!("no such codec: {}", &sw_codec_name))?
    } else {
        let mime = mime_for_codec(codec_type);
        MediaCodec::from_decoder_type(&mime)
            .ok_or(anyhow!("unable to find decoder for mime type: {}", &mime))?
    };
    decoder
        .configure(
            &format,
            Some(&image_reader.window()?),
            MediaCodecDirection::Decoder,
        )
        .with_context(|| format!("failed to configure decoder"))?;

    decoder
        .start()
        .with_context(|| format!("failed to start decoder"))?;

    Ok(decoder)
}

// Since we leak the ImageReader, and we pass frame_result_callback to it which contains a reference
// to ClientCoreContext, to avoid circular references we need to use a Weak reference.
fn decoder_lifecycle(
    config: VideoDecoderConfig,
    csd_0: Vec<u8>,
    frame_result_callback: Weak<impl Fn(Result<Duration>) + Send + Sync + 'static>,
    running: Arc<RelaxedAtomic>,
    decoder_sink: Arc<Mutex<Option<SharedMediaCodec>>>,
    decoder_ready: mpsc::Sender<()>,
    image_queue: Arc<ImageQueue<QueuedImage>>,
    image_reader: &mut ImageReader,
) -> Result<()> {
    image_reader.set_image_listener(Box::new({
        // The reader outlives the stream on Android. Never leave it holding
        // the last hardware buffer or this connection's display queue.
        let queue = Arc::downgrade(&image_queue);
        move |image_reader| {
            let Some(queue) = queue.upgrade() else { return };
            match image_reader.acquire_next_image() {
                Ok(AcquireResult::Image(image)) => {
                    let timestamp = Duration::from_nanos(image.timestamp().unwrap() as u64);
                    if let Some(callback) = frame_result_callback.upgrade() {
                        callback(Ok(timestamp));
                    }
                    queue.push(QueuedImage { timestamp, image });
                }
                Ok(e) => {
                    error!("ImageReader error: {e:?}");
                    queue.discard(false);
                }
                Err(e) => {
                    error!("ImageReader error: {e}");
                    queue.discard(true);
                }
            }
        }
    }))?;

    // Documentation says that this call is necessary to properly dispose acquired buffers.
    // todo: find out how to use it and avoid leaking the ImageReader
    image_reader.set_buffer_removed_listener(Box::new(|_, _| ()))?;

    let mime = mime_for_codec(config.codec);

    let mut format = MediaFormat::new();
    format.set_str("mime", mime);
    // Given https://github.com/alvr-org/ALVR/pull/1933#discussion_r1431902906 - change at own risk.
    // It might be harmless, it might not be, but it's definitely a risk.
    format.set_i32("width", 512);
    format.set_i32("height", 1024);
    format.set_buffer("csd-0", &csd_0);

    for (key, prop) in &config.options {
        let maybe_error = match prop.ty {
            MediacodecPropType::Float => prop
                .value
                .parse()
                .map(|value| format.set_f32(key, value))
                .to_any(),
            MediacodecPropType::Int32 => prop
                .value
                .parse()
                .map(|value| format.set_i32(key, value))
                .to_any(),
            MediacodecPropType::Int64 => prop
                .value
                .parse()
                .map(|value| format.set_i64(key, value))
                .to_any(),
            MediacodecPropType::String => Ok(format.set_str(key, &prop.value)),
        };

        if let Err(e) = maybe_error {
            error!("Failed to set property {key} to {}: {e}", prop.value);
        }
    }

    info!("Using AMediaCodec format:{} ", format);

    let decoder = if config.force_software_decoder {
        decoder_attempt_setup(config.codec, true, &format, &image_reader)?
    } else {
        // Hardware decoders sometimes fail at the CSD-0.
        // May as well fall back if this occurs.
        match decoder_attempt_setup(config.codec, false, &format, &image_reader) {
            Ok(d) => d,
            Err(e) => {
                // would be "warn!" but this is a severe caveat and a pretty major error.
                error!("Attempting software fallback due to error in default decoder: {e:#}");

                decoder_attempt_setup(config.codec, true, &format, &image_reader)?
            }
        }
    };

    let decoder = Arc::new(FakeThreadSafe(decoder));

    *decoder_sink.lock() = Some(Arc::clone(&decoder));
    decoder_ready.send(()).ok();

    let mut error_counter = 0;
    while running.value() {
        match decoder.dequeue_output_buffer(Duration::from_millis(1)) {
            Ok(DequeuedOutputBufferInfoResult::Buffer(buffer)) => {
                // The buffer timestamp is actually nanoseconds
                let presentation_time_ns = buffer.info().presentation_time_us();

                if let Err(e) = decoder.release_output_buffer_at_time(buffer, presentation_time_ns)
                {
                    error!("Decoder dequeue error: {e}");
                }
            }
            Ok(DequeuedOutputBufferInfoResult::TryAgainLater) => continue,
            Ok(i) => info!("Decoder dequeue event: {i:?}"),
            Err(e) => {
                error!("Decoder dequeue error: {e}");

                error_counter += 1;
                if error_counter > 10 {
                    bail!("Too many decoder errors: {e}");
                }

                // lessen logcat flood (just in case)
                thread::sleep(Duration::from_millis(50));

                continue;
            }
        }

        error_counter = 0;
    }

    // Destroy all resources
    decoder_sink.lock().take(); // Make sure the shared ref is deleted first
    decoder.stop()?;
    drop(decoder);

    Ok(())
}

// Create a sink/source pair
pub fn video_decoder_split(
    config: VideoDecoderConfig,
    csd_0: Vec<u8>,
    frame_result_callback: impl Fn(Result<Duration>) + Send + Sync + 'static,
) -> Result<(VideoDecoderSink, VideoDecoderSource)> {
    let running = Arc::new(RelaxedAtomic::new(true));
    let decoder_sink = Arc::new(Mutex::new(None::<SharedMediaCodec>));
    let (decoder_ready, ready_rx) = mpsc::channel();
    const MAX_BUFFERING_FRAMES: usize = 10;
    // One borrowed image and one incoming acquisition must always fit.
    let limit =
        ((2. * config.max_buffering_frames).ceil() as usize).clamp(1, MAX_BUFFERING_FRAMES - 2);
    // Keep the existing queue limit. ImageReader also counts images owned
    // by the GPU, the extra pending slot and the incoming listener image.
    let max_acquired = MAX_BUFFERING_FRAMES.max(limit + 2 + alvr_graphics::MAX_FRAMES_IN_FLIGHT);
    let image_queue = Arc::new(ImageQueue::new(limit));

    let dequeue_thread = thread::spawn({
        let config = config.clone();
        let running = Arc::clone(&running);
        let decoder_sink = Arc::clone(&decoder_sink);
        let image_queue = Arc::clone(&image_queue);
        move || {
            let mut image_reader = match ImageReader::new_with_usage(
                1,
                1,
                ImageFormat::PRIVATE,
                HardwareBufferUsage::GPU_SAMPLED_IMAGE,
                max_acquired as i32,
            ) {
                Ok(reader) => reader,
                Err(e) => {
                    image_queue.close();
                    frame_result_callback(Err(anyhow!("{e}")));
                    return;
                }
            };

            let frame_result_callback = Arc::new(frame_result_callback);

            if let Err(e) = decoder_lifecycle(
                config,
                csd_0,
                Arc::downgrade(&frame_result_callback),
                running,
                decoder_sink,
                decoder_ready,
                Arc::clone(&image_queue),
                &mut image_reader,
            ) {
                frame_result_callback(Err(e));
            }

            image_queue.close();
            error!("FIXME: Leaking Imagereader!");
            Box::leak(Box::new(image_reader));
        }
    });

    // No input until setup succeeds. On either setup error the sender is
    // dropped and the fatal-error callback requests a reconnect. Let the
    // render thread process that event instead of waiting for a signal forever.
    let _ = ready_rx.recv();

    #[cfg(feature = "endpoint-test")]
    let history = Arc::new(Mutex::new(PictureHistory::default()));
    let sink = VideoDecoderSink {
        #[cfg(feature = "endpoint-test")]
        history: Arc::clone(&history),
        inner: decoder_sink,
    };
    let source = VideoDecoderSource {
        #[cfg(feature = "endpoint-test")]
        history,
        running,
        dequeue_thread: Some(dequeue_thread),
        image_queue,
        config,
        buffering_running_average: 0.0,
    };

    Ok((sink, source))
}
