//! Screen capture + hardware encoding by driving ffmpeg, plus the splitter that
//! turns ffmpeg's raw H.264 byte stream into one message per frame.
//!
//! Why ffmpeg: the fast paths (NVENC / AMF / Quick Sync / VAAPI, with the frame
//! never leaving the GPU) already exist there and are maintained for every
//! driver. Beam probes the real pipelines on the streamer's machine at startup
//! and uses the first one that actually works.

use anyhow::{bail, Context, Result};
use std::{
    collections::HashSet,
    path::{Path, PathBuf},
    process::Stdio,
    time::Duration,
};
use tokio::process::{Child, Command};

#[derive(Clone, Debug)]
pub struct CaptureOpts {
    pub fps: u32,
    /// Scale output to this height (keeps aspect ratio). None = native.
    pub height: Option<u32>,
    pub bitrate_mbps: Option<f32>,
    /// auto | nvenc | amf | qsv | vaapi | x264
    pub encoder: String,
    /// auto | ddagrab | gdigrab | x11 | kms | test
    pub capture: String,
    pub monitor: u32,
    /// Linux/X11 only: capture a region, "WxH+X+Y".
    pub area: Option<String>,
    pub gop_secs: f32,
    pub display: Option<String>,
    pub verbose: bool,
    /// Print machine-readable events instead of human text (used by the app window).
    pub json: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Enc {
    Nvenc,
    Amf,
    Qsv,
    Vaapi,
    X264,
}

impl Enc {
    fn ffmpeg_name(self) -> &'static str {
        match self {
            Enc::Nvenc => "h264_nvenc",
            Enc::Amf => "h264_amf",
            Enc::Qsv => "h264_qsv",
            Enc::Vaapi => "h264_vaapi",
            Enc::X264 => "libx264",
        }
    }
    fn short(self) -> &'static str {
        match self {
            Enc::Nvenc => "nvenc",
            Enc::Amf => "amf",
            Enc::Qsv => "qsv",
            Enc::Vaapi => "vaapi",
            Enc::X264 => "x264",
        }
    }
}

/// Where frames live after capture.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Frames {
    /// Normal RAM (x11grab, gdigrab, test pattern).
    Sys,
    /// Direct3D 11 GPU textures (ddagrab). Can go straight into the encoder.
    D3d11,
}

#[derive(Clone, Debug)]
pub struct Plan {
    pub capture_name: String,
    pub encoder_name: String,
    kind: Enc,
    input: Vec<String>,
    vf: Option<String>,
    enc: Vec<String>,
}

impl Plan {
    pub fn label(&self) -> String {
        format!("{} + {}", self.capture_name, self.encoder_name)
    }

    fn base(loglevel: &str) -> Vec<String> {
        ["-hide_banner", "-loglevel", loglevel, "-nostdin"]
            .iter()
            .map(|s| s.to_string())
            .collect()
    }

    fn middle(&self) -> Vec<String> {
        let mut a = self.input.clone();
        if let Some(vf) = &self.vf {
            a.push("-vf".into());
            a.push(vf.clone());
        }
        a.extend(self.enc.iter().cloned());
        a
    }

    fn probe_args(&self) -> Vec<String> {
        let mut a = Self::base("info");
        a.extend(self.middle());
        a.extend(["-frames:v", "12", "-f", "null", "-"].map(String::from));
        a
    }

    pub fn run_args(&self, verbose: bool) -> Vec<String> {
        let mut a = Self::base(if verbose { "warning" } else { "error" });
        a.extend(self.middle());
        a.extend(
            [
                "-an",
                // SPS/PPS in front of every keyframe, and an access-unit delimiter in front
                // of every frame so the byte stream can be cut into frames.
                "-bsf:v",
                "dump_extra=freq=keyframe,h264_metadata=aud=insert",
                "-flush_packets",
                "1",
                "-f",
                "h264",
                "pipe:1",
            ]
            .map(String::from),
        );
        a
    }

    pub fn command_line(&self, ffmpeg: &Path, verbose: bool) -> String {
        let mut s = ffmpeg.display().to_string();
        for a in self.run_args(verbose) {
            s.push(' ');
            if a.contains(' ') || a.contains(',') || a.contains(':') && a.contains('=') {
                s.push('"');
                s.push_str(&a);
                s.push('"');
            } else {
                s.push_str(&a);
            }
        }
        s
    }

    fn set_rate(&mut self, kbps: u32, fps: u32, gop: u32) {
        self.enc = enc_args(self.kind, kbps, fps, gop);
    }
}

fn enc_args(kind: Enc, kbps: u32, _fps: u32, gop: u32) -> Vec<String> {
    let b = format!("{kbps}k");
    let buf = format!("{}k", (kbps / 2).max(500));
    let g = gop.to_string();
    let v: Vec<&str> = match kind {
        Enc::Nvenc => vec![
            "-c:v", "h264_nvenc", "-preset", "p4", "-tune", "ll", "-rc", "cbr", "-b:v", &b,
            "-maxrate", &b, "-bufsize", &buf, "-g", &g, "-bf", "0", "-profile:v", "high",
        ],
        Enc::Amf => vec![
            "-c:v", "h264_amf", "-usage", "ultralowlatency", "-quality", "speed", "-rc", "cbr",
            "-b:v", &b, "-maxrate", &b, "-bufsize", &buf, "-g", &g, "-profile:v", "high",
        ],
        Enc::Qsv => vec![
            "-c:v", "h264_qsv", "-preset", "veryfast", "-b:v", &b, "-maxrate", &b, "-g", &g,
            "-bf", "0", "-look_ahead", "0", "-async_depth", "1", "-profile:v", "high",
        ],
        Enc::Vaapi => vec![
            "-c:v", "h264_vaapi", "-b:v", &b, "-maxrate", &b, "-g", &g, "-bf", "0",
        ],
        Enc::X264 => {
            let params = format!("keyint={gop}:min-keyint={gop}:scenecut=0:repeat-headers=1");
            return [
                "-c:v", "libx264", "-preset", "ultrafast", "-tune", "zerolatency", "-b:v", &b,
                "-maxrate", &b, "-bufsize", &buf, "-g", &g, "-bf", "0", "-profile:v", "high",
                "-x264-params", &params,
            ]
            .iter()
            .map(|s| s.to_string())
            .collect();
        }
    };
    v.into_iter().map(String::from).collect()
}

// ------------------------------------------------------------------ ffmpeg

pub fn find_ffmpeg(explicit: Option<&Path>) -> Result<PathBuf> {
    let exe = if cfg!(windows) { "ffmpeg.exe" } else { "ffmpeg" };
    if let Some(p) = explicit {
        return Ok(p.to_path_buf());
    }
    if let Ok(me) = std::env::current_exe() {
        if let Some(dir) = me.parent() {
            let p = dir.join(exe);
            if p.is_file() {
                return Ok(p);
            }
        }
    }
    let ok = std::process::Command::new(exe)
        .arg("-version")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false);
    if ok {
        return Ok(PathBuf::from(exe));
    }
    let hint = if cfg!(windows) {
        "Install it with:  winget install Gyan.FFmpeg\n  (or download ffmpeg.exe from https://www.gyan.dev/ffmpeg/builds/ and put it next to beam.exe)"
    } else {
        "Install it with your package manager, e.g.  sudo apt install ffmpeg"
    };
    bail!("ffmpeg was not found, and beam needs it to capture and encode your screen.\n  {hint}")
}

async fn ffmpeg_list(ffmpeg: &Path, what: &str) -> HashSet<String> {
    let out = Command::new(ffmpeg)
        .args(["-hide_banner", what])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .await;
    let mut set = HashSet::new();
    if let Ok(o) = out {
        for line in String::from_utf8_lossy(&o.stdout).lines() {
            // lines look like " V....D h264_nvenc   NVIDIA ..."
            let mut it = line.split_whitespace();
            if let (Some(flags), Some(name)) = (it.next(), it.next()) {
                if flags.len() >= 2 {
                    set.insert(name.to_string());
                }
            }
        }
    }
    set
}

// -------------------------------------------------------------- candidates

fn parse_area(a: &str) -> Option<(String, String)> {
    // "1920x1080+0+0" -> ("1920x1080", "0,0")
    let (size, rest) = a.split_once('+')?;
    let (x, y) = rest.split_once('+')?;
    Some((size.to_string(), format!("{x},{y}")))
}

struct Ctx<'a> {
    o: &'a CaptureOpts,
    fps: u32,
    kbps: u32,
    gop: u32,
}

fn scale_filter(o: &CaptureOpts) -> Option<String> {
    o.height.map(|h| format!("scale=-2:{h}:flags=fast_bilinear"))
}

fn join_vf(parts: &[Option<String>]) -> Option<String> {
    let v: Vec<&str> = parts.iter().flatten().map(|s| s.as_str()).collect();
    if v.is_empty() {
        None
    } else {
        Some(v.join(","))
    }
}

/// Format conversion each encoder wants for frames that are in RAM.
fn sys_format(kind: Enc) -> &'static str {
    match kind {
        Enc::Nvenc => "format=bgr0",
        Enc::Amf => "format=bgra",
        Enc::Qsv => "format=nv12",
        Enc::Vaapi => "format=nv12,hwupload",
        Enc::X264 => "format=yuv420p",
    }
}

fn build(
    cx: &Ctx,
    capture_name: &str,
    input: Vec<String>,
    frames: Frames,
    kind: Enc,
    direct: bool,
) -> Plan {
    let s = |v: &[&str]| v.iter().map(|x| x.to_string()).collect::<Vec<_>>();
    let mut input = input;
    let mut vf = None;
    if direct && frames == Frames::D3d11 {
        // Frame stays on the GPU. Quick Sync needs a hand-over to its own device.
        if kind == Enc::Qsv {
            vf = Some("hwmap=derive_device=qsv,vpp_qsv=format=nv12".to_string());
        }
    } else {
        let dl = (frames == Frames::D3d11).then(|| "hwdownload,format=bgra".to_string());
        if kind == Enc::Vaapi {
            input.splice(0..0, s(&["-vaapi_device", "/dev/dri/renderD128"]));
        }
        vf = join_vf(&[dl, scale_filter(cx.o), Some(sys_format(kind).to_string())]);
    }
    let mut p = Plan {
        capture_name: capture_name.to_string(),
        encoder_name: kind.ffmpeg_name().to_string(),
        kind,
        input,
        vf,
        enc: vec![],
    };
    p.set_rate(cx.kbps, cx.fps, cx.gop);
    p
}

fn candidates(
    o: &CaptureOpts,
    encoders: &HashSet<String>,
    filters: &HashSet<String>,
    kbps: u32,
) -> Vec<Plan> {
    let fps = o.fps;
    let gop = ((fps as f32 * o.gop_secs).round() as u32).max(1);
    let cx = Ctx { o, fps, kbps, gop };
    let want = |k: Enc| {
        (o.encoder == "auto" || o.encoder == k.short()) && encoders.contains(k.ffmpeg_name())
    };
    let cap_ok = |name: &str| o.capture == "auto" || o.capture == name;
    let fps_s = fps.to_string();
    let mut out: Vec<Plan> = vec![];

    let sw_order = [Enc::Nvenc, Enc::Amf, Enc::Qsv, Enc::X264];

    if cfg!(windows) {
        if cap_ok("ddagrab") && filters.contains("ddagrab") {
            let input: Vec<String> = [
                "-f".into(),
                "lavfi".into(),
                "-i".into(),
                format!("ddagrab=output_idx={}:framerate={}:draw_mouse=1", o.monitor, fps_s),
            ]
            .to_vec();
            if o.height.is_none() {
                for k in [Enc::Nvenc, Enc::Amf, Enc::Qsv] {
                    if want(k) {
                        out.push(build(&cx, "ddagrab", input.clone(), Frames::D3d11, k, true));
                    }
                }
            }
            for k in sw_order {
                if want(k) {
                    out.push(build(&cx, "ddagrab (cpu copy)", input.clone(), Frames::D3d11, k, false));
                }
            }
        }
        if cap_ok("gdigrab") {
            let input: Vec<String> = ["-f", "gdigrab", "-framerate", &fps_s, "-draw_mouse", "1", "-i", "desktop"]
                .map(String::from)
                .to_vec();
            for k in sw_order {
                if want(k) {
                    out.push(build(&cx, "gdigrab", input.clone(), Frames::Sys, k, false));
                }
            }
        }
    } else {
        let wayland = std::env::var("XDG_SESSION_TYPE").map(|v| v == "wayland").unwrap_or(false);
        let mut x11: Vec<Plan> = vec![];
        let mut kms: Vec<Plan> = vec![];
        if cap_ok("x11") {
            let disp = o
                .display
                .clone()
                .or_else(|| std::env::var("DISPLAY").ok())
                .unwrap_or_else(|| ":0".into());
            let mut input: Vec<String> = ["-f", "x11grab", "-framerate", &fps_s, "-draw_mouse", "1"]
                .map(String::from)
                .to_vec();
            let target = match o.area.as_deref().and_then(parse_area) {
                Some((size, off)) => {
                    input.push("-video_size".into());
                    input.push(size);
                    format!("{disp}+{off}")
                }
                None => disp,
            };
            input.push("-i".into());
            input.push(target);
            for k in [Enc::Nvenc, Enc::Vaapi, Enc::Qsv, Enc::X264] {
                if want(k) {
                    x11.push(build(&cx, "x11grab", input.clone(), Frames::Sys, k, false));
                }
            }
        }
        if cap_ok("kms") && want(Enc::Vaapi) {
            let scale = match o.height {
                Some(h) => format!("scale_vaapi=w=-2:h={h}:format=nv12"),
                None => "scale_vaapi=format=nv12".to_string(),
            };
            let mut p = build(
                &cx,
                "kmsgrab",
                ["-device", "/dev/dri/card0", "-f", "kmsgrab", "-framerate", &fps_s, "-i", "-"]
                    .map(String::from)
                    .to_vec(),
                Frames::Sys,
                Enc::Vaapi,
                false,
            );
            // kmsgrab hands over DRM frames, so replace the RAM-oriented filter chain.
            p.input.retain(|a| a != "-vaapi_device" && a != "/dev/dri/renderD128");
            p.input.splice(0..0, ["-init_hw_device", "vaapi=va:/dev/dri/renderD128", "-filter_hw_device", "va"].map(String::from));
            p.vf = Some(format!("hwmap=derive_device=vaapi,{scale}"));
            kms.push(p);
        }
        // On Wayland, x11grab only sees X11 apps (usually a black screen), so try kmsgrab first.
        if wayland {
            out.extend(kms);
            out.extend(x11);
        } else {
            out.extend(x11);
            out.extend(kms);
        }
    }

    if o.capture == "test" {
        out.clear();
        let size = match o.height {
            Some(h) => format!("{}x{}", (h * 16 / 9) & !1, h),
            None => "1920x1080".to_string(),
        };
        let input: Vec<String> = [
            "-re".into(),
            "-f".into(),
            "lavfi".into(),
            "-i".into(),
            format!("testsrc2=size={size}:rate={fps_s}"),
        ]
        .to_vec();
        for k in sw_order.iter().chain([Enc::Vaapi].iter()) {
            if want(*k) {
                // The test pattern is already the right size, so no scaling filter.
                let mut c = Ctx { o, fps, kbps, gop };
                let o2 = CaptureOpts { height: None, ..o.clone() };
                c.o = &o2;
                out.push(build(&c, "test pattern", input.clone(), Frames::Sys, *k, false));
            }
        }
    }
    out
}

// ------------------------------------------------------------------ probing

pub struct Chosen {
    pub plan: Plan,
    pub size: Option<(u32, u32)>,
    pub kbps: u32,
}

pub async fn choose(ffmpeg: &Path, o: &CaptureOpts) -> Result<Chosen> {
    let encoders = ffmpeg_list(ffmpeg, "-encoders").await;
    let filters = ffmpeg_list(ffmpeg, "-filters").await;
    if !encoders.contains("libx264") && !encoders.iter().any(|e| e.starts_with("h264_")) {
        bail!("this ffmpeg build has no H.264 encoder. Install a full ffmpeg build.");
    }
    let provisional = o.bitrate_mbps.map(|m| (m * 1000.0) as u32).unwrap_or(20_000);
    let cands = candidates(o, &encoders, &filters, provisional);
    if cands.is_empty() {
        bail!("no capture method is available for --capture {} --encoder {}", o.capture, o.encoder);
    }

    if !o.json {
        println!("Finding the best way to capture your screen:");
    }
    for mut plan in cands {
        use std::io::Write;
        if o.json {
            println!("{}", serde_json::json!({"ev": "trying", "label": plan.label()}));
        } else {
            print!("  {:<34}", plan.label());
        }
        let _ = std::io::stdout().flush();
        let res = probe(ffmpeg, &plan).await;
        if o.json {
            println!("{}", serde_json::json!({"ev": "try", "label": plan.label(), "ok": res.is_ok()}));
        }
        match res {
            Ok(size) => {
                if !o.json {
                    println!("ok");
                }
                let kbps = match (o.bitrate_mbps, size) {
                    (Some(m), _) => (m * 1000.0) as u32,
                    (None, Some((w, h))) => auto_kbps(w, h, o.fps),
                    (None, None) => 20_000,
                };
                let gop = ((o.fps as f32 * o.gop_secs).round() as u32).max(1);
                plan.set_rate(kbps, o.fps, gop);
                return Ok(Chosen { plan, size, kbps });
            }
            Err(e) => {
                if !o.json {
                    println!("no");
                }
                if o.verbose && !o.json {
                    eprintln!("      {e}");
                }
            }
        }
    }
    let mut msg = String::from("none of the capture/encode pipelines worked on this machine.");
    if !cfg!(windows) {
        msg.push_str("\n  Is an X11 display available (echo $DISPLAY)? On Wayland, log in with an \"Xorg\" session or try --capture kms.");
    }
    msg.push_str("\n  Run again with --verbose to see why each one failed.");
    bail!(msg)
}

/// About 0.055 bits per pixel per frame: 4K60 ~ 27 Mbit/s, 1080p60 ~ 7 Mbit/s.
fn auto_kbps(w: u32, h: u32, fps: u32) -> u32 {
    let bps = w as f64 * h as f64 * fps as f64 * 0.055;
    ((bps / 1000.0) as u32).clamp(2_500, 80_000)
}

async fn probe(ffmpeg: &Path, plan: &Plan) -> Result<Option<(u32, u32)>> {
    let child = Command::new(ffmpeg)
        .args(plan.probe_args())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .context("could not start ffmpeg")?;
    let out = tokio::time::timeout(Duration::from_secs(20), child.wait_with_output())
        .await
        .context("timed out")??;
    let err = String::from_utf8_lossy(&out.stderr).to_string();
    if !out.status.success() {
        let line = err
            .lines()
            .rev()
            .find(|l| !l.trim().is_empty())
            .unwrap_or("ffmpeg failed")
            .trim()
            .to_string();
        bail!("{line}");
    }
    Ok(parse_dims(&err))
}

/// Find "1920x1080" in the last "Video:" stream line of ffmpeg's report.
fn parse_dims(report: &str) -> Option<(u32, u32)> {
    for line in report.lines().rev() {
        if !line.contains("Video:") {
            continue;
        }
        for tok in line.split(|c: char| c.is_whitespace() || c == ',') {
            if let Some((w, h)) = tok.split_once('x') {
                if (3..=5).contains(&w.len()) && (3..=5).contains(&h.len()) {
                    if let (Ok(w), Ok(h)) = (w.parse(), h.parse()) {
                        return Some((w, h));
                    }
                }
            }
        }
    }
    None
}

pub fn spawn(ffmpeg: &Path, plan: &Plan, verbose: bool) -> Result<Child> {
    Command::new(ffmpeg)
        .args(plan.run_args(verbose))
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .kill_on_drop(true)
        .spawn()
        .context("could not start ffmpeg")
}

// ----------------------------------------------------- access unit splitter

/// Cuts an Annex-B H.264 byte stream into access units (one per frame).
/// Every frame must start with an AUD NAL, which `h264_metadata=aud=insert` guarantees.
#[derive(Default)]
pub struct AuSplitter {
    buf: Vec<u8>,
    scan: usize,
    has_vcl: bool,
    key: bool,
}

pub struct AccessUnit {
    pub key: bool,
    pub data: Vec<u8>,
}

impl AuSplitter {
    pub fn push(&mut self, data: &[u8], out: &mut Vec<AccessUnit>) {
        self.buf.extend_from_slice(data);
        loop {
            let Some(rel) = memchr::memmem::find(&self.buf[self.scan..], &[0, 0, 1]) else {
                // keep the last two bytes: they might be the start of a start code
                self.scan = self.buf.len().saturating_sub(2);
                return;
            };
            let s = self.scan + rel;
            if s + 3 >= self.buf.len() {
                self.scan = s; // NAL header byte not here yet
                return;
            }
            let nal_type = self.buf[s + 3] & 0x1f;
            let boundary = if s > 0 && self.buf[s - 1] == 0 { s - 1 } else { s };
            match nal_type {
                9 if self.has_vcl && boundary > 0 => {
                    let rest = self.buf.split_off(boundary);
                    let au = std::mem::replace(&mut self.buf, rest);
                    out.push(AccessUnit { key: self.key, data: au });
                    self.has_vcl = false;
                    self.key = false;
                    self.scan = 3 + (s - boundary);
                    continue;
                }
                1 | 5 => {
                    self.has_vcl = true;
                    if nal_type == 5 {
                        self.key = true;
                    }
                }
                _ => {}
            }
            self.scan = s + 3;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn au(key: bool, payload: usize) -> Vec<u8> {
        let mut v = vec![0, 0, 0, 1, 0x09, 0xf0]; // AUD
        if key {
            v.extend([0, 0, 0, 1, 0x67, 1, 2, 3]); // SPS
            v.extend([0, 0, 0, 1, 0x68, 4]); // PPS
            v.extend([0, 0, 1, 0x65]);
        } else {
            v.extend([0, 0, 0, 1, 0x41]);
        }
        v.extend(std::iter::repeat(0x55).take(payload));
        v
    }

    #[test]
    fn splits_frames_even_when_fed_byte_by_byte() {
        let frames = [au(true, 50), au(false, 10), au(false, 7), au(true, 20), au(false, 3)];
        let all: Vec<u8> = frames.iter().flatten().copied().collect();
        for chunk in [1usize, 2, 3, 5, 17, 4096] {
            let mut sp = AuSplitter::default();
            let mut got = vec![];
            for c in all.chunks(chunk) {
                sp.push(c, &mut got);
            }
            // the last frame is only released when the next AUD shows up
            assert_eq!(got.len(), frames.len() - 1, "chunk={chunk}");
            for (i, g) in got.iter().enumerate() {
                assert_eq!(g.data, frames[i], "chunk={chunk} frame={i}");
            }
            assert_eq!(
                got.iter().map(|g| g.key).collect::<Vec<_>>(),
                vec![true, false, false, true]
            );
        }
    }

    #[test]
    fn doubled_aud_does_not_make_empty_frames() {
        let mut stream = vec![0, 0, 0, 1, 0x09, 0xf0, 0, 0, 0, 1, 0x09, 0xf0, 0, 0, 0, 1, 0x41, 9, 9];
        stream.extend([0, 0, 0, 1, 0x09, 0xf0, 0, 0, 0, 1, 0x41, 7]);
        let mut sp = AuSplitter::default();
        let mut got = vec![];
        sp.push(&stream, &mut got);
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].data.len(), 6 + 6 + 7);
    }

    #[test]
    fn dims_parse() {
        let r = "  Stream #0:0: Video: rawvideo (BGR[0] / 0x30524742), bgr0, 3840x2160, 60 fps\n  Stream #0:0: Video: h264 (libx264), yuv420p(progressive), 1920x1080 [SAR 1:1 DAR 16:9], q=2-31, 60 fps";
        assert_eq!(parse_dims(r), Some((1920, 1080)));
        assert_eq!(auto_kbps(3840, 2160, 60), 27_371);
    }
}
