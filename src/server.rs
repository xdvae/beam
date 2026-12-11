//! HTTP + WebSocket server: serves the viewer page and relays frames.

use crate::hub::{normalize_code, Hub, HEADER_LEN, FLAG_END, FLAG_KEY};
use anyhow::Result;
use axum::{
    extract::{
        ws::{CloseFrame, Message, WebSocket, WebSocketUpgrade},
        Path, Query, State,
    },
    http::{header, StatusCode},
    response::{Html, IntoResponse, Response},
    routing::get,
    Router,
};
use std::{collections::HashMap, sync::Arc};
use tokio::sync::broadcast::error::RecvError;

const VIEWER_HTML: &str = include_str!("viewer.html");

#[derive(Clone)]
pub struct AppState {
    pub hub: Hub,
    /// If set, hosts must present this key to open a room on this relay.
    pub host_key: Option<Arc<str>>,
}

pub fn router(state: AppState) -> Router {
    Router::new()
        .route("/", get(index))
        .route("/health", get(|| async { "ok" }))
        .route("/api/room/{code}", get(room_status))
        .route("/ws/view/{code}", get(view_upgrade))
        .route("/ws/host/{code}", get(host_upgrade))
        .with_state(state)
}

async fn index() -> Response {
    (
        [
            (header::CONTENT_TYPE, "text/html; charset=utf-8"),
            (header::CACHE_CONTROL, "no-store"),
        ],
        Html(VIEWER_HTML),
    )
        .into_response()
}

async fn room_status(State(st): State<AppState>, Path(code): Path<String>) -> StatusCode {
    match normalize_code(&code).and_then(|c| st.hub.get(&c)) {
        Some(_) => StatusCode::OK,
        None => StatusCode::NOT_FOUND,
    }
}

// ---------------------------------------------------------------- viewers

async fn view_upgrade(
    State(st): State<AppState>,
    Path(code): Path<String>,
    ws: WebSocketUpgrade,
) -> Response {
    let Some(room) = normalize_code(&code).and_then(|c| st.hub.get(&c)) else {
        return (StatusCode::NOT_FOUND, "no live stream with that code").into_response();
    };
    ws.on_upgrade(move |mut socket| async move {
        let joined = room.join();
        if socket
            .send(Message::Text(joined.hello.clone().into()))
            .await
            .is_err()
        {
            return;
        }
        for m in joined.backlog {
            if socket.send(Message::Binary(m)).await.is_err() {
                return;
            }
        }
        let mut rx = joined.rx;
        // After falling behind we drop frames until the next keyframe, so the
        // viewer's decoder never sees a delta frame whose reference is missing.
        let mut need_key = false;
        loop {
            tokio::select! {
                r = rx.recv() => match r {
                    Ok(m) => {
                        if m[0] & FLAG_END != 0 {
                            let _ = socket.send(Message::Text(r#"{"t":"end"}"#.into())).await;
                            let _ = socket.send(Message::Close(Some(CloseFrame { code: 1000, reason: "ended".into() }))).await;
                            break;
                        }
                        if need_key {
                            if m[0] & FLAG_KEY == 0 { continue; }
                            need_key = false;
                        }
                        if socket.send(Message::Binary(m)).await.is_err() { break; }
                    }
                    Err(RecvError::Lagged(_)) => need_key = true,
                    Err(RecvError::Closed) => break,
                },
                incoming = socket.recv() => match incoming {
                    None | Some(Err(_)) | Some(Ok(Message::Close(_))) => break,
                    _ => {}
                },
            }
        }
    })
}

// ------------------------------------------------------------------ hosts

async fn host_upgrade(
    State(st): State<AppState>,
    Path(code): Path<String>,
    Query(q): Query<HashMap<String, String>>,
    ws: WebSocketUpgrade,
) -> Response {
    if let Some(want) = &st.host_key {
        if q.get("key").map(String::as_str) != Some(&**want) {
            return (StatusCode::UNAUTHORIZED, "wrong host key").into_response();
        }
    }
    let Some(code) = normalize_code(&code) else {
        return (StatusCode::BAD_REQUEST, "bad code").into_response();
    };
    let room = match st.hub.open(&code) {
        Ok(r) => r,
        Err(e) => return (StatusCode::CONFLICT, e).into_response(),
    };
    let hub = st.hub.clone();
    ws.on_upgrade(move |socket| host_loop(socket, room, hub, code))
}

async fn host_loop(mut socket: WebSocket, room: Arc<crate::hub::Room>, hub: Hub, code: String) {
    let mut viewers = room.watch_viewers();
    loop {
        tokio::select! {
            msg = socket.recv() => match msg {
                Some(Ok(Message::Binary(b))) if b.len() >= HEADER_LEN => room.publish(b),
                Some(Ok(Message::Text(t))) => room.set_hello(t.to_string()),
                None | Some(Err(_)) | Some(Ok(Message::Close(_))) => break,
                _ => {}
            },
            Ok(()) = viewers.changed() => {
                let n = *viewers.borrow_and_update();
                if socket.send(Message::Text(format!(r#"{{"viewers":{n}}}"#).into())).await.is_err() {
                    break;
                }
            }
        }
    }
    hub.close(&code);
}

// ---------------------------------------------------------------- serving

/// Make a throwaway self-signed certificate valid for localhost and every local IP.
/// Browsers show a warning once; after that WebCodecs works (it needs HTTPS).
pub fn self_signed() -> Result<(Vec<u8>, Vec<u8>)> {
    let mut names = vec!["localhost".to_string(), "127.0.0.1".to_string()];
    if let Ok(ifs) = local_ip_address::list_afinet_netifas() {
        for (_, ip) in ifs {
            if ip.is_ipv4() {
                names.push(ip.to_string());
            }
        }
    }
    names.sort();
    names.dedup();
    let ck = rcgen::generate_simple_self_signed(names)?;
    Ok((
        ck.cert.pem().into_bytes(),
        ck.key_pair.serialize_pem().into_bytes(),
    ))
}

pub async fn serve(app: Router, listener: std::net::TcpListener, tls: bool) -> Result<()> {
    listener.set_nonblocking(true)?;
    if tls {
        let (cert, key) = self_signed()?;
        let cfg = axum_server::tls_rustls::RustlsConfig::from_pem(cert, key).await?;
        axum_server::from_tcp_rustls(listener, cfg)
            .serve(app.into_make_service())
            .await?;
    } else {
        axum::serve(tokio::net::TcpListener::from_std(listener)?, app).await?;
    }
    Ok(())
}
