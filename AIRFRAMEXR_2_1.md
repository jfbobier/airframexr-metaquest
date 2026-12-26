# AirFrameXR Quest 2.1.1

The OpenXR package version is 2.1.1. The shared ALVR protocol version remains 20.14.1.

## Frame delivery

The Android ImageReader wakes the display thread when a decoded image is ready. A ready image can be used immediately.
When the queue is empty, the renderer waits until the earlier of 80% of one display period or one fifth of a period
before the predicted display time. The fallback when the OpenXR clock is unavailable is the 80% limit. A late tick still
checks for a ready frame. The old loop slept for 500 µs even on success.

The display thread samples the queue depth once per request. Only a queue with at least two ready images can be trimmed.
The decoder cannot recycle the current Vulkan borrow on overflow, acquisition error or shutdown. A failure to set up
ImageReader or MediaCodec releases the startup wait so the existing disconnect handler can recover.

The input thread reuses one tracking packet. Controllers and head use one latency estimate per poll, with the existing
controller offset and prediction cap. Missed polls and temporary tracking loss no longer cause a busy loop. The compositor
searches from the newest pose, uses stack storage for both eye transforms and reuses the statistics lookup at submission.

## Direct hardware-buffer sampling

The video renderer imports one side-by-side MediaCodec buffer for each new frame. A single Vulkan submission
draws each eye once into its own acquired OpenXR image. The draws share the same immutable YCbCr conversion
and apply the inverse foveation warp, optional upscaling, colour transfer and passthrough key in the fragment shader.
There are no intermediate eye textures or runtime switch to a staged renderer.

ImageReader keeps the acquired image until the GPU completion callback releases it. Up to three submissions
may hold images at once. At capacity, the renderer checks for completed work before waiting on the oldest submission.
When no new buffer is ready or an import fails, OpenXR reuses both previous images with their original poses.
An empty first tick clears both eyes to black once. See [Vulkan rendering](QUEST_VULKAN_PORT.md) for the lifetime rules.

## Headset telemetry

1. Run a streamer with Quest timing support. Check **HMD** under **Debug logging** at the bottom of the window.
   **PC** can stay off. For an automated run, start the streamer with `AIRFRAMEXR_HEADSET_TELEMETRY=1`.
2. Connect the Quest, or reconnect after changing **HMD**. Start a game and leave it running for at least one full
   ten-second window.
3. Use **Open logs folder** and search the current `games/<exe>/<yyyymmdd-hhmmss>.log` for `headset ticks (quest)`.
   **Export logs…** includes the game log.

Every stream reports the existing ten-second `va_ticks` counts. A fresh tick means a new decoder image was submitted to both eyes.
No decoded image or a failed buffer import counts as a tick without a new picture. The counts describe application render ticks.
The runtime may reproject the submitted image. The drop count includes queue trims, overflow and discarded
pending images on ImageReader errors. It excludes packet loss and the normal release of a displayed image.

The optional `perf` object adds timing data to that same line. The following example uses synthetic test data.

```text
wait avg 0.50 ms, p95 decode 4.1 ms, queue 0.9 ms, CPU submit 1.2 ms (890 matched), late 2/890, trims 1, overflow 2, direct 890, import errors 0, peak in flight 2, GPU waits 0
```

| Field | What it measures |
| --- | --- |
| wait avg | Mean time per render tick spent getting the next image, including empty waits. A long wait can simply mean the renderer started early. |
| p95 decode | Video access unit received to decoded image callback, including codec and Android scheduling. |
| p95 queue | Decoded callback to compositor pickup. Compare this with trims and overflow to identify a backlog. |
| p95 CPU submit | Compositor pickup through swapchain acquisition, command recording, submission and release. This includes stalls on the CPU and does not measure GPU completion. |
| matched | Number of complete receive, decode, pickup and submission timestamps. Incomplete histories are excluded from all three percentiles. |
| late | New images whose swapchain release was past the predicted display time, divided by fresh submissions with a valid OpenXR clock. |
| trims, overflow | Drops from the running-average policy and from reaching the queue capacity. Other counted drops came from acquisition errors. |
| direct | Number of fresh stereo submissions that sampled a decoder buffer directly. Each pair of eyes counts once. |
| import errors | Decoded buffers that could not be imported. These count as ticks without a new image. |
| peak in flight | Largest number of submitted decoder images awaiting retirement in this window, up to three. |
| GPU waits | Fresh draws that needed a blocking wait for the oldest submission at the limit. The counter gives no duration. |

The client shares the streamer's HMD opt-in. The original wire key is `airframexr_visionos_telemetry` on both platforms.
Only Boolean `true` in the negotiated config enables detail. Missing or malformed replies give basic counts. An older
formatter can read the basic line and ignore the extra fields. Video headers and the ALVR protocol version are unchanged.

The optional histograms use the lobby's 0.1 ms bins capped at 100 ms. They are allocated once per opted-in stream,
reset every ten seconds, and scanned after `xrEndFrame`. A window with no matched data reports that explicitly.
There are no extra per-frame network messages, new log files, images, poses or controller values in these reports.

## Device comparison

Compare the previous and new builds on the same scene at identical bitrate, stream size, frame generation, refresh rate
and foveation. Keep PC logging off and HMD logging consistent. Check repeated ticks and queue drops across multiple
windows, including fast turns and a reconnect. Compare the lobby's last-stream decode and queue numbers on both builds.
Use the new timing line to decide where to look next. High wait with low queue time suggests late arrivals or early
polling. Increasing queue times and drops suggest the consumer is falling behind. A nonzero import error count warrants checking the first Vulkan error in logcat.
Sustained GPU waits alongside late frames call for a device trace. Compare upscaling separately because it uses
extra colour samples. The HMD line alone cannot establish a GPU speedup.

## Foveated encoding in 2.1.1

The packed dimensions used for shader sampling follow the same float and double rounding steps as the streamer's `FFR.cpp`. For example, a 1216-pixel axis with a 0.8 center and an edge ratio of 8 needs 1024 packed pixels. The previous client allocated 992.

The Vulkan fragment shader solves the quadratic relative to the nearest edge of the uncompressed region. It uses one vector square root and stays finite when an axis has a unit edge ratio or the center fills the view. The stream setup supplies the offsets, scales and curvatures. Full-frame streams bypass the inverse warp. The wire format is unchanged.

Run `cargo test -p alvr_graphics --lib stream::tests` to check the rounding boundaries and identity axes. On Quest, check both eyes with warp enabled and disabled, including the edges during head turns, with upscaling on and off.

## Picture selection in 2.1

The Android client offers `airframexr_picture_kind: 1` in the capability JSON. Only an exact v1 confirmation enables the extended flags. The video header stays 13 bytes. Bit zero is the original IDR value. Bits one and two carry unknown (0), real endpoint (1), generated (2) or resend (3). An old server keeps sending 0 or 1. No request or extra packet occurs on a display tick.

MediaCodec receives every eligible access unit. Release preserves FIFO and compiles out the history and alternative selection. Build the A/B variant with `AIRFRAMEXR_ENDPOINT_TEST=1 cargo xtask build-client --release`. Both builds use the same package ID. Save the first APK before building the other.

In the experiment, only a trim that the running average already requires can choose a different victim. After the previous image is released, the client needs exactly three ready images with increasing timestamps and uniquely matched real, generated, real metadata to evict the middle one. The history is local to a decoder and bounded to 32 entries. Lost, contended or ambiguous metadata leaves FIFO in charge. ImageReader preserves an outstanding renderer borrow on overflow and acquisition errors.

The Android buffering model differs from the visionOS FIFO model. Measure actual trim frequency, repeats, source age, motion during turns and decoder restarts on Quest before drawing performance conclusions. The PC minilab cannot supply those numbers.

Run `cargo test -p alvr_packets -p alvr_client_core --lib` on a supported build host. With the Android SDK and NDK configured, run `cargo xtask prepare-deps --platform android` and `cargo xtask build-client --release`. The default local keystore is for development. A store install uses a different signing identity.
