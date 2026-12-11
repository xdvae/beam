//! Rooms: one host publishes encoded frames, many viewers subscribe.
//!
//! Wire format of a video message (binary):
//!   byte 0      flags: bit0 = keyframe, bit7 = end of stream
//!   bytes 1..9  presentation time in microseconds, big endian
//!   bytes 9..   one H.264 access unit in Annex-B format
//!
//! The relay never decodes anything. It only looks at the flags byte.

use bytes::Bytes;
use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
};
use tokio::sync::{broadcast, watch};

pub const FLAG_KEY: u8 = 0x01;
pub const FLAG_END: u8 = 0x80;
pub const HEADER_LEN: usize = 9;

/// Upper bound for the replay cache of the current GOP.
const MAX_GOP_BYTES: usize = 96 * 1024 * 1024;

#[derive(Default)]
struct RoomState {
    hello: String,
    /// Frames from the latest keyframe up to now. New viewers get these first.
    gop: Vec<Bytes>,
    gop_bytes: usize,
}

pub struct Room {
    tx: broadcast::Sender<Bytes>,
    state: Mutex<RoomState>,
    viewers: watch::Sender<usize>,
}

pub struct Joined {
    pub hello: String,
    pub backlog: Vec<Bytes>,
    pub rx: broadcast::Receiver<Bytes>,
    pub _guard: ViewerGuard,
}

/// Keeps the viewer count right when a viewer goes away.
pub struct ViewerGuard {
    room: Arc<Room>,
}

impl Drop for ViewerGuard {
    fn drop(&mut self) {
        self.room.viewers.send_modify(|n| *n = n.saturating_sub(1));
    }
}

impl Room {
    fn new() -> Arc<Self> {
        let (tx, _) = broadcast::channel(240);
        let (viewers, _) = watch::channel(0);
        Arc::new(Room {
            tx,
            state: Mutex::new(RoomState::default()),
            viewers,
        })
    }

    pub fn set_hello(&self, hello: String) {
        self.state.lock().unwrap().hello = hello;
    }

    /// Store the frame in the replay cache and fan it out to all viewers.
    pub fn publish(&self, msg: Bytes) {
        if msg.len() < HEADER_LEN {
            return;
        }
        let key = msg[0] & FLAG_KEY != 0;
        let mut st = self.state.lock().unwrap();
        if key {
            st.gop.clear();
            st.gop_bytes = 0;
        }
        if key || !st.gop.is_empty() {
            st.gop_bytes += msg.len();
            st.gop.push(msg.clone());
            if st.gop_bytes > MAX_GOP_BYTES {
                // Runaway stream without keyframes. Stop caching until the next one.
                st.gop.clear();
                st.gop_bytes = 0;
            }
        }
        // Sent while holding the lock so that join() sees a consistent cut.
        let _ = self.tx.send(msg);
    }

    pub fn end(&self) {
        let mut msg = vec![0u8; HEADER_LEN];
        msg[0] = FLAG_END;
        let _ = self.tx.send(Bytes::from(msg));
    }

    pub fn join(self: &Arc<Self>) -> Joined {
        let st = self.state.lock().unwrap();
        let rx = self.tx.subscribe();
        let joined = Joined {
            hello: st.hello.clone(),
            backlog: st.gop.clone(),
            rx,
            _guard: ViewerGuard { room: self.clone() },
        };
        drop(st);
        self.viewers.send_modify(|n| *n += 1);
        joined
    }

    pub fn watch_viewers(&self) -> watch::Receiver<usize> {
        self.viewers.subscribe()
    }
}

#[derive(Clone, Default)]
pub struct Hub {
    rooms: Arc<Mutex<HashMap<String, Arc<Room>>>>,
}

impl Hub {
    /// Create a room for a host. Fails if the code is already live.
    pub fn open(&self, code: &str) -> Result<Arc<Room>, &'static str> {
        let mut rooms = self.rooms.lock().unwrap();
        if rooms.contains_key(code) {
            return Err("that code is already in use");
        }
        let room = Room::new();
        rooms.insert(code.to_string(), room.clone());
        Ok(room)
    }

    pub fn get(&self, code: &str) -> Option<Arc<Room>> {
        self.rooms.lock().unwrap().get(code).cloned()
    }

    pub fn close(&self, code: &str) {
        if let Some(room) = self.rooms.lock().unwrap().remove(code) {
            room.end();
        }
    }
}

const ALPHABET: &[u8; 32] = b"ABCDEFGHJKLMNPQRSTUVWXYZ23456789";

/// 8 characters, no look-alikes (no 0/O, 1/I). About 1.1 trillion combinations.
pub fn new_code() -> String {
    use rand::Rng;
    let mut rng = rand::rng();
    (0..8)
        .map(|_| ALPHABET[rng.random_range(0..32)] as char)
        .collect()
}

/// Accepts "abcd-efgh", " ABCDEFGH " etc. Returns None if it can't be a code.
pub fn normalize_code(s: &str) -> Option<String> {
    let c: String = s
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .map(|c| c.to_ascii_uppercase())
        .collect();
    if (4..=16).contains(&c.len()) {
        Some(c)
    } else {
        None
    }
}

pub fn pretty_code(code: &str) -> String {
    if code.len() == 8 {
        format!("{}-{}", &code[..4], &code[4..])
    } else {
        code.to_string()
    }
}
