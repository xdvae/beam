//! The app window: a small control server on 127.0.0.1 that serves the control
//! page, and starts/stops a `beam host --json` child process on request.
//!
//! Running the stream in a child keeps this part tiny, and means that "Stop"
//! really frees the port, ffmpeg and any tunnel.

use anyhow::{Context, Result};
use axum::{
    extract::State,
    http::{header, HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::{get, post},
    Json, Router,
};
use serde::Deserialize;
use serde_json::{json, Value};
use std::{process::Stdio, sync::Arc, time::Duration};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    process::{Child, ChildStdin, Command},
    sync::{Mutex, Notify},
};

const UI_HTML: &str = include_str!("ui.html");

#[derive(Default)]
struct Inner {
    child: Option<Child>,
    stdin: Option<ChildStdin>,
    gen: u64,
    stopping: bool,
    state: String,
    steps: Vec<Value>,
    live: Option<Value>,
    stats: Option<Value>,
    error: Option<String>,
    log: Vec<String>,
}

struct Gui {
    token: String,
    ctl_port: u16,
    public_port: u16,
    ffmpeg_problem: Option<String>,
    inner: Mutex<Inner>,
    quit: Notify,
}

#[derive(Deserialize)]
struct StartReq {
    res: String,
    fps: u32,
    bitrate: Option<f32>,
    encoder: String,
    mode: String,
    relay_url: Option<String>,
    relay_key: Option<String>,
}

pub async fn run(public_port: u16, no_open: bool) -> Result<()> {
    let listener = std::net::TcpListener::bind("127.0.0.1:9787")
        .or_else(|_| std::net::TcpListener::bind("127.0.0.1:0"))
        .context("can't open the control port")?;
    listener.set_nonblocking(true)?;
    let ctl_port = listener.local_addr()?.port();
    let token = random_token();
    let ffmpeg_problem = crate::capture::find_ffmpeg(None).err().map(|e| e.to_string());

    let gui = Arc::new(Gui {
        token: token.clone(),
        ctl_port,
        public_port,
        ffmpeg_problem,
        inner: Mutex::new(Inner { state: "idle".into(), ..Default::default() }),
        quit: Notify::new(),
    });

    let app = Router::new()
        .route("/", get(page))
        .route("/api/status", get(status))
        .route("/api/start", post(start))
        .route("/api/stop", post(stop_handler))
        .route("/api/quit", post(quit_handler))
        .with_state(gui.clone());

    let url = format!("http://127.0.0.1:{ctl_port}/#t={token}");
    println!("beam is running. Your control panel:\n  {url}\n(close this window or press Ctrl+C to quit)");
    if !no_open {
        open_browser(&url);
    }

    let server = axum::serve(tokio::net::TcpListener::from_std(listener)?, app);
    tokio::select! {
        r = server => { r?; }
        _ = tokio::signal::ctrl_c() => {}
        _ = gui.quit.notified() => {}
    }
    stop(&gui).await;
    Ok(())
}

fn random_token() -> String {
    use rand::Rng;
    const A: &[u8] = b"abcdefghijkmnpqrstuvwxyzABCDEFGHJKLMNPQRSTUVWXYZ23456789";
    let mut rng = rand::rng();
    (0..32).map(|_| A[rng.random_range(0..A.len())] as char).collect()
}

fn open_browser(url: &str) {
    let r = if cfg!(windows) {
        std::process::Command::new("cmd").args(["/C", "start", "", url]).spawn()
    } else if cfg!(target_os = "macos") {
        std::process::Command::new("open").arg(url).spawn()
    } else {
        std::process::Command::new("xdg-open").arg(url).spawn()
    };
    let _ = r;
}

/// Only this machine's own browser tab, holding the secret from the launch URL, may use the API.
/// (Without this, any website could talk to localhost and start sharing your screen.)
fn host_ok(g: &Gui, h: &HeaderMap) -> bool {
    h.get(header::HOST)
        .and_then(|v| v.to_str().ok())
        .map(|v| v == format!("127.0.0.1:{}", g.ctl_port) || v == format!("localhost:{}", g.ctl_port))
        .unwrap_or(false)
}

fn authed(g: &Gui, h: &HeaderMap) -> bool {
    host_ok(g, h) && h.get("x-beam-token").and_then(|v| v.to_str().ok()) == Some(g.token.as_str())
}

async fn page(State(g): State<Arc<Gui>>, h: HeaderMap) -> Response {
    if !host_ok(&g, &h) {
        return StatusCode::FORBIDDEN.into_response();
    }
    (
        [(header::CONTENT_TYPE, "text/html; charset=utf-8"), (header::CACHE_CONTROL, "no-store")],
        UI_HTML,
    )
        .into_response()
}

async fn status(State(g): State<Arc<Gui>>, h: HeaderMap) -> Response {
    if !authed(&g, &h) {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    let st = g.inner.lock().await;
    Json(json!({
        "state": st.state,
        "steps": st.steps,
        "live": st.live,
        "stats": st.stats,
        "error": st.error,
        "log": st.log,
        "ffmpeg_problem": g.ffmpeg_problem,
        "port": g.public_port,
        "windows": cfg!(windows),
    }))
    .into_response()
}

fn bad(msg: &str) -> Response {
    (StatusCode::BAD_REQUEST, Json(json!({"error": msg}))).into_response()
}

async fn start(State(g): State<Arc<Gui>>, h: HeaderMap, Json(req): Json<StartReq>) -> Response {
    if !authed(&g, &h) {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    if !["native", "480p", "720p", "1080p", "1440p", "2160p"].contains(&req.res.as_str()) {
        return bad("unknown resolution");
    }
    if !(1..=240).contains(&req.fps) {
        return bad("frame rate must be 1 to 240");
    }
    if !["auto", "nvenc", "amf", "qsv", "vaapi", "x264"].contains(&req.encoder.as_str()) {
        return bad("unknown encoder");
    }
    if let Some(b) = req.bitrate {
        if !(0.5..=300.0).contains(&b) {
            return bad("bitrate must be between 0.5 and 300 Mbit/s");
        }
    }
    let mut cmd = Command::new(std::env::current_exe().unwrap_or_else(|_| "beam".into()));
    cmd.args(["host", "--json", "--port", &g.public_port.to_string()]);
    cmd.args(["--res", &req.res, "--fps", &req.fps.to_string(), "--encoder", &req.encoder]);
    if let Some(b) = req.bitrate {
        cmd.args(["--bitrate", &b.to_string()]);
    }
    match req.mode.as_str() {
        "lan" => {}
        "tunnel" => {
            cmd.arg("--tunnel");
        }
        "relay" => {
            let url = req.relay_url.as_deref().unwrap_or("").trim().to_string();
            if !(url.starts_with("https://") || url.starts_with("http://")) || url.contains(char::is_whitespace) {
                return bad("relay address must start with https://");
            }
            cmd.args(["--server", &url]);
            if let Some(k) = req.relay_key.as_deref().filter(|k| !k.is_empty()) {
                cmd.env("BEAM_HOST_KEY", k); // env, not argv, so it isn't visible in process lists
            }
        }
        _ => return bad("unknown sharing mode"),
    }
    cmd.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).kill_on_drop(true);

    let mut inner = g.inner.lock().await;
    if inner.child.is_some() {
        return (StatusCode::CONFLICT, Json(json!({"error": "already sharing"}))).into_response();
    }
    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => return bad(&format!("could not start: {e}")),
    };
    inner.gen += 1;
    let gen = inner.gen;
    inner.stopping = false;
    inner.state = "starting".into();
    inner.steps.clear();
    inner.live = None;
    inner.stats = None;
    inner.error = None;
    inner.log.clear();
    inner.stdin = child.stdin.take();
    let stdout = child.stdout.take().unwrap();
    let stderr = child.stderr.take().unwrap();
    inner.child = Some(child);
    drop(inner);

    tokio::spawn(read_events(g.clone(), gen, stdout));
    tokio::spawn(read_log(g.clone(), gen, stderr));
    Json(json!({"ok": true})).into_response()
}

async fn read_events(g: Arc<Gui>, gen: u64, stdout: tokio::process::ChildStdout) {
    let mut lines = BufReader::new(stdout).lines();
    while let Ok(Some(line)) = lines.next_line().await {
        let mut st = g.inner.lock().await;
        if st.gen != gen {
            return;
        }
        match serde_json::from_str::<Value>(&line) {
            Ok(v) => apply(&mut st, v),
            Err(_) => push_log(&mut st, line),
        }
    }
    // The child is gone.
    let mut st = g.inner.lock().await;
    if st.gen != gen {
        return;
    }
    if let Some(mut c) = st.child.take() {
        let _ = c.wait().await;
    }
    st.stdin = None;
    if st.stopping || st.state == "idle" {
        st.state = "idle".into();
    } else if st.state != "error" {
        st.state = "error".into();
        st.error = Some(st.log.last().cloned().unwrap_or_else(|| "Sharing stopped unexpectedly.".into()));
    }
    st.stopping = false;
    st.live = None;
    st.stats = None;
}

async fn read_log(g: Arc<Gui>, gen: u64, stderr: tokio::process::ChildStderr) {
    let mut lines = BufReader::new(stderr).lines();
    while let Ok(Some(line)) = lines.next_line().await {
        let mut st = g.inner.lock().await;
        if st.gen != gen {
            return;
        }
        push_log(&mut st, line);
    }
}

fn push_log(st: &mut Inner, line: String) {
    if line.trim().is_empty() {
        return;
    }
    st.log.push(line);
    if st.log.len() > 40 {
        st.log.remove(0);
    }
}

fn apply(st: &mut Inner, v: Value) {
    let label = v.get("label").and_then(Value::as_str).unwrap_or("").to_string();
    match v.get("ev").and_then(Value::as_str) {
        Some("trying") => st.steps.push(json!({"label": label, "ok": null})),
        Some("try") => {
            let ok = v.get("ok").cloned().unwrap_or(Value::Null);
            match st.steps.iter_mut().rev().find(|s| s["label"] == label) {
                Some(s) => s["ok"] = ok,
                None => st.steps.push(json!({"label": label, "ok": ok})),
            }
        }
        Some("step") => {
            let msg = v.get("msg").and_then(Value::as_str).unwrap_or("").to_string();
            st.steps.push(json!({"label": msg, "ok": null, "info": true}));
        }
        Some("live") => {
            st.state = "live".into();
            st.live = Some(v);
        }
        Some("stats") => st.stats = Some(v),
        Some("error") => {
            st.state = "error".into();
            st.error = v.get("msg").and_then(Value::as_str).map(String::from);
        }
        _ => {}
    }
}

async fn stop(g: &Arc<Gui>) {
    {
        let mut st = g.inner.lock().await;
        if st.child.is_none() {
            st.state = "idle".into();
            return;
        }
        st.stopping = true;
        if let Some(stdin) = st.stdin.as_mut() {
            let _ = stdin.write_all(b"stop\n").await;
            let _ = stdin.flush().await;
        }
    }
    for _ in 0..50 {
        tokio::time::sleep(Duration::from_millis(100)).await;
        if g.inner.lock().await.child.is_none() {
            return;
        }
    }
    // It didn't stop politely.
    let mut st = g.inner.lock().await;
    if let Some(c) = st.child.as_mut() {
        let _ = c.kill().await;
    }
}

async fn stop_handler(State(g): State<Arc<Gui>>, h: HeaderMap) -> Response {
    if !authed(&g, &h) {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    stop(&g).await;
    Json(json!({"ok": true})).into_response()
}

async fn quit_handler(State(g): State<Arc<Gui>>, h: HeaderMap) -> Response {
    if !authed(&g, &h) {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    g.quit.notify_one();
    Json(json!({"ok": true})).into_response()
}
