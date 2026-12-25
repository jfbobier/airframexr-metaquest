# AirFrameXR Quest 2.1.1

The OpenXR package version is 2.1.1. The shared ALVR protocol version remains 20.14.1.

## Foveated encoding in 2.1.1

The staging textures now follow the same float and double rounding steps as the streamer's `FFR.cpp`. For example, a 1216-pixel axis with a 0.8 center and an edge ratio of 8 needs 1024 packed pixels. The previous client allocated 992.

The Vulkan fragment shader solves the quadratic relative to the nearest edge of the uncompressed region. It uses one vector square root and stays finite when an axis has a unit edge ratio or the center fills the view. The stream setup supplies the offsets, scales and curvatures. The wire format, upscaler and full-frame path are unchanged.

Run `cargo test -p alvr_graphics --lib stream::tests` to check the rounding boundaries and identity axes. On Quest, check both eyes with warp enabled and disabled, including the edges during head turns, with upscaling on and off.

## Picture selection in 2.1

The Android client offers `airframexr_picture_kind: 1` in the capability JSON. Only an exact v1 confirmation enables the extended flags. The video header stays 13 bytes. Bit zero is the original IDR value. Bits one and two carry unknown (0), real endpoint (1), generated (2) or resend (3). An old server keeps sending 0 or 1. No request or extra packet occurs on a display tick.

MediaCodec receives every eligible access unit. Release preserves FIFO and compiles out the history and alternative selection. Build the A/B variant with `AIRFRAMEXR_ENDPOINT_TEST=1 cargo xtask build-client --release`. Both builds use the same package ID. Save the first APK before building the other.

In the experiment, only a trim that the running average already requires can choose a different victim. After the previous image is released, the client needs exactly three ready images with increasing timestamps and uniquely matched real, generated, real metadata to evict the middle one. The history is local to a decoder and bounded to 32 entries. Lost, contended or ambiguous metadata leaves FIFO in charge. ImageReader preserves an outstanding renderer borrow on overflow and acquisition errors.

The Android buffering model differs from the visionOS FIFO model. Measure actual trim frequency, repeats, source age, motion during turns and decoder restarts on Quest before drawing performance conclusions. The PC minilab cannot supply those numbers.

Run `cargo test -p alvr_packets -p alvr_client_core --lib` on a supported build host. With the Android SDK and NDK configured, run `cargo xtask prepare-deps --platform android` and `cargo xtask build-client --release`. The default local keystore is for development. A store install uses a different signing identity.
