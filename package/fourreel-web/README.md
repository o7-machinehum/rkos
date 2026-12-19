# 4reel camera services

Buildroot enables both services when `BR2_PACKAGE_FOURREEL_WEB=y`. For a
headless camera, enable `BR2_PACKAGE_FOURREEL_VISION` alone.

| Process | Owner | Startup |
| --- | --- | --- |
| `4reel-vision` | Cameras, depth, exposure, calibration, accelerometer and detection settings | `S80fourreel-vision` |
| `4reel-web` | Dashboard, HTTP requests, form validation and JSON responses | `S85fourreel-web` |
| `4reel-yolo` | Rockchip NPU runtime and detection results | Spawned on demand by vision |

Vision loads `/config/4reel-web.calibration` and `/config/vision.json`. It starts
depth capture on boot if detection is enabled. Otherwise capture waits for a
command. The dashboard embeds `index.html`, so rebuild the web binary after
editing the page. Restart it with `/etc/init.d/S85fourreel-web restart` to
leave capture and calibration snapshots intact.

## Local protocol

[protocol.h](../fourreel-vision/protocol.h) defines the same-machine binary
protocol. Each request opens a new Unix stream at `/run/4reel-vision.sock`.
Only the service user can connect. The dashboard listens on `0.0.0.0:80`.

1. Write one zero-initialized `VisionRequest` with the version, operation and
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

When changing the layout, increment `VISION_VERSION` and run
`./generate-bindings.sh` here with `bindgen-cli 0.72.1` on PATH. Commit
`src/protocol.rs` alongside the header. Firmware builds use the checked-in
bindings and need no Clang installation.
