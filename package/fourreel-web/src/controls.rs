//! Translate dashboard forms into typed camera commands. Only vision mutates hardware.
use crate::http::Error;
use crate::protocol::*;
use std::borrow::Cow;
use std::collections::HashMap;

type Fields<'a> = HashMap<Cow<'a, str>, Cow<'a, str>>;

fn required<'a>(fields: &'a Fields, key: &str) -> Result<&'a str, Error> {
    fields
        .get(key)
        .map(|s| s.as_ref())
        .ok_or_else(|| Error::new(400, &format!("missing {key}")))
}

fn flag(fields: &Fields, key: &str) -> Result<i32, Error> {
    match required(fields, key)? {
        "0" => Ok(0),
        "1" => Ok(1),
        _ => Err(Error::new(400, &format!("{key} must be 0 or 1"))),
    }
}

fn capture(fields: &Fields) -> Result<VisionRequest, Error> {
    let mut request = VisionRequest::new(VISION_CAPTURE);
    request.enabled = flag(fields, "enabled")?;
    if request.enabled == 0 {
        return Ok(request);
    }
    match fields.get("mode").map(|mode| mode.as_ref()) {
        None | Some("depth") => (),
        Some("focus") => {
            request.focus = 1;
            request.right = match required(fields, "camera")? {
                "left" => 0,
                "right" => 1,
                _ => return Err(Error::new(400, "focus camera must be left or right")),
            };
        }
        _ => return Err(Error::new(400, "mode must be depth or focus")),
    }
    Ok(request)
}

fn control(fields: &Fields, name: &str, min: u32, max: u32) -> Result<i32, Error> {
    required(fields, name)?
        .parse::<u32>()
        .ok()
        .filter(|n| (min..=max).contains(n))
        .map(|n| n as i32)
        .ok_or_else(|| Error::new(400, "invalid exposure, gain, or auto exposure"))
}

fn point(fields: &Fields, slot: &str) -> Result<CalPoint, Error> {
    let measurement = |name: &str| {
        required(fields, &format!("{slot}_{name}"))?
            .parse::<f64>()
            .ok()
            .filter(|n| n.is_finite())
            .ok_or_else(|| Error::new(400, "invalid calibration measurements"))
    };
    Ok(CalPoint {
        lx: measurement("lx")?,
        ly: measurement("ly")?,
        rx: measurement("rx")?,
        ry: measurement("ry")?,
        distance_mm: measurement("mm")?,
    })
}

pub fn command(path: &str, body: &[u8]) -> Result<VisionRequest, Error> {
    let mut fields = Fields::new();
    for (name, value) in form_urlencoded::parse(body) {
        if fields.insert(name, value).is_some() {
            return Err(Error::new(400, "duplicate form field"));
        }
    }
    match path {
        "/api/capture" => capture(&fields),
        "/api/record" => Ok(VisionRequest {
            enabled: flag(&fields, "enabled")?,
            ..VisionRequest::new(VISION_RECORD)
        }),
        "/api/replay" => Ok(VisionRequest {
            enabled: flag(&fields, "enabled")?,
            ..VisionRequest::new(VISION_REPLAY)
        }),
        "/api/slam" => Ok(VisionRequest {
            enabled: flag(&fields, "enabled")?,
            ..VisionRequest::new(VISION_SLAM)
        }),
        "/api/slam/reset" => Ok(VisionRequest::new(VISION_SLAM_RESET)),
        "/api/detection" => Ok(VisionRequest {
            enabled: flag(&fields, "enabled")?,
            ..VisionRequest::new(VISION_DETECTION)
        }),
        "/api/settings" => Ok(VisionRequest {
            exposure: control(
                &fields,
                "exposure",
                VISION_MIN_EXPOSURE,
                VISION_MAX_EXPOSURE,
            )?,
            gain: control(&fields, "gain", VISION_MIN_GAIN, VISION_MAX_GAIN)?,
            auto_exposure: flag(&fields, "auto_exposure")?,
            ..VisionRequest::new(VISION_SETTINGS)
        }),
        "/api/snapshot" => Ok(VisionRequest {
            far_slot: match required(&fields, "slot")? {
                "near" => 0,
                "far" => 1,
                _ => return Err(Error::new(400, "slot must be near or far")),
            },
            ..VisionRequest::new(VISION_SNAPSHOT)
        }),
        "/api/calibrate" => Ok(VisionRequest {
            near_point: point(&fields, "near")?,
            far_point: point(&fields, "far")?,
            ..VisionRequest::new(VISION_CALIBRATE)
        }),
        _ => Err(Error::new(404, "unknown API endpoint")),
    }
}
