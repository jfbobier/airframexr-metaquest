# AirFrameXR on Meta Quest

The PC runs the VR application and encodes both eyes side by side. The Quest sends head and
controller motion to the PC, decodes the video with Android MediaCodec and submits a pair of
images to the headset's OpenXR runtime. The lobby runs locally, including when no PC is connected.

A **picture** is one decoded stereo image. A **display tick** is an opportunity to submit a layer
to OpenXR. They run on different schedules. If a new picture misses its deadline, the client
can submit the previous eye images again without reading another decoder buffer. This explains
why a steady headset refresh rate can coexist with visible repeats.

```mermaid
flowchart TB
    PC["PC · AirFrameXR runtime and NVENC"]
    subgraph Quest["AirFrameXR on Meta Quest"]
        Core["client_core · connection and stream workers"]
        XR["client_openxr · session and frame loop"]
        Lobby["Lobby · panel and controller pointers"]
        Input["Input thread · head and controllers"]
        Codec["MediaCodec · Android decoder"]
        Queue["ImageReader · queue of acquired images"]
        Renderer["StreamRenderer · direct Vulkan sampling"]
        Runtime["Quest OpenXR runtime"]
        Core -->|stream and decoder events| XR
        Core -->|encoded video| Codec
        Codec -->|decoded stereo image| Queue
        Queue -->|one acquired image| Renderer
        XR -->|wait budget and eye targets| Renderer
        Renderer -->|released eye images| Runtime
        XR -->|projection layer and poses| Runtime
        Runtime -->|predicted display time| XR
        XR -->|when disconnected| Lobby
        Lobby -->|local stereo images| Runtime
        Runtime -->|actions and spaces| Input
        Input -->|tracking and buttons| Core
        XR -->|frame statistics| Core
    end
    PC -->|configuration, video, audio and haptics| Core
    Core -->|tracking, feedback and optional microphone| PC
```

Start with [stream ownership](#who-owns-the-stream) for a lifecycle change,
[frame selection](#choose-a-picture) for a missed frame,
[direct sampling](#how-the-vulkan-pass-works) for a visual defect or
[headset telemetry](#headset-telemetry) for a performance report.

## From the lobby to a stream

1. [`android_main`](../alvr/client_openxr/src/lib.rs) handles Android activity events. It launches
   the rendering thread, attaches it to the Java VM and runs `entry_point` there. The APK packages
   the Rust [`alvr_client_openxr` library](../alvr/client_openxr/Cargo.toml) as a native activity.
2. The app enables `XR_KHR_vulkan_enable2`. The [OpenXR bridge](../alvr/client_openxr/src/graphics.rs)
   asks the runtime to select the physical device and create Vulkan objects.
   [`GraphicsContext::new_vulkan`](../alvr/graphics/src/lib.rs) wraps them in wgpu. The lobby and
   the raw Vulkan video renderer share that device and graphics queue. The graphics context
   outlives an individual OpenXR session.
3. Each session creates a client core, an action set and a [lobby](../alvr/client_openxr/src/lobby.rs).
   On `READY` the app begins primary stereo rendering and resumes the connection loop. The lobby
   shows connection messages, Wi-Fi details, height presets and the previous stream report.
4. The core announces its saved headset ID, exchanges capabilities and receives stream settings.
   After `StartStream` the headset prepares its stream socket, sends `StreamReady` and accepts the
   PC connection. The [connection workers](../alvr/client_core/src/connection.rs) handle video,
   audio, haptics, control messages, tracking and statistics.
5. `StreamingStarted` saves pending height changes and creates a
   [`StreamContext`](../alvr/client_openxr/src/stream.rs). It requests the negotiated refresh rate
   when available, creates two swapchains and starts the input thread. A separate `DecoderConfig`
   event supplies the codec and initialization data. Display ticks can begin before the first
   decoded picture arrives.
6. `StreamingStopped` destroys the stream context and refreshes the lobby's last-session panel.
   On the OpenXR `STOPPING` event the app saves height settings, pauses the core and ends the session.

## Who owns the stream

| Owner | Lifetime and responsibility |
| --- | --- |
| [`ClientCoreContext`](../alvr/client_core/src/lib.rs) | Owns the connection thread and event queue for a session. Routes tracking, stream feedback and the decoder input callback. |
| [`ConnectionContext`](../alvr/client_core/src/connection.rs) | Shares the active senders, pose history and statistics across workers. The control channel carries configuration, keepalives and keyframe requests. |
| [`StreamContext`](../alvr/client_openxr/src/stream.rs) | Owns the two swapchains, reference spaces, input worker, decoder source, renderer and display counters for one stream. |
| [Decoder sink and source](../alvr/client_core/src/video_decoder/mod.rs) | The receive worker feeds the sink. The display thread takes acquired images from the source. A decoder worker services MediaCodec output. |
| [`StreamRenderer`](../alvr/graphics/src/direct.rs) | Owns Vulkan views of OpenXR targets, format-dependent conversion and pipeline objects, and outstanding decoder imports. OpenXR owns the target images. |
| [`StatisticsManager`](../alvr/client_core/src/statistics.rs) | Matches timestamps, updates prediction and supplies the whole-stream report. [`DisplayTicks`](../alvr/client_core/src/statistics/ticks.rs) keeps separate ten-second windows. |

### Settings and reconnects

[`session.json` in the app's configuration directory](../alvr/client_core/src/storage.rs) holds the
client hostname, protocol ID, seated and standing height presets and last-session summary. The
[lobby model](../alvr/graphics/src/panel_state.rs) keeps the selected preset and its offset together.
The PC provides the video settings for each connection.

| Change | When it takes effect |
| --- | --- |
| Height preset or offset | At stream start, when the client reads the current offset and constructs its stage space. |
| Resolution, refresh rate, foveated encoding, upscaling or HMD detail | At stream negotiation. Reconnect to pick up a changed HMD setting. |
| Codec or initialization bytes | On a changed `VideoDecoderConfig`. The renderer drains GPU work before the decoder is replaced. Identical configuration is ignored. |
| Passthrough or client-side post-processing | A `RealTimeConfig` event updates the running stream. A repeated image keeps the alpha convention used to draw it. |

[Packet definitions](../alvr/packets/src/lib.rs) keep the shared ALVR protocol at 20.14.1.
The APK version is 2.1.1. The Quest client advertises AV1 on Quest 3 and 3S. HEVC Main10 and
10-bit AV1 feed the same render path. The Android buffer properties determine the actual sampling
format, so the renderer queries them even when it knows the codec.

## From a packet to a display frame

```mermaid
sequenceDiagram
    participant PC as PC streamer
    participant Net as Video receiver
    participant Dec as MediaCodec and ImageReader
    participant XR as OpenXR frame loop
    participant GPU as Vulkan queue
    PC->>Net: Access unit and tracking timestamp
    Net->>Dec: Queue compressed data with timestamp
    Dec-->>XR: Enqueue image and wake the consumer
    XR->>XR: Check deadline, trim if needed and match pose
    alt New picture imported
        XR->>XR: Acquire and wait for each eye image
        XR->>GPU: Submit both draws with one decoder image
        XR->>XR: Release both targets and submit projection layer
        GPU-->>Dec: Completion callback releases acquired image
    else No usable picture
        XR->>XR: Reuse last pair and poses, or clear a first pair
    end
```

The completion callback is independent of `xrEndFrame`. The display thread can submit a layer
while the GPU is still reading the Android image.

### Receive and decode

The [video receive loop](../alvr/client_core/src/connection.rs) records the receive time, checks
packet loss and forwards eligible access units to the decoder callback. A missing reference or
a saturated decoder causes a request for an IDR picture, a keyframe that restores the decoding
chain. With glitch avoidance enabled the receiver suppresses dependent pictures until recovery.

[`android.rs`](../alvr/client_core/src/video_decoder/android.rs) configures MediaCodec with the
codec-specific initialization buffer and an ImageReader surface. ImageReader requests `PRIVATE`
images with `GPU_SAMPLED_IMAGE` usage. Its listener acquires the next image, reports decoding
completion and appends the image and timestamp to the [queue](../alvr/client_core/src/video_decoder/queue.rs).
The renderer never maps the video planes into CPU memory. The decoder can still try a software
codec if default codec setup fails. Both use the same direct renderer.

The timestamp is the link between a tracking poll, the PC picture, the Android image and the
statistics record. The client carries a **nanosecond value** through the codec timestamp field,
including the accessor named `presentation_time_us()`. The output worker passes that value to
`release_output_buffer_at_time`. Changing the units at only one end would break matching.

### Choose a picture

[`StreamContext::render`](../alvr/client_openxr/src/stream.rs) polls GPU completions first.
It then checks the queue, including on a tick that is already late. A condition variable wakes
the display thread when a picture arrives. An empty queue can consume at most

```text
wait budget = max(0, min(display period, time left until display) - display period / 5)
```

With a 10 ms display period and 5 ms left, this permits 3 ms of waiting. If the OpenXR clock
is unavailable, the limit is 80% of a period. This is a ceiling. A queued picture can be
picked immediately.

The consumer updates its running queue-depth average once per request. If it exceeds the
configured target and at least two images are ready, the release build removes the oldest
one before selecting the next. Producer overflow and ImageReader acquisition errors can also
discard pending images. None of these policies can reclaim an image already owned by the GPU.

The optional [picture-kind experiment](../AIRFRAMEXR_2_1.md#picture-selection-in-21) changes
which image is discarded on a qualifying trim. It requires an explicit `endpoint-test` build.
The standard release keeps FIFO selection. Direct sampling applies to both builds.

### Track, draw and submit

The app calls `xrWaitFrame` and `xrBeginFrame`. A runtime request to skip rendering ends the
frame with no layers. Otherwise the app renders the lobby or the stream. For a stream tick the
renderer reports one of three outcomes.

| Outcome | Swapchains and layer | Accounting |
| --- | --- | --- |
| `Fresh` | Import the buffer first, then acquire and wait for each eye. Draw, submit and release both. Save the poses, fields of view and passthrough mode. | One fresh stereo submission, regardless of the two draws. |
| `Clear` | No usable first picture. Acquire both targets and clear them to opaque black once. | No fresh picture. |
| `Repeat` | Submit the last released pair with its original poses and fields of view. Skip acquisition, drawing and release. | No fresh picture. A failed import also increments the optional error count. |

For a fresh picture, [`report_compositor_start`](../alvr/client_core/src/lib.rs) searches the
head pose history newest first by exact timestamp and combines the pose with the two local eye
transforms. A miss uses the core's stored head pose. Only a successful draw updates the view
parameters used for subsequent repeats.

Fresh submissions use the picture timestamp for display, bounded to at most one second behind
the predicted display time. Reuse and initial clears use the current predicted time.
[`ProjectionLayerBuilder`](../alvr/client_openxr/src/graphics.rs) builds one projection layer
with two views. When enabled, the [passthrough layer](../alvr/client_openxr/src/passthrough.rs)
sits behind it. The runtime handles final display reprojection.

## How the Vulkan pass works

[`stream.rs`](../alvr/graphics/src/stream.rs) computes the stream geometry, shader specialization
values and per-eye push constants. [`direct.rs`](../alvr/graphics/src/direct.rs) imports the
decoder allocation, builds the Vulkan pipeline and records the draws. wgpu owns the queue and
completion callbacks. The raw Vulkan commands use `CommandEncoder::as_hal_mut` because the
Android external format and its immutable YCbCr sampler need Vulkan-specific objects.

### One source image, two independent targets

Each fresh picture uses **one submission with one render pass per eye**. The passes sample the
same side-by-side video image directly. There are no intermediate RGB eye textures or runtime
switch to a staged renderer.

1. Query the `AHardwareBuffer` properties and dimensions. Create a sampled Vulkan image, import
   the allocation with dedicated memory, bind it and create a view and descriptor set. When the
   Android external format is used, the Vulkan format is `UNDEFINED`.
2. Reuse the conversion, sampler, descriptor layout and pipeline while the format key is stable.
   The key includes the Android format, colour model, range, chroma locations, component mapping
   and filtering support. Drain outstanding draws before replacing those objects.
3. Acquire ownership from the foreign queue family and transition the source from `GENERAL` to
   `SHADER_READ_ONLY_OPTIMAL`. ImageReader's synchronous acquisition has already waited for the
   producer to finish.
4. For each eye, use that swapchain's returned index to select its framebuffer. The left and right
   indices can differ. Clear uncovered pixels to opaque black, push the eye's parameters and draw
   a four-vertex strip. Leave each OpenXR image in `COLOR_ATTACHMENT_OPTIMAL`.
5. After both reads, return the source to `GENERAL` and release ownership to the foreign queue
   family. Submit the recorded work, then release both OpenXR images.

### When Android can reuse a buffer

Importing Vulkan memory keeps the allocation alive. MediaCodec also needs to know when it may
overwrite the **contents**. The display consumer transfers the acquired Android image to the GPU
completion callback with `take_frame_owner`. The next dequeue, an overflow or a queue close
cannot release that image early.

The callback drops the image owner and advances the completed submission ID. On subsequent ticks
the renderer retires the corresponding descriptor sets, image views, Vulkan images and memory.
It polls even on ticks without a new picture. Up to three submitted images can be outstanding.
At that limit it polls again, then waits for the **oldest** submission if all three are still
pending. The pending decode queue and the GPU limit are separate. The ImageReader capacity
accounts for both, plus room to receive another image.

Teardown waits for outstanding work. The renderer is declared before the swapchains in
`StreamContext` so its Vulkan framebuffers and image views are destroyed while their OpenXR
images still exist. The decoder source follows both. Preserve that order when changing the struct.

### Projection, foveation and sampling

Three different sizes appear in a stream. The negotiated view resolution describes one expanded
eye. The packed size describes one half of the encoded image, including codec alignment.
The swapchain size describes one output eye after optional upscaling.

- [`stream.vert`](../alvr/graphics/resources/stream.vert) transforms the video quad with the eye
  pose and projection. It negates clip-space Y for a positive Vulkan viewport, keeping the source
  origin at the top left. The current call site supplies the same input and output views.
- [`stream.frag`](../alvr/graphics/resources/stream.frag) reconstructs packed coordinates for
  reduced peripheral resolution. It mirrors the right eye before and after the inverse warp.
  A full-frame QP map changes the encoder's bit allocation and needs no geometric correction.
- The shader maps the resulting coordinates to the left or right half of the source. Every tap
  stays an extra luma pixel inside the shared seam. A clamp to the last luma centre alone can
  let linear 4:2:0 chroma reconstruction mix colours from the opposite eye.
- With upscaling off, each shaded pixel uses one video sample. The optional Snapdragon GSR path
  reconstructs green-channel neighbourhoods with explicit samples. Measure that configuration
  separately because the immutable YCbCr sampler cannot use texture gather.

The client's Meta foveation profile is separate from the PC's video warp.
`StreamContext::new` can create a profile when the extensions are present, but
[`create_swapchain`](../alvr/client_openxr/src/graphics.rs) currently leaves the profile
argument unused. Creating the profile alone does not enable display foveation.

### Colour and passthrough

For full-range SDR the conversion uses BT.709 and the full range signalled by the streamer.
Other streams use Android's suggested model and range. The SDR swapchain preference is
`R8G8B8A8_SRGB` followed by `R8G8B8A8_UNORM`. A ten-bit source can therefore end in an
eight-bit display target. HDR puts the float16 format first when the runtime offers it.

The fragment shader applies sRGB correction and encoding gamma before alpha processing.
Blend mode uses `1 − threshold` for alpha. RGB and HSV chroma keys apply the mask to colour
and alpha together, and the OpenXR projection layer uses premultiplied alpha for these modes.
HSV hue is circular. A key spanning red must treat 359° and 1° as neighbours.

## Tracking, controllers and audio

[`stream_input_loop`](../alvr/client_openxr/src/stream.rs) targets three polls per negotiated
display period. It reuses a tracking packet, synchronizes OpenXR actions, reads the head and
tracked controller poses and sends changed buttons. After a missed interval it advances the
deadline without replaying old polls. Invalid tracking still observes the pacing interval.

[`interaction.rs`](../alvr/client_openxr/src/interaction.rs) locates the head and views, checks
pose validity and obtains controller grip motion. A change in interpupillary distance beyond the
threshold refreshes the local eye transforms and fields of view. The core converts canted views
to the orthogonal representation used for streaming and sends the updated view configuration.

The [tracking sender](../alvr/client_core/src/lib.rs) uses one latency estimate per poll.
The head prediction uses the estimated total pipeline latency. Controller prediction subtracts
the configured pipeline duration, flooring at zero. Both offsets have a cap. The packet retains
the poll timestamp and the client saves the predicted head pose under that timestamp for later
picture matching.

A positive height offset lowers the stage origin. Head, controllers and the submitted projection
layer all use the same shifted space. On a reference-space change the client recreates its spaces,
reports the play area and restarts the input worker. The lobby uses controller aim rays for its
[interactive panel](../alvr/graphics/src/panel.rs). Streaming sends head and controller data only.

Haptics travel back from the PC as core events and the OpenXR loop applies vibration to the
selected hand. The [Android audio implementation](../alvr/client_core/src/audio.rs) runs game
playback and optional microphone capture on workers separate from video rendering.

## Recovery and performance diagnostics

| Observation | Where to look |
| --- | --- |
| Connection succeeds but video never starts | Check `DecoderConfig`, the codec initialization bytes and ImageReader creation. A fatal setup error requests a reconnect and unblocks the display thread. |
| Picture freezes after loss | Check for keyframe requests, decoder saturation and the next IDR. The last released stereo pair can remain visible throughout recovery. |
| One eye flickers or shows the wrong picture | Check the two acquired indices, source ownership barriers and the lifetime of the acquired Android image. |
| A narrow colour stripe appears at the seam | Test saturated, different colours in each eye on a 4:2:0 source. Check every sampling tap with the warp and upscaling independently enabled. |
| Stream restarts degrade over time | Check decoder teardown. The Android code deliberately keeps the ImageReader allocated at shutdown. Its listener uses weak references to the queue and callback. Repeated restart testing remains important. |

### Headset telemetry

Check **HMD** under **Debug logging** in the [streamer](https://github.com/jfbobier/AirFrameXR)
and reconnect. **PC** is independent. For automated sessions set
`AIRFRAMEXR_HEADSET_TELEMETRY=1` when launching the streamer. The negotiated key retains the name
`airframexr_visionos_telemetry` for both clients. Only a Boolean `true` enables the extra Quest detail.

After `xrEndFrame` the client periodically emits a single `va_ticks` record. The
[streamer formatter](https://github.com/jfbobier/AirFrameXR/blob/2.1.1/tools/host/src/client_stats.rs)
recognizes it as statistics even though the client uses the error-level log channel. Select
**Open logs folder** and search the game's log for `headset ticks (quest)`. A synthetic ten-second
window at 90 Hz looks like this, wrapped here for readability.

```text
headset ticks (quest): 10 s, 900 ticks, 1.1 % without a new frame
(resubmit 0, reprojected 0, none 10), 3 frames dropped by its queue,
wait avg 0.50 ms, p95 decode 4.1 ms, queue 0.9 ms, CPU submit 1.2 ms (890 matched),
late 2/890, trims 1, overflow 2, direct 890, import errors 1, peak in flight 3, GPU waits 2
```

Here 890 pictures reached both eyes. One of the ten ticks without a new picture had an import
failure. The three queue drops count discarded pending images. A drop can occur on a tick that
still displays a fresh picture, so keep the two counts separate. Two submissions reached the
limit and requested a GPU wait. The count gives no wait duration. The Quest client records
reused pictures under `none`. The runtime's own reprojection count is unknown.

| Signal | Interpretation |
| --- | --- |
| `wait avg` rises while `queue` stays low | The display thread may be arriving early or the next image may be arriving late. Compare decode and network behaviour. |
| `queue` rises with trims or overflow | Decoded pictures are waiting for the consumer. Inspect rendering and swapchain waits before increasing buffering. |
| `CPU submit` and `late` rise with GPU waits | Inspect GPU pressure and the upscaler on a device trace. CPU submit ends at swapchain release and cannot measure GPU execution time. |
| `import errors` increases | Check logcat for the first Vulkan failure in the streak and the `Direct: decoder buffer format` entry. |
| The matched count is below `direct` | Some pictures lacked complete receive, decode, pickup and submission timestamps. Percentiles include matched samples only. |

Basic counts remain available with HMD detail off. The optional timing bins reset after each
ten-second window. The lobby's **Last stream** panel uses a separate whole-session summary.
A connection that receives no video preserves the previous report. Received bitrate needs at
least ten seconds of stream time. See the [field definitions](../AIRFRAMEXR_2_1.md#headset-telemetry).

## Building and checking changes

Follow the [Android build prerequisites](../README.md#build). From the repository root, run the
focused Rust tests and build the standard ARM64 client.

```sh
cargo test --locked -p alvr_packets -p alvr_client_core -p alvr_graphics -p alvr_client_openxr --lib
cargo xtask build-client --release
```

After a GLSL change, [regenerate and validate both SPIR-V files](../QUEST_VULKAN_PORT.md#shader-and-colour)
**before** building the APK. Commit the GLSL and binaries together. The
[release workflow](../.github/workflows/quest-release.yml) signs the APK and checks the expected
certificate. Local development builds use a different key.

For a rendering change, start with distinct left and right test patterns, a grey ramp and
a key colour near red. Exercise missing frames, a decoder restart, different swapchain indices,
both warp settings and upscaling. Software Vulkan can check shader output and synchronization
with synthetic images. A physical Quest is needed to verify MediaCodec buffer import, OpenXR
presentation, motion, power and GPU cost. Compare identical scenes, stream sizes, codecs,
bitrates and refresh rates across builds.
