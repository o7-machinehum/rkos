use crate::http::{Error, Request, Response};
use crate::protocol::*;
use crate::status::{self, Timings};
use crate::{controls, vision};
use serde_json::json;

fn query(path: &str) -> Result<VisionRequest, Error> {
    let operation = match path {
        "/api/status" => VISION_STATUS,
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
        return Ok(Response::json(200, status::dashboard(&snapshot, timings)));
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
