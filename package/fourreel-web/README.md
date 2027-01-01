# 4reel camera services

Buildroot enables both services when `BR2_PACKAGE_FOURREEL_WEB=y`. For a
headless camera, enable `BR2_PACKAGE_FOURREEL_VISION` alone.

| Process | Owner | Startup |
| --- | --- | --- |
| `4reel-vision` | Cameras, depth, stereo SLAM, exposure, calibration, accelerometer and detection settings | `S80fourreel-vision` |
| `4reel-web` | Dashboard, HTTP requests, form validation and JSON responses | `S85fourreel-web` |
| `4reel-yolo` | Rockchip NPU runtime and detection results | Spawned on demand by vision |

Vision loads `/config/4reel-web.calibration` and `/config/vision.json`. It starts
depth capture on boot if detection or SLAM is enabled. Otherwise capture waits for a
command. The dashboard embeds `index.html`, so rebuild the web binary after
editing the page. Restart it with `/etc/init.d/S85fourreel-web restart` to
leave capture and calibration snapshots intact.

## Stereo SLAM

Enable **Run stereo SLAM** under **Computer vision** or open `/#slam`.
Hold the camera still facing a textured scene until tracking starts. Move
slowly with overlap between views. Drag the map to rotate it, scroll to
zoom or select **Top view**.

If tracking is lost, return to a familiar view to recover the same map.
After three seconds without a match, a steady view with enough detail can
start a new map. The camera keeps searching the old map until it verifies
the new landmarks. The page shows **New origin** and the new map number.
Positions on different maps have independent origins.

The RV1103 runs the entire tracker. The RVE builds image pyramids, finds
Shi–Tomasi corners and tracks them with Lucas–Kanade optical flow between
frames and between eyes. The ARM core computes dense stereo, fits a rigid
pose and corrects keyframes when a previous view is verified. A corner
can help estimate rotation without a distance. To enter the map as a
landmark, its two stereo estimates must agree. **Weak depth** means fewer
than six tracked points agree with the latest depth image.

The browser draws the retained camera centres, landmarks and sampled depth
points. The first keyframe defines the origin. Axes point right, down and
forward. Distances are approximate. The pinhole model assumes a centred image
and derives focal length from the two-point depth calibration and the
79.23 mm sensor spacing on the 4reel PCB.

The switch defaults to off and persists independently of YOLO. Switching it
off or pausing depth capture keeps up to 48 keyframes in RAM. **Clear map**,
recalibration or restarting vision discards the map. Download a JSON copy
before restarting if needed.

| Request | Result |
| --- | --- |
| `GET /api/slam` | Same object as `slam` in `/api/status`. Only `tracking` has a position in metres and a camera-to-world quaternion in XYZW order. |
| `GET /api/slam/map` | `map_id`, `revision` and XYZ arrays `keyframes_m`, `landmarks_m` and `surface_m`. |
| `GET /api/slam/map.bin` | Five little-endian uint32 values (revision, keyframe count, landmark count, surface count, map ID), then float32 XYZ triples in the same order as JSON. |
| `POST /api/slam` | Use the form field `enabled=1` or `enabled=0`. |
| `POST /api/slam/reset` | Clear the current map without changing the switch. |

The map ID counts confirmed origins since vision started. The revision
changes whenever the drawing needs a fresh map. All control POST requests
require the `X-4reel-control: 1` header.

## Record and replay

1. Start depth capture, select **Record stereo** and select **Stop** when
   finished. Each take gets its own `/root/stereo-N.y4m` on the camera SD
   card. Recording stops when capture ends or space runs low.
2. Open **Replay** at `/#replay` and select the latest take. This pauses the
   sensors and YOLO, clears the in-memory map and runs every recorded pair
   through the live depth and SLAM code with its original timestamp.
3. Inspect the final map and counts. **Return to live** discards the replay
   map and restores the previous capture and SLAM settings.

Each frame contains two 224 × 140 grayscale inputs, left then right, before
display adjustments. The Y4M frame tags `XUS` and `XID` give sensor time in
microseconds and the frame number. At 20 pairs per second allow about
75 MB per minute. Copy takes off the SD card before a firmware update.

Use `POST /api/record` or `POST /api/replay` with `enabled=1` to start and
`enabled=0` to stop. `GET /api/status` includes `take`, `recording`,
`recorded_frames` and `replay`. During replay, `frame` counts processed pairs.
The first pair establishes a reference. A loss counts a transition out
of tracking, and each confirmed origin counts as a map. Tracking coverage
alone cannot establish position accuracy.

## Local protocol

[protocol.h](../fourreel-vision/protocol.h) defines the same-machine binary
protocol. Each request opens a new Unix stream at `/run/4reel-vision.sock`.
Only the service user can connect. The dashboard listens on `0.0.0.0:80`.

1. Write one zero-initialized `VisionRequest` with the operation and
   relevant fields filled in. Set `right` for the right camera and `far_slot`
   for the far calibration point.
2. Read a complete `VisionReply` and exactly `length` payload bytes. The daemon
   closes the connection after the response. A failed command returns a UTF-8
   message. Successful commands return an empty payload.
3. Read status as `VisionStatus`. The web service maps unsampled metrics to
   JSON null. Preview, detection, BMP and PGM payloads pass through unchanged.

The capture loop owns all image buffers. It copies the requested frame before
resuming capture and writes to at most three clients without blocking. A slow
client expires after two seconds. YOLO keeps its separate socket pair and one
outstanding frame.

After editing the layout, run `./generate-bindings.sh` here with
`bindgen-cli 0.72.1` on PATH. Rebuild both services together. Commit
`src/protocol.rs` alongside the header. Firmware builds use the checked-in
bindings and need no Clang installation.
