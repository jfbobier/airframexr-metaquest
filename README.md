<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="branding/airframexr-horizontal-dark.png">
    <img src="branding/airframexr-horizontal-light.png" alt="AirFrameXR" width="420">
  </picture>
</p>

# AirFrameXR for Meta Quest

**The Quest client built for [AirFrameXR](https://github.com/jfbobier/AirFrameXR): wireless PC VR for NVIDIA cards, tuned end to
end for performance.** One stream format, one streamer, nothing else to configure around.

**Version 2.1.1 · Direct Vulkan video sampling.** Each eye reads the decoder buffer directly in one draw into
its OpenXR image. Missing frames reuse the last stereo pair. For streams with reduced peripheral resolution, the client now matches the streamer's
rounding and uses a more accurate inverse warp near the edges. Full-frame QP-map streams bypass the warp as before.
The display thread now wakes when a decoded frame arrives. Tracking reuses one packet per poll.
See the [Quest architecture guide](docs/ARCHITECTURE.md) and [test coverage](#what-was-tested).

To collect [Quest timings](AIRFRAMEXR_2_1.md#headset-telemetry), check **HMD** in the streamer footer and reconnect.
Leave **PC** off for headset diagnostics alone. With the updated streamer, the game log's ten-second
`headset ticks (quest)` line includes wait, decode, queue and CPU submission times, direct draws,
buffer import failures, peak images in flight and GPU waits.

<p align="center">
  <img src="QUEST_UI_panel_preview.png" alt="AirFrameXR lobby with connection status, Wi-Fi, height presets and last stream" width="420"><br>
  <sub>The native panel rendered on a PC with sample data.</sub>
</p>

## Why this client

The AirFrameXR streamer does the heavy work on the PC: frame generation, foveated encoding, 10-bit NVENC encoding. The headset has one
job, which is to show that stream with as little delay and as little work as possible. The stock ALVR client is built to talk to
many streamers and many headsets. This one is built for exactly one pairing, and drops everything else:

- **Renderer rewritten in Vulkan.** The OpenGL ES / EGL renderer is gone. The OpenXR session uses `XR_KHR_vulkan_enable2`: the Quest
  runtime picks the device, and the decoder's `AHardwareBuffer` frames are imported straight into Vulkan images with an immutable
  YCbCr sampler. [Vulkan rendering](QUEST_VULKAN_PORT.md) covers the direct shader, swapchains and image lifetime.
- **Modern Meta platform.** OpenXR with the current Meta extensions, Android 14 target (SDK 34) and the current Horizon OS manifest
  (no hand, eye, face or body tracking permissions or features: only head and controllers are used). Quest only: the Pico, YVR, Lynx, HTC and ByteDance
  code, loaders and workarounds were removed, about 1,500 lines. The APK is **3.5 MB** (it was 26.6 MB).
- **Colour from what the stream declares.** AirFrameXR uses 10-bit SDR with BT.709 full range. The Quest's driver
  suggests *narrow* range for that stream, so the YCbCr conversion is created as BT.709 full range and the old shader remap is gone.
- **Aligned with AirFrameXR's field-of-view handling.** The streamer can tell the game a smaller field of view than the headset
  shows and can encode foveated, so the game renders and the encoder spends bits only where you look. The client reports the real
  per-eye field of view of the Quest and renders the stream with the field of view the streamer declares, so the picture stays
  geometrically correct under those settings. The restriction itself is decided by the streamer (see its README); this client has no
  field-of-view logic of its own yet.
- **Controllers only.** Hand pinch was tried and removed in 1.0 because it was not reliable (same decision as on the AirFrameXR
  Vision Pro client), and in 1.3.10 all hand, eye, face and body tracking code and permissions were removed: AirFrameXR's foveation
  encodes the centre of the picture and does not use gaze. Controllers drive the panel, the games and the desktop mirror.
- **Chroma-key fix.** The HSV key tested the wrong mode number in the shader (the bug is also in stock ALVR 20.14.1).

Performance is the design goal, not a published result: there is no benchmark of this client against the old OpenGL one yet, and the
claims above about how it works are not claims about how many milliseconds it saves.

## The welcome panel

The [Quest lobby](QUEST_UI.md) shows the pairing instructions and connects automatically from every page.
Point with either controller and use the trigger to select a control.

- **Seated and Standing** each remember a height offset. Adjust by 1 cm within ±50 cm, hold to repeat, or reset just the selected preset. Changes apply at stream start.
- **Wi-Fi** shows the current band and signal. Select it for frequency, link speed, headset name and local address.
- **Last stream** shows the negotiated size per eye and refresh rate, for example `2× 2912 × 2560 @ 90 Hz`. Select it for duration, codec, requested and received bitrate, and headset decode and queue timings.

## What was tested

The direct renderer, frame delivery and telemetry changes passed 30 client tests on Arch WSL, a 50,000-image queue stress test
and six packet exchanges against the streamer. Both normal and endpoint-test ARM64 APKs built and passed signature
verification with the development key. Physical Quest timing, visual quality and recovery after a decoder error
still need a headset run.

A software Vulkan run exercised the direct shaders with synthetic RGBA and two-plane 10-bit BT.709 images.
It checked independent swapchain indices, orientation, the stereo seam, frame reuse, foveation, both upscaler modes,
blend and RGB/HSV keys. Android buffer import and Quest GPU cost still require a device.

The 2.1.1 warp passed numerical checks against the streamer's C++ geometry and SPIR-V validation with upscaling on and off.
The warp changes and the 2.1.0 lobby still need headset testing.

Earlier builds were tested by the author on **one Meta Quest 3**, with the AirFrameXR streamer on an RTX 5090 PC:

- Vulkan rendering of the stream at 90 Hz, HEVC Main10 (10-bit), BT.709 full range.
- The RGB chroma key (green key colour).
- The original welcome panel.
- Controllers, in several different games.
- The 1.0 build (pinch removed): runs well and the Vulkan rendering is reactive (the author's report, no measurements). 1.3.0 differs
  from 1.0 by the version number and the panel subtitle only. 1.5.0 changes the panel only (no version text, last session, smaller floor-height block); the panel layout was checked as a PC render, not yet on a headset.

**Not tested, so do not assume it works:** Quest Pro, Quest 2 and Quest 3S; the floor-height offset in a game; the HSV chroma key; long
sessions; wired (USB) use and the streamer's USB autolaunch; the Vulkan validation layers (no release build ran with them, so the
absence of warnings is not proof that the raw Vulkan code is correct); any field-of-view restriction on the Quest.

## Install (sideload)

Download the [signed Quest 2.1.1 APK](https://github.com/jfbobier/airframexr-metaquest/releases/tag/quest-v2.1.1) and its SHA-256 checksum. The package is `airframexr.client`, so it can coexist with the stock ALVR app.

- **New install or update from GitHub 1.5.1 or 2.1.0.** These builds share the AirFrameXR signing certificate with 2.1.1. Use the command below to install or update in place.
- **GitHub 1.5.0 or a debug build.** These use a different certificate. [Android requires a fresh install](https://developer.android.com/google/play/app-updates) when the signatures differ. Record your height offset first. Uninstalling clears local settings and pairing.

```sh
adb install -r airframexr-quest-2.1.1.apk
```

For first pairing, launch AirFrameXR on the headset, then click **Find headset** in the AirFrameXR streamer on the PC and choose the headset ID shown in the lobby.

## Build

Linux or WSL: the Android SDK platform 34 and build-tools 34, NDK r26b (26.1.10909125), `cargo-apk`, `cargo-ndk`, the Rust
`aarch64-linux-android` target and `unzip`.

```
git submodule update --init openvr
cargo xtask prepare-deps --platform android
export JAVA_HOME=... ANDROID_HOME=~/Android/Sdk ANDROID_SDK_ROOT=~/Android/Sdk \
       ANDROID_NDK_HOME=~/Android/Sdk/ndk/26.1.10909125
cargo xtask build-client --release            # build/alvr_client_android/alvr_client_android.apk
```

The repository includes the video shader SPIR-V. `alvr/graphics/resources/compile_stream_shaders.sh` regenerates it with the NDK's
`glslc`. The app version (2.1.1, which cargo-apk turns into the Android `versionName`) is the `alvr_client_openxr` crate's version in
`alvr/client_openxr/Cargo.toml`. The ALVR protocol version the streamer checks is `alvr_common`'s, still 20.14.1.

## Credits

This client is a fork of **[ALVR](https://github.com/alvr-org/ALVR)** at tag `v20.14.1`, and it speaks the ALVR protocol version 20.
The streaming protocol, the client core, the OpenXR client, the video decoder path, the foveated-encoding decoding, the lobby, the
tracking and input code, the settings and the build system are the work of polygraphene, the alvr-org contributors and everyone listed
in [`README-ALVR.md`](README-ALVR.md) (the unchanged upstream README). Nearly everything outside the renderer and the panel is theirs,
and this fork would not exist without it. AirFrameXR is an independent project and is not affiliated with the ALVR project.

**.BarThi** pushed for this Meta Quest fork with Vulkan, and tested it. Thank you.

The base is `v20.14.1` and not upstream `master` because the AirFrameXR streamer speaks the 20.14.1 protocol, and `master`
(21.0.0-dev) does not.

## Privacy

The app collects, stores and sends no personal data and makes no internet connection: see [`PRIVACY.md`](PRIVACY.md).

## License

MIT, as ALVR (see `LICENSE`, which keeps the original copyright holders).
