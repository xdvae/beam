mod capture;
mod gui;
mod hub;
mod server;

use anyhow::{bail, Context, Result};
use bytes::Bytes;
use clap::{Args, Parser, Subcommand};
use futures_util::{SinkExt, StreamExt};
use std::{
    net::{IpAddr, SocketAddr},
    path::PathBuf,
    process::Stdio,
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    },
    time::{Duration, Instant},
};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, BufReader},
    process::{Child, Command},
    sync::mpsc,
};
use tokio_tungstenite::tungstenite::Message;

use hub::{new_code, normalize_code, pretty_code, Hub, Room, FLAG_KEY, HEADER_LEN};

#[derive(Parser)]
#[command(
    name = "beam",
    version,
    about = "Free screen sharing, up to 4K at 60 fps. Start a stream, share the code, friends watch in their browser.",
    long_about = None
)]
struct Cli {
    #[command(subcommand)]
    cmd: Option<Cmd>,
    #[command(flatten)]
    host: HostArgs,
}

#[derive(Subcommand)]
enum Cmd {
    /// Share your screen (this is what runs if you just start beam)
    Host(HostArgs),
    /// Open the beam app window (this is what runs when you double-click beam)
    Gui(GuiArgs),
    /// Run a relay server so streamers don't have to upload to every viewer themselves
    Relay(RelayArgs),
}

#[derive(Args, Clone)]
struct HostArgs {
    /// Frames per second
    #[arg(long, default_value_t = 60)]
    fps: u32,
    /// Output size: native, 2160p (4K), 1440p, 1080p, 720p ...
    #[arg(long, default_value = "native")]
    res: String,
    /// Video bitrate in Mbit/s. Default is picked from resolution and fps.
    #[arg(long)]
    bitrate: Option<f32>,
    /// auto, nvenc, amf, qsv, vaapi or x264
    #[arg(long, default_value = "auto")]
    encoder: String,
    /// auto, ddagrab, gdigrab (Windows); x11, kms (Linux); test (test pattern)
    #[arg(long, default_value = "auto")]
    capture: String,
    /// Which monitor to capture on Windows (0 = first)
    #[arg(long, default_value_t = 0)]
    monitor: u32,
    /// Linux/X11: capture only a region, as WxH+X+Y (e.g. 2560x1440+0+0)
    #[arg(long)]
    area: Option<String>,
    /// Linux/X11 display, if not $DISPLAY
    #[arg(long)]
    display: Option<String>,
    /// Seconds between keyframes. Shorter = faster joins, slightly more bandwidth.
    #[arg(long, default_value_t = 2.0)]
    gop: f32,
    /// Use this code instead of a random one
    #[arg(long)]
    code: Option<String>,
    /// Port for the built-in server
    #[arg(long, default_value_t = 8787)]
    port: u16,
    /// Serve plain HTTP (viewers then need to be on localhost, or behind your own HTTPS proxy)
    #[arg(long)]
    no_tls: bool,
    /// Get a public https:// link through a free Cloudflare quick tunnel (needs cloudflared installed)
    #[arg(long)]
    tunnel: bool,
    /// Send the stream to a beam relay (e.g. https://relay.example.com) instead of serving it yourself
    #[arg(long)]
    server: Option<String>,
    /// Host key, if the relay requires one
    #[arg(long, env = "BEAM_HOST_KEY")]
    host_key: Option<String>,
    /// Path to ffmpeg if beam can't find it
    #[arg(long)]
    ffmpeg: Option<PathBuf>,
    /// Show ffmpeg warnings and why capture methods failed
    #[arg(short, long)]
    verbose: bool,
    /// Print the ffmpeg command that is used
    #[arg(long)]
    print_command: bool,
    /// Machine-readable output, used by the app window
    #[arg(long, hide = true)]
    json: bool,
}

#[derive(Args, Clone)]
struct GuiArgs {
    /// Port viewers connect to
    #[arg(long, default_value_t = 8787)]
    port: u16,
    /// Don't open the browser automatically
    #[arg(long)]
    no_open: bool,
}

#[derive(Args, Clone)]
struct RelayArgs {
    #[arg(long, default_value_t = 8787, env = "PORT")]
    port: u16,
    #[arg(long, default_value = "0.0.0.0")]
    bind: IpAddr,
    /// Plain HTTP. Use this behind a proxy that already does HTTPS (Render, Caddy, nginx, ...)
    #[arg(long)]
    no_tls: bool,
    /// Require hosts to present this key
    #[arg(long, env = "BEAM_HOST_KEY")]
    host_key: Option<String>,
}

#[tokio::main]
async fn main() {
    #[allow(deprecated)]
    let _ = rustls::crypto::ring::default_provider().install_default();
    let double_clicked = std::env::args().len() == 1;
    let cli = Cli::parse();
    let json = matches!(&cli.cmd, Some(Cmd::Host(h)) if h.json);
    let res = match cli.cmd {
        Some(Cmd::Relay(r)) => relay(r).await,
        Some(Cmd::Host(h)) => host(h).await,
        Some(Cmd::Gui(g)) => gui::run(g.port, g.no_open).await,
        None if double_clicked => gui::run(8787, false).await,
        None => host(cli.host).await,
    };
    if let Err(e) = &res {
        if json {
            emit(serde_json::json!({"ev": "error", "msg": format!("{e:#}")}));
        } else {
            eprintln!("\nError: {e:#}");
        }
    }
    if cfg!(windows) && double_clicked && !json {
        eprintln!("\nPress Enter to close this window.");
        let _ = std::io::stdin().read_line(&mut String::new());
    }
    if res.is_err() {
        std::process::exit(1);
    }
}

fn emit(v: serde_json::Value) {
    use std::io::Write;
    println!("{v}");
    let _ = std::io::stdout().flush();
}

// ------------------------------------------------------------------- relay

async fn relay(a: RelayArgs) -> Result<()> {
    let state = server::AppState {
        hub: Hub::default(),
        host_key: a.host_key.map(|k| k.into()),
    };
    let addr = SocketAddr::new(a.bind, a.port);
    let listener = std::net::TcpListener::bind(addr).with_context(|| format!("can't listen on {addr}"))?;
    let scheme = if a.no_tls { "http" } else { "https" };
    println!("beam relay listening on {scheme}://{addr}");
    if !a.no_tls {
        println!("(self-signed certificate. Put it behind a real HTTPS proxy for public use and pass --no-tls.)");
    }
    tokio::select! {
        r = server::serve(server::router(state), listener, !a.no_tls) => r,
        _ = tokio::signal::ctrl_c() => Ok(()),
    }
}

// -------------------------------------------------------------------- host

/// Where encoded frames go.
enum Sink {
    Local(Arc<Room>),
    Remote { tx: mpsc::Sender<Bytes>, need_key: bool },
}

impl Sink {
    /// Returns false if the destination is gone.
    fn send(&mut self, msg: Bytes) -> bool {
        match self {
            Sink::Local(room) => {
                room.publish(msg);
                true
            }
            Sink::Remote { tx, need_key } => {
                let key = msg[0] & FLAG_KEY != 0;
                if *need_key && !key {
                    return true;
                }
                match tx.try_send(msg) {
                    Ok(()) => {
                        *need_key = false;
                        true
                    }
                    // Uplink can't keep up: skip frames until the next keyframe
                    // so viewers never get a frame whose reference is missing.
                    Err(mpsc::error::TrySendError::Full(_)) => {
                        *need_key = true;
                        true
                    }
                    Err(mpsc::error::TrySendError::Closed(_)) => false,
                }
            }
        }
    }
}

fn parse_res(s: &str) -> Result<Option<u32>> {
    let t = s.trim().to_lowercase();
    Ok(match t.as_str() {
        "native" | "" => None,
        "4k" | "uhd" => Some(2160),
        "2k" | "qhd" => Some(1440),
        "fhd" | "hd" => Some(1080),
        _ => {
            let n = t.trim_end_matches('p');
            Some(n.parse::<u32>().with_context(|| format!("can't understand --res {s} (try 2160p, 1440p, 1080p, 720p)"))?)
        }
    })
}

async fn host(a: HostArgs) -> Result<()> {
    if !(1..=240).contains(&a.fps) {
        bail!("--fps must be between 1 and 240");
    }
    let ffmpeg = capture::find_ffmpeg(a.ffmpeg.as_deref())?;
    let code = match &a.code {
        Some(c) => normalize_code(c).context("--code must be 4 to 16 letters or digits")?,
        None => new_code(),
    };
    let opts = capture::CaptureOpts {
        fps: a.fps,
        height: parse_res(&a.res)?,
        bitrate_mbps: a.bitrate,
        encoder: a.encoder.to_lowercase(),
        capture: a.capture.to_lowercase(),
        monitor: a.monitor,
        area: a.area.clone(),
        gop_secs: a.gop.max(0.2),
        display: a.display.clone(),
        verbose: a.verbose,
        json: a.json,
    };

    // 1. Start the server first, so a busy port is reported before the slow probing.
    let hub = Hub::default();
    let mut local_room = None;
    let mut tunnel: Option<Child> = None;
    let mut links: Vec<String> = vec![];
    let remote_base = a.server.as_deref().map(|s| s.trim_end_matches('/').to_string());
    let tls = !a.no_tls && !a.tunnel;
    if remote_base.is_none() {
        let ip: IpAddr = if a.tunnel { [127, 0, 0, 1].into() } else { [0, 0, 0, 0].into() };
        let addr = SocketAddr::new(ip, a.port);
        let listener = std::net::TcpListener::bind(addr)
            .with_context(|| format!("can't listen on port {} (is another beam running? try --port)", a.port))?;
        let state = server::AppState { hub: hub.clone(), host_key: None };
        tokio::spawn(async move {
            if let Err(e) = server::serve(server::router(state), listener, tls).await {
                eprintln!("server stopped: {e:#}");
            }
        });
        local_room = Some(hub.open(&code).map_err(anyhow::Error::msg)?);
        if a.tunnel {
            if a.json {
                emit(serde_json::json!({"ev": "step", "msg": "Opening your public link"}));
            }
            let (child, url) = start_tunnel(a.port, a.json).await?;
            tunnel = Some(child);
            links.push(format!("{url}/?c={code}"));
        } else {
            let scheme = if tls { "https" } else { "http" };
            let mut ips: Vec<String> = local_ip_address::list_afinet_netifas()
                .map(|v| v.into_iter().filter(|(_, ip)| ip.is_ipv4() && !ip.is_loopback()).map(|(_, ip)| ip.to_string()).collect())
                .unwrap_or_default();
            ips.sort();
            ips.dedup();
            for ip in ips {
                links.push(format!("{scheme}://{ip}:{}/?c={code}", a.port));
            }
            links.push(format!("{scheme}://localhost:{}/?c={code}", a.port));
        }
    } else if let Some(base) = &remote_base {
        links.push(format!("{base}/?c={code}"));
    }

    // 2. Find a capture + encode pipeline that works here.
    let chosen = capture::choose(&ffmpeg, &opts).await?;
    let plan = chosen.plan;
    if (a.print_command || a.verbose) && !a.json {
        println!("\n{}\n", plan.command_line(&ffmpeg, a.verbose));
    }
    let (w, h) = chosen.size.unwrap_or((0, 0));
    let hello = format!(
        r#"{{"t":"hello","w":{w},"h":{h},"fps":{},"kbps":{},"enc":"{}"}}"#,
        a.fps, chosen.kbps, plan.encoder_name
    );

    // 3. Connect the destination.
    let viewers = Arc::new(AtomicUsize::new(0));
    let mut sink = if let Some(room) = local_room {
        room.set_hello(hello);
        let mut rx = room.watch_viewers();
        let v = viewers.clone();
        tokio::spawn(async move {
            while rx.changed().await.is_ok() {
                v.store(*rx.borrow_and_update(), Ordering::Relaxed);
            }
        });
        Sink::Local(room)
    } else {
        let tx = connect_remote(remote_base.as_deref().unwrap(), &code, a.host_key.as_deref(), hello, viewers.clone()).await?;
        Sink::Remote { tx, need_key: false }
    };

    // 4. Announce.
    let size_txt = match chosen.size {
        Some((w, h)) => format!("{w}x{h}"),
        None => "native size".into(),
    };
    if a.json {
        let mode = if remote_base.is_some() { "relay" } else if a.tunnel { "tunnel" } else { "lan" };
        emit(serde_json::json!({
            "ev": "live", "code": pretty_code(&code), "links": links, "w": w, "h": h,
            "fps": a.fps, "kbps": chosen.kbps, "enc": plan.encoder_name,
            "capture": plan.capture_name, "mode": mode, "tls": tls && remote_base.is_none(),
        }));
    } else {
        println!("\n  ┌──────────────────────────────────────────────");
        println!("  │  You're live!   {} @ {} fps, ~{:.0} Mbit/s", size_txt, a.fps, chosen.kbps as f32 / 1000.0);
        println!("  │");
        println!("  │  Code:  {}", pretty_code(&code));
        for (i, l) in links.iter().enumerate() {
            println!("  │  {}  {}", if i == 0 { "Link: " } else { "      " }, l);
        }
        println!("  └──────────────────────────────────────────────");
        println!("  Viewers open the link (or the address without ?c=...) in Chrome, Edge or Firefox and type the code.");
        if remote_base.is_none() && !a.tunnel {
            println!("  These links work on your network. For friends elsewhere, run again with --tunnel,");
            println!("  forward port {} on your router, or use --server with a relay. See the README.", a.port);
            if tls {
                println!("  The first time, the browser shows a certificate warning (self-signed). Click Advanced > Proceed.");
            }
        }
        println!("  Press Ctrl+C to stop.\n");
    }

    // 5. Stream.
    let stop = Arc::new(tokio::sync::Notify::new());
    {
        let s = stop.clone();
        tokio::spawn(async move {
            let _ = tokio::signal::ctrl_c().await;
            s.notify_one();
        });
        if a.json {
            // The app window asks us to stop by sending "stop", or by closing our stdin.
            let s = stop.clone();
            tokio::spawn(async move {
                let mut l = BufReader::new(tokio::io::stdin()).lines();
                while let Ok(Some(line)) = l.next_line().await {
                    if line.trim() == "stop" {
                        break;
                    }
                }
                s.notify_one();
            });
        }
    }
    let mut child = capture::spawn(&ffmpeg, &plan, a.verbose)?;
    let mut stdout = child.stdout.take().context("no ffmpeg output")?;
    let mut split = capture::AuSplitter::default();
    let mut buf = vec![0u8; 256 * 1024];
    let mut aus = Vec::new();
    let t0 = Instant::now();
    let (mut bytes_sec, mut frames_sec, mut tick) = (0usize, 0u32, Instant::now());
    let mut frames_total = 0u64;
    let mut err: Option<anyhow::Error> = None;

    loop {
        tokio::select! {
            r = stdout.read(&mut buf) => {
                let n = match r { Ok(0) => break, Ok(n) => n, Err(e) => { err = Some(e.into()); break; } };
                split.push(&buf[..n], &mut aus);
                let pts = t0.elapsed().as_micros() as u64;
                for au in aus.drain(..) {
                    let mut msg = Vec::with_capacity(HEADER_LEN + au.data.len());
                    msg.push(if au.key { FLAG_KEY } else { 0 });
                    msg.extend_from_slice(&pts.to_be_bytes());
                    msg.extend_from_slice(&au.data);
                    bytes_sec += msg.len();
                    frames_sec += 1;
                    frames_total += 1;
                    if !sink.send(Bytes::from(msg)) {
                        err = Some(anyhow::anyhow!("lost the connection to the relay"));
                        break;
                    }
                }
                if err.is_some() { break; }
                if tick.elapsed() >= Duration::from_secs(1) {
                    let dt = tick.elapsed().as_secs_f64();
                    let (mbps, fps) = (bytes_sec as f64 * 8.0 / dt / 1e6, frames_sec as f64 / dt);
                    if a.json {
                        emit(serde_json::json!({"ev": "stats", "viewers": viewers.load(Ordering::Relaxed), "mbps": (mbps * 10.0).round() / 10.0, "fps": fps.round()}));
                    } else {
                        print!("\r  live · {} watching · {:.1} Mbit/s · {:.0} fps        ", viewers.load(Ordering::Relaxed), mbps, fps);
                        use std::io::Write;
                        let _ = std::io::stdout().flush();
                    }
                    bytes_sec = 0; frames_sec = 0; tick = Instant::now();
                }
            }
            _ = stop.notified() => { break; }
        }
    }
    if !a.json {
        println!();
    }
    let _ = child.kill().await;
    // Tell viewers the stream ended, and give the message a moment to go out.
    hub.close(&code);
    drop(sink);
    tokio::time::sleep(Duration::from_millis(400)).await;
    if let Some(mut t) = tunnel {
        let _ = t.kill().await;
    }
    if let Some(e) = err {
        return Err(e);
    }
    if frames_total == 0 {
        bail!("ffmpeg produced no video. Run again with --verbose to see its messages.");
    }
    if a.json {
        emit(serde_json::json!({"ev": "stopped"}));
    } else {
        println!("Stream stopped.");
    }
    Ok(())
}

// ------------------------------------------------------------------ remote

async fn connect_remote(
    base: &str,
    code: &str,
    key: Option<&str>,
    hello: String,
    viewers: Arc<AtomicUsize>,
) -> Result<mpsc::Sender<Bytes>> {
    let ws_base = if let Some(r) = base.strip_prefix("https://") {
        format!("wss://{r}")
    } else if let Some(r) = base.strip_prefix("http://") {
        format!("ws://{r}")
    } else {
        format!("wss://{base}")
    };
    let mut url = format!("{ws_base}/ws/host/{code}");
    if let Some(k) = key {
        url.push_str("?key=");
        url.push_str(k);
    }
    let (ws, _) = tokio_tungstenite::connect_async(url).await.map_err(|e| {
        use tokio_tungstenite::tungstenite::Error;
        match e {
            Error::Http(r) if r.status() == 401 => anyhow::anyhow!("the relay rejected the host key (--host-key)"),
            Error::Http(r) if r.status() == 409 => anyhow::anyhow!("that code is already live on the relay, pick another with --code"),
            other => anyhow::anyhow!("can't connect to the relay: {other}"),
        }
    })?;
    let (mut sink, mut stream) = ws.split();
    sink.send(Message::Text(hello.into())).await?;
    let (tx, mut rx) = mpsc::channel::<Bytes>(90);
    tokio::spawn(async move {
        while let Some(b) = rx.recv().await {
            if sink.send(Message::Binary(b)).await.is_err() {
                break;
            }
        }
    });
    tokio::spawn(async move {
        while let Some(Ok(m)) = stream.next().await {
            if let Message::Text(t) = m {
                if let Some(rest) = t.split(r#""viewers":"#).nth(1) {
                    let n: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
                    if let Ok(n) = n.parse() {
                        viewers.store(n, Ordering::Relaxed);
                    }
                }
            }
        }
    });
    Ok(tx)
}

// ------------------------------------------------------------------ tunnel

async fn start_tunnel(port: u16, json: bool) -> Result<(Child, String)> {
    let exe = if cfg!(windows) { "cloudflared.exe" } else { "cloudflared" };
    if !json {
        println!("Starting a Cloudflare quick tunnel...");
    }
    let mut child = Command::new(exe)
        .args(["tunnel", "--no-autoupdate", "--url", &format!("http://127.0.0.1:{port}")])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .map_err(|e| {
            if e.kind() == std::io::ErrorKind::NotFound {
                anyhow::anyhow!(
                    "--tunnel needs cloudflared, which wasn't found.\n  Windows: winget install Cloudflare.cloudflared\n  Linux:   https://developers.cloudflare.com/cloudflare-one/connections/connect-networks/downloads/"
                )
            } else {
                e.into()
            }
        })?;
    let stderr = child.stderr.take().context("no tunnel output")?;
    let mut lines = BufReader::new(stderr).lines();
    let found = tokio::time::timeout(Duration::from_secs(40), async {
        while let Ok(Some(line)) = lines.next_line().await {
            if let Some(i) = line.find("https://") {
                let rest = &line[i..];
                let end = rest.find(|c: char| c.is_whitespace() || c == '|').unwrap_or(rest.len());
                let url = &rest[..end];
                if url.contains(".trycloudflare.com") {
                    return Some(url.to_string());
                }
            }
        }
        None
    })
    .await
    .ok()
    .flatten();
    let Some(url) = found else {
        let _ = child.kill().await;
        bail!("cloudflared didn't give a public address in time");
    };
    // keep draining so the pipe never fills up
    tokio::spawn(async move { while let Ok(Some(_)) = lines.next_line().await {} });
    Ok((child, url))
}
