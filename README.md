# beam

Free screen sharing, up to 4K at 60 fps, no paywall. One person starts a stream and gets a code. Everyone else opens a link in their browser, types the code and watches. Viewers install nothing.

```
you:      beam                      ->  Code: K7QM-2XPD   Link: https://...
friends:  open the link, type K7QM-2XPD
```

## Quick start

**Windows**: unzip `beam-windows-x64.zip` and double-click `beam.exe` (ffmpeg is in the zip). Allow it through the firewall when Windows asks.

**Linux**: install ffmpeg (`sudo apt install ffmpeg`), then run `./beam`.

A control panel opens in your browser. Pick a quality and who can watch, press **Start sharing**, and send friends the code and link. beam finds the fastest way to capture and compress on your machine by itself, and shows you what it picked.

Prefer a terminal? `beam host` does the same thing with flags (everything below), and `beam gui` reopens the control panel.

## Getting friends who are not on your network

Pick one:

| How | Command | Notes |
|---|---|---|
| **Tunnel** (easiest) | `beam --tunnel` | Needs [cloudflared](https://developers.cloudflare.com/cloudflare-one/connections/connect-networks/downloads/) installed (`winget install Cloudflare.cloudflared`). Gives a public `https://...trycloudflare.com` link. No account, nothing to configure. Fine for small groups; Cloudflare's free quick tunnels are meant for testing, so don't rely on them for heavy daily use. |
| **Port forward** | `beam` | Forward TCP port 8787 on your router to your PC, share `https://YOUR-PUBLIC-IP:8787/?c=CODE`. Viewers see a one-time certificate warning (self-signed): Advanced, then Proceed. |
| **Your own relay** | `beam --server https://relay.example.com` | Best for several viewers at 4K: you upload once and the relay sends it to everyone. See below. |
| **Same network** | `beam` | Use the LAN link it prints. |

### Running a relay

```
beam relay --no-tls --port 8787 --host-key SOMETHING-SECRET
```

Put it behind anything that gives you HTTPS (Caddy, nginx, Render, Fly, a Cloudflare tunnel...). Then streamers run
`beam --server https://relay.example.com --host-key SOMETHING-SECRET`. The relay never decodes video, it only forwards it, so a small VPS is enough. Bandwidth is what you pay for: roughly 27 Mbit/s per viewer at 4K60.

## Quality

Nothing is capped. You get what your GPU and connection can do.

```
beam --res 2160p --fps 60          # 4K60 (default is your screen's native size at 60 fps)
beam --res 1440p --fps 120
beam --res 1080p --bitrate 12      # Mbit/s; default is ~0.055 bits/pixel/frame (4K60 ~ 27, 1080p60 ~ 7)
beam --monitor 1                   # Windows: second monitor
beam --area 1920x1080+0+0          # Linux/X11: one region/monitor
```

**4K60 needs a hardware encoder.** beam probes these on startup and uses the first that works:
NVIDIA NVENC, AMD AMF, Intel Quick Sync, VAAPI (Linux Intel/AMD), then software x264 as a last resort.
Software x264 is fine for 1080p60 but cannot do 4K60 on most CPUs. You'll see which one was picked at startup. Force one with `--encoder nvenc|amf|qsv|vaapi|x264`.

Bandwidth per viewer is the bitrate (about 7 Mbit/s for 1080p60, 27 for 4K60). Without a relay, you upload that once per viewer.

## Command line options

`beam --help` lists everything. Useful extras: `--code MYCODE` (pick your own code), `--gop 1` (keyframe every second: faster joins), `--verbose` (show why a capture method failed), `--print-command` (show the exact ffmpeg command).

## Troubleshooting

- **"ffmpeg was not found"**: Windows `winget install Gyan.FFmpeg` or put `ffmpeg.exe` next to `beam.exe`; Linux `sudo apt install ffmpeg`.
- **"none of the capture/encode pipelines worked"**: run with `--verbose`. On Linux you need an X11 session (see Wayland below).
- **Linux + Wayland** (default on recent GNOME/KDE): beam's X11 capture only sees X11 apps and often shows black. Easiest fix: at the login screen pick the "Xorg" / "on Xorg" session. Alternative for Intel/AMD GPUs: `--capture kms`, which needs permission: `sudo setcap cap_sys_admin+ep $(which ffmpeg)`. Native Wayland (PipeWire) capture is not built in yet.
- **Viewer says it needs HTTPS**: the video decoder in browsers only works on `https://` (or localhost). Use the https link beam prints, or `--tunnel`.
- **Viewer sees a certificate warning**: expected for the self-signed LAN/port-forward mode. Advanced, then Proceed. `--tunnel` and a relay behind real HTTPS don't have this.
- **Choppy for one viewer only**: their connection can't keep up with the bitrate. Use a lower `--bitrate`/`--res`. Slow viewers never slow down the others, they skip ahead to the next keyframe.

## What it does not do (yet)

- **No audio.** Video only.
- Delivery is over WebSocket (TCP), so on a bad network a viewer can see stutter and a catch-up jump where WebRTC would degrade more gracefully.
- Anyone with the code can watch. Codes are 8 random characters (about 1.1 trillion combinations) and only exist while you're live.

## How it works

```
screen -> ffmpeg (capture + GPU H.264 encode) -> beam -> WebSocket -> browser (WebCodecs hardware decode) -> canvas
```

beam is a single Rust program. It runs ffmpeg for capture and encoding, cuts the H.264 stream into frames, and relays them over WebSockets with a replay of the current group of pictures so late joiners start instantly. The viewer page is built in. Rust handles the networking, relay and process control; the heavy video work is done by your GPU, which is where the speed comes from.

## Building from source

```
cargo build --release        # needs Rust: https://rustup.rs
```

On Windows, the included GitHub Actions workflow (`.github/workflows/build.yml`) builds `beam-windows-x64.zip` (with ffmpeg) and `beam-linux-x64.tar.gz` on every push. ffmpeg is a separate program under its own license (the bundled Windows build is GPL); beam only runs it.
