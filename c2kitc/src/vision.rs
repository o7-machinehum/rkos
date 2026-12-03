use anyhow::{Context, Result, ensure};
use c2kit_common::{
    Detection, DetectionTrigger, VISION_TRIGGER_LIMIT, VisionModel, VisionReport, VisionSettings,
    VisionStatus,
};
use http_body_util::{BodyExt, Full, Limited};
use hyper::{Method, Request, StatusCode, body::Bytes, client::conn::http1};
use hyper_util::rt::TokioIo;
use serde_json::Value;
use std::{path::Path, process::Stdio, time::Duration};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::TcpStream,
    process::{Child, ChildStdin, ChildStdout, Command},
    sync::{Mutex, Notify},
    time::{Instant, sleep, sleep_until, timeout},
};

const WORKER: &str = "/usr/libexec/4reel-yolo";
pub const LABELS: &str = "/usr/share/4reel-yolo/labels.txt";
const SETTINGS: &str = "/config/vision.json";
const CAMERA: &str = "192.168.77.1:80";
const FRAME_WIDTH: u16 = 320;
const FRAME_HEIGHT: u16 = 200;
const FRAME_BYTES: usize = FRAME_WIDTH as usize * FRAME_HEIGHT as usize;
const FRAME_HEADER: usize = 8;
struct State {
    report: VisionReport,
    frame: Option<Bytes>,
    last_trigger: Option<Instant>,
}

static STATE: Mutex<Option<State>> = Mutex::const_new(None);
static UPDATED: Notify = Notify::const_new();

pub async fn initialize() {
    if !Path::new(WORKER).is_file() {
        return;
    }
    let settings = tokio::fs::read(SETTINGS)
        .await
        .ok()
        .and_then(|bytes| serde_json::from_slice::<VisionSettings>(&bytes).ok())
        .filter(|settings| settings.trigger_class.is_none_or(|class| class < 80))
        .unwrap_or_default();
    let mut generation = [0; 32];
    let session = openssl::rand::rand_bytes(&mut generation).ok().map(|()| {
        generation
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect()
    });
    *STATE.lock().await = Some(State {
        report: VisionReport {
            settings,
            session,
            ..VisionReport::default()
        },
        frame: None,
        last_trigger: None,
    });
    tokio::spawn(run());
}

pub async fn report() -> Option<VisionReport> {
    STATE
        .lock()
        .await
        .as_ref()
        .map(|state| state.report.clone())
}

pub async fn preview() -> (Option<VisionReport>, Option<Bytes>) {
    STATE.lock().await.as_ref().map_or((None, None), |state| {
        (Some(state.report.clone()), state.frame.clone())
    })
}

pub async fn configure(settings: VisionSettings) -> Result<()> {
    ensure!(
        settings.trigger_class.is_none_or(|class| class < 80),
        "Invalid COCO class."
    );
    let mut guard = STATE.lock().await;
    let state = guard
        .as_mut()
        .context("YOLOv5 is unavailable on this device.")?;
    if state.report.settings == settings {
        return Ok(());
    }
    let json = serde_json::to_vec(&settings)?;
    tokio::task::spawn_blocking(move || {
        crate::provision::persistent_directory()?;
        crate::provision::replace_file(Path::new(SETTINGS), &json)
    })
    .await??;
    state.report.settings = settings;
    state.report.status = if settings.enabled {
        VisionStatus::WaitingForCamera
    } else {
        VisionStatus::Disabled
    };
    state.report.detections.clear();
    state.frame = None;
    UPDATED.notify_one();
    Ok(())
}

async fn camera_request(
    method: Method,
    path: &str,
    body: &'static str,
) -> Result<(StatusCode, Bytes)> {
    let stream = TcpStream::connect(CAMERA).await?;
    let (mut sender, connection) = http1::handshake(TokioIo::new(stream)).await?;
    tokio::spawn(connection);
    let request = Request::builder()
        .method(method)
        .uri(path)
        .header("Host", CAMERA)
        .header("Connection", "close")
        .header("X-4reel-Control", "1")
        .header("Content-Type", "application/x-www-form-urlencoded")
        .body(Full::new(Bytes::from_static(body.as_bytes())))?;
    let response = sender.send_request(request).await?;
    let status = response.status();
    let bytes = Limited::new(response.into_body(), FRAME_HEADER + FRAME_BYTES)
        .collect()
        .await
        .map_err(anyhow::Error::from_boxed)?
        .to_bytes();
    Ok((status, bytes))
}

async fn request_capture() -> Result<()> {
    let (status, body) = camera_request(Method::GET, "/api/status", "").await?;
    ensure!(status.is_success(), "Camera dashboard is unavailable.");
    let settings: Value = serde_json::from_slice(&body)?;
    if settings["capture"] == false {
        let (status, _) =
            camera_request(Method::POST, "/api/capture", "enabled=1&mode=depth").await?;
        ensure!(status.is_success(), "Camera capture could not start.");
    }
    Ok(())
}

async fn capture() -> Result<(u32, Bytes)> {
    let (status, bytes) = camera_request(Method::GET, "/api/model-frame", "").await?;
    ensure!(
        status == StatusCode::OK
            && bytes.len() == FRAME_HEADER + FRAME_BYTES
            && u16::from_le_bytes(bytes[4..6].try_into()?) == FRAME_WIDTH
            && u16::from_le_bytes(bytes[6..8].try_into()?) == FRAME_HEIGHT,
        "Waiting for stereo capture."
    );
    let frame = bytes.slice(FRAME_HEADER..);
    Ok((u32::from_le_bytes(bytes[..4].try_into()?), frame))
}

struct Worker {
    child: Child,
    input: ChildStdin,
    output: BufReader<ChildStdout>,
}

impl Worker {
    fn start(model: VisionModel) -> Result<Self> {
        let mut command = Command::new(WORKER);
        if model == VisionModel::Detail {
            command.arg("--detail");
        }
        let mut child = command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .context("Start YOLOv5 worker.")?;
        let input = child.stdin.take().context("Open worker input.")?;
        let output = BufReader::new(child.stdout.take().context("Open worker output.")?);
        Ok(Self {
            child,
            input,
            output,
        })
    }

    async fn detect(&mut self, frame: &[u8]) -> Result<Vec<Detection>> {
        self.input.write_all(frame).await?;
        let mut line = Vec::new();
        (&mut self.output)
            .take(2048)
            .read_until(b'\n', &mut line)
            .await?;
        ensure!(line.ends_with(b"\n"), "YOLOv5 worker stopped.");
        let detections: Vec<Detection> = serde_json::from_slice(&line)?;
        ensure!(
            detections.len() <= 16 && detections.iter().all(Detection::valid),
            "Invalid detection output."
        );
        Ok(detections)
    }

    async fn stop(self) {
        let Self {
            mut child,
            input,
            output: _output,
        } = self;
        // EOF allows the worker to release its NPU mappings before exiting.
        drop(input);
        if timeout(Duration::from_secs(3), child.wait()).await.is_err() {
            let _ = child.kill().await;
        }
    }
}

async fn results(
    status: VisionStatus,
    detections: Vec<Detection>,
    frame: Option<Bytes>,
    was_present: &mut bool,
) {
    let mut guard = STATE.lock().await;
    let state = guard.as_mut().expect("vision is initialized");
    state.frame = frame;
    let can_trigger = state
        .last_trigger
        .is_none_or(|last| last.elapsed() >= Duration::from_secs(1));
    let last_trigger = &mut state.last_trigger;
    let state = &mut state.report;
    let present = state.settings.trigger_class.and_then(|class| {
        detections
            .iter()
            .find(|detection| detection.class_id == class && detection.confidence >= 400)
    });
    if let Some(detection) = present.filter(|_| !*was_present && can_trigger) {
        *last_trigger = Some(Instant::now());
        state.trigger_count = state.trigger_count.saturating_add(1);
        state.latest_trigger = Some(*detection);
        if let Some(sequence) = u32::try_from(state.trigger_count)
            .ok()
            .filter(|_| state.session.is_some())
        {
            if state.triggers.len() == VISION_TRIGGER_LIMIT {
                state.triggers.remove(0);
            }
            state.triggers.push(DetectionTrigger {
                sequence,
                detection: *detection,
            });
        }
    }
    *was_present = present.is_some();
    state.detections = detections;
    state.status = status;
}

async fn run_enabled(worker: &mut Option<Worker>, model: VisionModel) -> Result<()> {
    let mut previous_frame = None;
    let mut was_present = false;
    let mut camera_started = false;
    let cadence = match model {
        VisionModel::Nano => Duration::from_millis(125),
        VisionModel::Detail => Duration::from_millis(300),
    };
    loop {
        let next_frame = Instant::now() + cadence;
        if !camera_started {
            camera_started = matches!(
                timeout(Duration::from_secs(2), request_capture()).await,
                Ok(Ok(()))
            );
        }
        match timeout(Duration::from_secs(2), capture()).await {
            Ok(Ok((id, frame))) if previous_frame != Some(id) => {
                previous_frame = Some(id);
                if worker.is_none() {
                    *worker = Some(Worker::start(model)?);
                }
                let detections = timeout(
                    Duration::from_secs(10),
                    worker.as_mut().expect("worker started").detect(&frame),
                )
                .await??;
                results(
                    VisionStatus::Detecting,
                    detections,
                    Some(frame),
                    &mut was_present,
                )
                .await;
            }
            Ok(Ok(_)) => {}
            _ => {
                previous_frame = None;
                results(
                    VisionStatus::WaitingForCamera,
                    Vec::new(),
                    None,
                    &mut was_present,
                )
                .await;
                // Release the model while the camera is stopped or in focus mode.
                if let Some(worker) = worker.take() {
                    worker.stop().await;
                }
            }
        }
        sleep_until(next_frame).await;
    }
}

async fn run() {
    loop {
        if let Some(state) = report().await.filter(|state| state.settings.enabled) {
            let mut worker = None;
            let result = tokio::select! {
                biased;
                _ = UPDATED.notified() => None,
                result = run_enabled(&mut worker, state.settings.model) => Some(result),
            };
            if let Some(worker) = worker {
                worker.stop().await;
            }
            let Some(Err(error)) = result else {
                continue;
            };
            eprintln!("c2kitc YOLOv5: {error:#}");
            if report().await.is_some_and(|state| state.settings.enabled) {
                results(VisionStatus::WorkerFailed, Vec::new(), None, &mut false).await;
            }
            tokio::select! {
                _ = UPDATED.notified() => {},
                _ = sleep(Duration::from_secs(10)) => {},
            }
        } else {
            UPDATED.notified().await;
        }
    }
}
