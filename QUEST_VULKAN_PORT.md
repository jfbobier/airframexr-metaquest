# Quest Vulkan rendering in 2.1.1

The stream renderer draws one pass per eye. The two passes share one decoder image and one queue submission.
The lobby and panels still use wgpu. The direct path replaces the previous staging textures completely.

## From MediaCodec to OpenXR

1. `alvr/client_core/src/video_decoder` acquires an ImageReader image synchronously. The display thread transfers
   the image owner to the renderer with the hardware buffer pointer. The C decoder API keeps the original borrow contract.
2. `alvr/graphics/src/direct.rs` queries the Android format, imports the allocation with dedicated Vulkan memory
   and creates a compatible view and descriptor set. Format changes drain previous submissions before replacing
   the immutable sampler, conversion, descriptor pool and graphics pipeline. Codec choice alone cannot identify
   the Android buffer layout.
3. `alvr/client_openxr/src/stream.rs` acquires and waits for both swapchains after a successful import.
   Each eye has its own image index. Every swapchain image has a persistent Vulkan view and framebuffer.
4. `CommandEncoder::as_hal_mut` records the raw commands. A foreign queue ownership barrier acquires the decoder
   image for fragment reads. One quad draw per eye clears uncovered pixels and leaves the OpenXR target in
   `COLOR_ATTACHMENT_OPTIMAL`. A final ownership barrier returns the decoder image to the foreign queue in
   `GENERAL` layout. OpenXR receives both images after the queue submission.
5. The wgpu completion callback releases the acquired Android image. Keeping just the allocation alive would
   allow MediaCodec to reuse its contents too early. The display thread polls even on empty ticks and frees
   completed Vulkan imports. At three outstanding images it waits for the oldest one if necessary.
   Decoder replacement and stream teardown wait for outstanding work. Renderer fields drop before the swapchains.

When no image is available, the projection layer references the last released pair with the associated poses,
fields of view and alpha convention. A failed import follows the same rule and logs the first error in a streak.
An empty first tick clears a pair once. These cases do not count as fresh submissions.
[HMD telemetry](AIRFRAMEXR_2_1.md#headset-telemetry) distinguishes import errors and queue pressure.

## Shader and colour

`stream.rs` computes the packed eye size and inverse warp coefficients at stream setup. It passes the projection,
eye index and passthrough settings in 128 bytes of push constants. `stream.vert` flips clip-space Y for the
positive Vulkan viewport. `stream.frag` applies the inverse warp in eye coordinates, including the right-eye
mirror, then maps each tap to the appropriate half of the buffer. Full-frame QP-map video skips the warp.
The sampler keeps an extra luma pixel inside the shared seam so linear 4:2:0 reconstruction stays inside one eye.

HEVC Main10 and 10-bit AV1 on capable headsets use the same shader. For full-range SDR, the conversion uses
BT.709 and full range as declared by AirFrameXR. Other streams use the driver's suggested model and range.
The shader applies sRGB correction and encoding gamma before blending or keying. RGB and HSV keys produce
premultiplied colour. Hue ranges can cross the 0°/360° boundary. The SDR swapchain is still eight bits per channel.

The streamer sets full range in `tools/host/src/nvidia_profile.rs` and signals the transfer in
`nvenc/upstream/platform/win32/VideoEncoderNVENC.cpp`. Its P010 reconstruction benchmark
(`docs/BENCHMARK_DESIGN.md`) measured a gain of 0.996–0.998 and an offset near zero.
Those measurements describe the encoder. A grey ramp on the headset checks what the decoder actually produces.

With upscaling disabled the specialised shader samples once. The optional Snapdragon GSR code reconstructs each
green-channel neighbourhood with explicit samples because the immutable YCbCr sampler cannot use texture gather.
Check its cost separately on Quest.

The GLSL sources and SPIR-V live in `alvr/graphics/resources`. Regenerate and check them using the Android NDK
and SPIR-V Tools from the repository root.

```sh
cd alvr/graphics/resources
GLSLC="$ANDROID_NDK_HOME/shader-tools/linux-x86_64/glslc" sh ./compile_stream_shaders.sh
spirv-val --target-env vulkan1.0 stream.vert.spv
spirv-val --target-env vulkan1.0 stream.frag.spv
```

## Validation

Mesa software Vulkan tests used synthetic RGBA and two-plane 10-bit full-range BT.709 input with the compiled shaders.
They exercised distinct left and right target indices, first clear and reuse, orientation, the seam, the inverse warp,
both upscaling modes, blend and RGB/HSV keys. A 512-frame P010 run passed Vulkan
synchronization validation. A second run deferred retirement in the test harness to exercise the three-image limit
and the wait for the oldest submission. These tests substitute host images for Android imports and OpenXR targets.

On a Quest, compare the same scene and stream settings against the previous APK. Check both eyes during motion,
black and white levels on a grey ramp, saturated colours across the seam, passthrough edges, upscaling on and off,
a decoder restart, headset removal and reconnection. Try HEVC and, where supported, AV1. Check logcat for
`Direct: decoder buffer format` and the game log for import errors or frequent waits. GPU time and power require
device measurements.

## Original GLES port

| GLES (v20.14.1) | Vulkan |
|---|---|
| `GraphicsContext::new_gl()`: wgpu on GLES, EGL display/config/context shared with OpenXR | `GraphicsContext::new_vulkan(&XrVulkanBridge)`: the OpenXR runtime picks the VkPhysicalDevice and creates VkInstance/VkDevice (`XR_KHR_vulkan_enable2`), wrapped into wgpu 24 with wgpu-hal `Instance::from_raw` / `Adapter::device_from_raw` (the bevy_mod_openxr approach). Created once before the session loop, reused by every session, like the GL context. |
| `xr::OpenGlEs`, `khr_opengl_es_enable`, `SessionCreateInfo::Android{egl..}` | `xr::Vulkan`, `khr_vulkan_enable2`, `xr::vulkan::SessionCreateInfo{instance,physical_device,device,queue family/index}` |
| `make_current()` calls | gone (no current-context concept) |
| swapchain formats `SRGB8_ALPHA8 / RGBA8 / RGBA16F` (GL enums) | `VkFormat` `R8G8B8A8_SRGB / R8G8B8A8_UNORM / R16G16B16A16_SFLOAT`, same priority order, same HDR rule, same RGBA8 fallback |
| `create_gl_swapchain`: GL texture ids -> wgpu textures (`texture_from_raw`) | Lobby and panels use `create_vk_swapchain`: `VkImage`s -> wgpu textures (`hal::vulkan::Device::texture_from_raw`, no ownership) |
| Video via EGLImage and GL framebuffer | Direct video via an imported Android hardware buffer and Vulkan framebuffer |
| `view_idx` uniform | push constant |
| `eglCreateImage` / `eglDestroyImage` per frame | `vkCreateImage` + import `vkAllocateMemory` + view + descriptor set per frame, freed when wgpu reports the submission done (no caching, 1:1 with GLES) |
| manifest `opengles_version 3.2` | `android.hardware.vulkan.version` 0x401000 (1.1) |
| C API `alvr_*_opengl` | **removed** (took GL texture ids; no consumer in the repo) |

Vulkan 1.1 and sampler YCbCr conversion are required. Debug builds enable the Khronos validation layer when
available. The Android APK does not bundle that layer.

## Quest-only lean-up (after the port)

The client now targets Meta Quest only. Removed, each in its own commit: the vendor OpenXR loaders and their download
(`alvr/xtask`, `libopenxr_loader` is the only one packaged and loaded); HTC facial tracking and passthrough, Pico face tracking
and configuration, BD (ByteDance) body and motion tracking (`extra_extensions/*`, `interaction.rs`, `stream.rs`, `lobby.rs`);
the Pico / Vive / YVR / Lynx / Quest 1 branches (controller offsets and profiles, the combined eye-gaze source used only off
Quest, velocity workarounds, YVR custom reprojection with its per-frame `locate_views`, the YVR passthrough start, the sRGB
condition for Pico/Lynx which is simply on for Quest); two unused dependencies (`pollster`, `mdns-sd`); the Pico Store xtask
flavour. Kept on purpose: `alvr_system_info::Platform` (shared with other crates, the client still uses it to tell Quest models
apart), the shared `alvr_packets` / `alvr_session` types (the HTC/BD fields and settings stay in the protocol, the client sends
`None` / disabled for them), the graphics lobby's BD skeleton drawing (dead on Quest, in `alvr_graphics`, touches the approved
panel code path), `Cargo.toml`'s `supportedDevices=all` metadata, and the AV1 capability flag for Quest 3/3S.
