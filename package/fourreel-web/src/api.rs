use crate::http::{Error, Request, Response};
use crate::protocol::*;
use crate::status::{self, Timings};
use crate::{controls, vision};
use serde_json::json;

fn query(path: &str) -> Result<VisionRequest, Error> {
    let operation = match path {
        "/api/status" | "/api/slam" => VISION_STATUS,
        "/api/slam/map" | "/api/slam/map.bin" => VISION_SLAM_MAP,
        "/api/preview" => VISION_PREVIEW,
        "/api/detections" => VISION_DETECTIONS,
        "/api/focus.bmp" => VISION_FOCUS_BMP,
        "/api/left.bmp" | "/api/right.bmp" => VISION_CAMERA_BMP,
        "/api/depth.bmp" => VISION_DEPTH_BMP,
        "/api/depth.pgm" => VISION_DEPTH_PGM,
        "/api/snapshot/near/left.bmp"
        | "/api/snapshot/near/right.bmp"
        | "/api/snapshot/far/left.bmp"
        | "/api/snapshot/far/right.bmp" => VISION_SNAPSHOT_BMP,
        _ => return Err(Error::new(404, "not found")),
    };
    Ok(VisionRequest {
        right: path.ends_with("/right.bmp").into(),
        far_slot: path.starts_with("/api/snapshot/far/").into(),
        ..VisionRequest::new(operation)
    })
}

fn payload(reply: vision::Reply) -> Result<Vec<u8>, Error> {
    let code = match reply.result {
        VISION_OK => return Ok(reply.payload),
        VISION_INVALID => 400,
        VISION_CONFLICT => 409,
        VISION_IO_ERROR => 500,
        VISION_UNAVAILABLE => 503,
        _ => return Err(Error::new(503, "unexpected vision reply")),
    };
    Err(Error::new(code, &String::from_utf8_lossy(&reply.payload)))
}

pub fn route(request: &Request, timings: Timings) -> Result<Response, Error> {
    if !request.post && request.path == "/" {
        return Ok(Response {
            status: 200,
            content_type: "text/html; charset=utf-8",
            body: include_bytes!("../index.html").as_slice().into(),
        });
    }
    let command = if request.post {
        controls::command(&request.path, &request.body)?
    } else {
        query(&request.path)?
    };
    let reply = command
        .send()
        .map_err(|_| Error::new(503, "vision service unavailable"))?;
    let body = payload(reply)?;
    if request.post {
        return Ok(Response::json(200, json!({ "ok": true })));
    }
    if command.operation == VISION_STATUS {
        let snapshot = bytemuck::try_pod_read_unaligned::<VisionStatus>(&body)
            .map_err(|_| Error::new(503, "invalid vision status"))?;
        if request.path == "/api/slam" {
            return Ok(Response::json(200, status::slam(&snapshot)));
        }
        return Ok(Response::json(200, status::dashboard(&snapshot, timings)));
    }
    if request.path == "/api/slam/map" {
        return map_response(&body);
    }
    let bmp = request.path.ends_with(".bmp");
    Ok(Response {
        status: if command.operation == VISION_DETECTIONS && body.is_empty() {
            204
        } else {
            200
        },
        content_type: if bmp {
            "image/bmp"
        } else {
            "application/octet-stream"
        },
        body: body.into(),
    })
}

fn map_response(body: &[u8]) -> Result<Response, Error> {
    let invalid = || Error::new(503, "invalid map");
    let (header, data) = body
        .split_at_checked(size_of::<VisionMap>())
        .ok_or_else(invalid)?;
    let map: VisionMap = bytemuck::pod_read_unaligned(header);
    let points = bytemuck::try_cast_slice::<u8, [f32; 3]>(data).map_err(|_| invalid())?;
    let (path, points) = points
        .split_at_checked(map.keyframes as usize)
        .ok_or_else(invalid)?;
    let (landmarks, surface) = points
        .split_at_checked(map.landmarks as usize)
        .ok_or_else(invalid)?;
    if surface.len() != map.surface as usize {
        return Err(invalid());
    }
    // Serialize the borrowed arrays directly. A Value per coordinate would
    // consume several megabytes on the camera during a map download.
    let mut json = format!(
        "{{\"map_id\":{},\"revision\":{},\"keyframes_m\":",
        map.map_id, map.revision
    )
    .into_bytes();
    serde_json::to_writer(&mut json, path).map_err(|_| invalid())?;
    json.extend_from_slice(b",\"landmarks_m\":");
    serde_json::to_writer(&mut json, landmarks).map_err(|_| invalid())?;
    json.extend_from_slice(b",\"surface_m\":");
    serde_json::to_writer(&mut json, surface).map_err(|_| invalid())?;
    json.push(b'}');
    Ok(Response {
        status: 200,
        content_type: "application/json",
        body: json.into(),
    })
}
