//! Web request timings stay local. All camera metrics come from one vision snapshot.
use crate::protocol::*;
use serde_json::{json, Value};
use std::time::Duration;

#[derive(Clone, Copy, Default)]
pub struct Timings {
    pub image_ms: Option<f64>,
    pub status_ms: Option<f64>,
}

impl Timings {
    pub fn record(&mut self, path: &str, elapsed: Duration) {
        if path.starts_with("/api/slam") {
            return;
        }
        let metric = if path == "/api/status" {
            &mut self.status_ms
        } else {
            &mut self.image_ms
        };
        // Use the same exponential average as the capture diagnostics.
        let sample = elapsed.as_secs_f64() * 1000.0;
        *metric = Some(metric.map_or(sample, |old| old + (sample - old) / 8.0));
    }
}

fn capture_backend(s: &VisionStatus) -> &'static str {
    if s.replay != 0 {
        "recorded stereo pairs from SD"
    } else if s.focus != 0 {
        "single camera, native RAW10"
    } else if s.word_raw != 0 {
        "stereo word RAW10, software downsampling"
    } else {
        "stereo RAW10, software downsampling"
    }
}

fn diagnostics(s: &VisionStatus, timings: Timings) -> Value {
    let focus = s.focus != 0;
    let depth = if focus {
        "Paused for focus"
    } else {
        "Packed SAD (112x70 depth grid, four directions)"
    };
    // serde_json represents unsampled floating-point metrics (NaN) as null.
    json!({
        "depth_backend": depth, "sad_ms": s.sad_ms, "sad_passes": s.sad_passes,
        "capture_backend": capture_backend(s),
        "capture_width": VISION_RAW_W, "capture_height": VISION_RAW_H,
        "processing_width": if focus { VISION_RAW_W } else { DEPTH_W },
        "processing_height": if focus { VISION_RAW_H } else { DEPTH_H },
        "output_fps": s.output_fps,
        "raw_fps_left": s.raw_fps[0], "raw_fps_right": s.raw_fps[1],
        "unpack_ms_left": s.unpack_ms[0], "unpack_ms_right": s.unpack_ms[1],
        "unpack_ms": s.unpack_work_ms, "depth_ms": s.depth_ms,
        "ae_ms": s.ae_ms, "process_ms": s.process_ms,
        "http_image_ms": timings.image_ms, "http_status_ms": timings.status_ms,
        "raw_left": s.raw[0], "raw_right": s.raw[1],
        "decoded_left": s.decoded[0], "decoded_right": s.decoded[1],
        "skipped_left": s.skipped[0], "skipped_right": s.skipped[1],
        "sync_dropped_left": s.sync_dropped[0], "sync_dropped_right": s.sync_dropped[1],
    })
}

pub fn slam(s: &VisionStatus) -> Value {
    let m = &s.slam;
    let enabled = m.state != VISION_SLAM_OFF;
    let running = enabled && s.capture != 0 && s.focus == 0;
    let state = match m.state {
        _ if enabled && !running => "paused",
        VISION_SLAM_INITIALIZING => "initializing",
        VISION_SLAM_TRACKING => "tracking",
        VISION_SLAM_LOST => "lost",
        _ => "off",
    };
    let tracking = running && m.state == VISION_SLAM_TRACKING;
    json!({
        "frame": s.frame, "state": state, "enabled": enabled,
        "timestamp_us": (running && m.timestamp_us != 0).then_some(m.timestamp_us),
        "position_m": tracking.then_some(m.position_m),
        "orientation_xyzw": tracking.then_some(m.orientation_xyzw),
        "inliers": tracking.then_some(m.inliers),
        "stereo_inliers": tracking.then_some(m.stereo_inliers),
        "error_px": tracking.then_some(m.error_px),
        "processing_ms": (running && m.timestamp_us != 0).then_some(m.processing_ms),
        "map_id": m.map_id, "revision": m.revision,
        "keyframes": m.keyframes, "landmarks": m.landmarks,
        "loops": m.loops, "relocalizations": m.relocalizations,
    })
}

pub fn dashboard(s: &VisionStatus, timings: Timings) -> Value {
    let accel = (s.accel_valid != 0).then(|| {
        json!({
            "x": s.accel[0], "y": s.accel[1], "z": s.accel[2],
        })
    });
    let error = String::from_utf8_lossy(&s.error);
    json!({
        "capture": s.capture != 0, "frame": s.frame, "pair_delta_ms": s.pair_delta_ms,
        "take": s.take, "recording": s.recording != 0, "recorded_frames": s.recorded_frames,
        "replay": (s.replay != 0).then(|| json!({
            "finished": s.replay == 2, "tracked": s.tracked, "losses": s.losses,
            "maps": s.maps, "elapsed_ms": s.replay_ms,
        })),
        "mode": if s.focus != 0 { "focus" } else { "depth" },
        "focus_camera": if s.right != 0 { "right" } else { "left" },
        "detection_enabled": s.detection_enabled != 0,
        "detection_failed": s.detection_failed != 0,
        "exposure": s.exposure, "gain": s.gain, "auto_exposure": s.auto_exposure != 0,
        "ae_level_left": s.ae_level[0], "ae_level_right": s.ae_level[1],
        "ae_clipped_percent": s.ae_clipped_percent,
        "calibrated": s.calibrated != 0, "offset_px": s.offset_px,
        "scale_px_mm": s.scale_px_mm, "vertical_px": s.vertical_px,
        "auto_vertical_px": s.auto_vertical_px,
        "accel": accel, "diagnostics": diagnostics(s, timings), "slam": slam(s),
        "error": error.trim_end_matches('\0'),
    })
}
