# AirFrameXR on Quest · Welcome panel

![Native Quest panel showing a returning player with a seated offset](QUEST_UI_panel_preview.png)

This is a PC render of the native panel with sample data. The redesigned lobby still needs headset validation.

## Using the lobby

The PC connects automatically from every page. Aim either controller at a control and pull the trigger. Opening a detail page keeps the connection status visible. When a stream ends, the lobby returns to the main page.

- **Seated and Standing** remember separate offsets and the last selection. A new install starts at zero for both. On upgrade, the existing offset becomes the selected Seated value and Standing starts at zero.
- **− and +** adjust the selected preset by 1 cm, within ±50 cm. Hold for 450 ms to repeat every 70 ms. Reset clears only the selected preset. Looking down or changing posture never switches presets.
- **Wi-Fi** shows the current band and signal. Select it for the frequency, link speed, headset name and local IP. The app reads Android’s existing Wi-Fi information every two seconds on the home and signal pages. There is no traffic test. A missing reading can also occur with a wired connection.
- **Last stream** opens the most recent report saved on this headset. The row stays disabled until there is a session to show.

## Height in the game

The lobby samples the tracked headset height up to four times per second. In-game height is an estimate because the lobby’s `LOCAL_FLOOR` and the stream’s `STAGE` floor can differ. The stream lowers its stage origin by the selected offset once at startup. Tracking, views and the submitted layer use that same space. Positive values raise the player in the game.

Preset changes and resets save immediately. Held adjustments save on release, on session stop or before a stream starts, whichever comes first. The client retains the original `height_offset_cm` key for Seated. The `standing_offset_cm` and `standing` fields in `session.json` store the other offset and current selection.

## Reading the report

| Field | Meaning |
|---|---|
| `2× 2912 × 2560 @ 90 Hz` | Two views, each 2912 × 2560 in this example. The client reads the exact per-eye dimensions directly from the negotiated configuration. Hz is the requested refresh rate. |
| Duration and codec | Time from stream start to disconnect, and the latest decoder configuration received. |
| Requested bitrate | The fixed target in Mbps, or Adaptive. |
| Average received | Received compressed video payload divided by elapsed stream time. This is distinct from the Wi-Fi link speed. Sessions under 10 seconds omit the average. A lower average alone does not diagnose packet loss. |
| Decode time · p95 | 95th percentile from receiving the video payload to the decoded image callback. |
| Decoder queue · p95 | 95th percentile from that callback to the compositor picking the image. |

Timing samples require matching input, receive, decode and compositor timestamps. Frames without a match are excluded. Each percentile describes one headset stage. Neither measures end-to-end latency or physical display time.

The client counts samples as entries leave the existing statistics history. Two fixed histograms use 0.1 ms buckets and a final `100+ ms` bucket. The disconnect handler includes the remaining history and computes percentiles once. It saves one coherent record before the lobby refreshes. Starting a connection that delivers no video leaves the previous report intact. Older records retain their size and refresh rate only because separate legacy bitrate fields could describe another stream.

## Reproducing the preview

The Vulkan lobby keeps its four 3.5 m panels at 5 m. The CPU rasterizer uploads a texture only when panel state changes. The brand, illustration and icons come from `alvr/graphics/resources/quest_lobby.svg`. To regenerate the checked-in atlas after editing the SVG, run this from the repository root.

```sh
cd alvr/graphics/resources
rsvg-convert quest_lobby.svg | ffmpeg -loglevel error -i pipe:0 -f rawvideo -pix_fmt rgba -y quest_lobby.rgba
```

Run the tests and capture the native sample from the repository root. The test also writes `.wifi`, `.report` and `.first` variants beside the raw home texture.

```sh
PANEL_PREVIEW=/tmp/quest.rgba cargo test --locked --lib -p alvr_client_openxr -p alvr_client_core -p alvr_graphics -p alvr_packets
ffmpeg -f rawvideo -pixel_format rgba -video_size 1024x1024 -i /tmp/quest.rgba -frames:v 1 -y QUEST_UI_panel_preview.png
```

## Headset checks before release

1. Check pairing, text contrast, controller aim and reach while seated and standing. Verify that one click opens Wi-Fi without activating Back.
2. Change each preset, reset one and relaunch. Start a stream while holding +. Confirm the logged offset, head and controller alignment, and recentering.
3. Check Wi-Fi values and unavailable readings. Confirm automatic connection from both detail pages.
4. Follow a long stream with a short one, then try a failed connection. Confirm report values, stream timing and frame delivery against headset and streamer logs.
