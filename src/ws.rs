//! A tiny, dependency-free WebSocket server (RFC 6455, the subset a
//! browser needs) plus a static file handler for the reference frontend.
//!
//! Threading model: one accept loop, one thread per connection for
//! writing frames (blocking on a [`Broadcaster`] condvar) and one reader
//! thread per connection turning key messages into [`Input`] events.

use crate::machine::{Input, Model};
use std::collections::VecDeque;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;

const INDEX_HTML: &str = include_str!("../web/index.html");

// --- Broadcaster: publish latest frame to all clients --------------------

struct Shared {
    generation: u64,
    video: Arc<Vec<u8>>, // full WS binary frame, ready to write
    audio: Arc<Vec<u8>>,
    /// The JSON config as a ready-to-write WS text frame. Re-published when
    /// the stream parameters change (e.g. a snapshot switches the model);
    /// each client sends it once per `config_gen`.
    config: Arc<Vec<u8>>,
    config_gen: u64,
}

pub struct Broadcaster {
    inner: Mutex<Shared>,
    cv: Condvar,
}

impl Broadcaster {
    pub fn new() -> Arc<Self> {
        Arc::new(Broadcaster {
            inner: Mutex::new(Shared {
                generation: 0,
                video: Arc::new(Vec::new()),
                audio: Arc::new(Vec::new()),
                config: Arc::new(Vec::new()),
                config_gen: 0,
            }),
            cv: Condvar::new(),
        })
    }

    /// Called by the emulator thread once per frame with pre-built WS frames.
    pub fn publish(&self, video: Vec<u8>, audio: Vec<u8>) {
        let mut s = self.inner.lock().unwrap();
        s.generation += 1;
        s.video = Arc::new(video);
        s.audio = Arc::new(audio);
        self.cv.notify_all();
    }

    /// Publish (or re-publish) the JSON config sent to every client.
    pub fn publish_config(&self, json: &str) {
        let mut s = self.inner.lock().unwrap();
        s.generation += 1;
        s.config = Arc::new(build_frame(OP_TEXT, json.as_bytes()));
        s.config_gen += 1;
        self.cv.notify_all();
    }

    /// Block until anything newer than `last` is available.
    #[allow(clippy::type_complexity)]
    fn wait(&self, last: u64) -> (u64, u64, Arc<Vec<u8>>, Arc<Vec<u8>>, Arc<Vec<u8>>) {
        let mut s = self.inner.lock().unwrap();
        while s.generation == last {
            s = self.cv.wait(s).unwrap();
        }
        (s.generation, s.config_gen, s.config.clone(), s.video.clone(), s.audio.clone())
    }
}

// --- Input queue ---------------------------------------------------------

pub struct InputQueue {
    q: Mutex<VecDeque<Input>>,
}

impl InputQueue {
    pub fn new() -> Arc<Self> {
        Arc::new(InputQueue { q: Mutex::new(VecDeque::new()) })
    }
    fn push(&self, ev: Input) {
        self.q.lock().unwrap().push_back(ev);
    }
    /// Drain everything queued since last call (called by the emulator).
    pub fn drain(&self) -> Vec<Input> {
        self.q.lock().unwrap().drain(..).collect()
    }
}

// --- WebSocket framing ----------------------------------------------------

const OP_TEXT: u8 = 0x1;
const OP_BINARY: u8 = 0x2;
const OP_CLOSE: u8 = 0x8;
const OP_PING: u8 = 0x9;

/// Build an unmasked server->client frame.
pub fn build_frame(opcode: u8, payload: &[u8]) -> Vec<u8> {
    let mut f = Vec::with_capacity(payload.len() + 10);
    f.push(0x80 | opcode); // FIN + opcode
    let len = payload.len();
    if len < 126 {
        f.push(len as u8);
    } else if len < 65536 {
        f.push(126);
        f.extend_from_slice(&(len as u16).to_be_bytes());
    } else {
        f.push(127);
        f.extend_from_slice(&(len as u64).to_be_bytes());
    }
    f.extend_from_slice(payload);
    f
}

/// Read one raw WebSocket frame: (fin, opcode, payload). None on EOF.
fn read_raw_frame(r: &mut impl Read) -> Option<(bool, u8, Vec<u8>)> {
    let mut hdr = [0u8; 2];
    r.read_exact(&mut hdr).ok()?;
    let fin = hdr[0] & 0x80 != 0;
    let opcode = hdr[0] & 0x0f;
    let masked = hdr[1] & 0x80 != 0;
    let mut len = (hdr[1] & 0x7f) as usize;
    if len == 126 {
        let mut b = [0u8; 2];
        r.read_exact(&mut b).ok()?;
        len = u16::from_be_bytes(b) as usize;
    } else if len == 127 {
        let mut b = [0u8; 8];
        r.read_exact(&mut b).ok()?;
        len = u64::from_be_bytes(b) as usize;
    }
    let mut mask = [0u8; 4];
    if masked {
        r.read_exact(&mut mask).ok()?;
    }
    let mut payload = vec![0u8; len];
    r.read_exact(&mut payload).ok()?;
    if masked {
        for (i, b) in payload.iter_mut().enumerate() {
            *b ^= mask[i & 3];
        }
    }
    Some((fin, opcode, payload))
}

/// Read one full client->server message, reassembling fragmented frames
/// (needed for large binary uploads). Control frames (ping/close) are never
/// fragmented and are returned as-is. Returns (opcode, payload) or None.
fn read_frame(r: &mut impl Read) -> Option<(u8, Vec<u8>)> {
    let (mut fin, first_op, mut payload) = read_raw_frame(r)?;
    // Control frames stand alone.
    if first_op & 0x08 != 0 {
        return Some((first_op, payload));
    }
    while !fin {
        let (f, op, data) = read_raw_frame(r)?;
        if op & 0x08 != 0 {
            // A control frame interleaved mid-message: honour close/ping now.
            return Some((op, data));
        }
        payload.extend_from_slice(&data); // op == 0 (continuation)
        fin = f;
    }
    Some((first_op, payload))
}

// --- Handshake crypto (SHA-1 + base64, both tiny and std-only) -----------

fn sha1(data: &[u8]) -> [u8; 20] {
    let mut h: [u32; 5] = [0x67452301, 0xEFCDAB89, 0x98BADCFE, 0x10325476, 0xC3D2E1F0];
    let ml = (data.len() as u64) * 8;
    let mut msg = data.to_vec();
    msg.push(0x80);
    while msg.len() % 64 != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&ml.to_be_bytes());
    for chunk in msg.chunks(64) {
        let mut w = [0u32; 80];
        for i in 0..16 {
            w[i] = u32::from_be_bytes([chunk[i * 4], chunk[i * 4 + 1], chunk[i * 4 + 2], chunk[i * 4 + 3]]);
        }
        for i in 16..80 {
            w[i] = (w[i - 3] ^ w[i - 8] ^ w[i - 14] ^ w[i - 16]).rotate_left(1);
        }
        let (mut a, mut b, mut c, mut d, mut e) = (h[0], h[1], h[2], h[3], h[4]);
        for i in 0..80 {
            let (f, k) = match i {
                0..=19 => ((b & c) | ((!b) & d), 0x5A827999u32),
                20..=39 => (b ^ c ^ d, 0x6ED9EBA1),
                40..=59 => ((b & c) | (b & d) | (c & d), 0x8F1BBCDC),
                _ => (b ^ c ^ d, 0xCA62C1D6),
            };
            let temp = a
                .rotate_left(5)
                .wrapping_add(f)
                .wrapping_add(e)
                .wrapping_add(k)
                .wrapping_add(w[i]);
            e = d;
            d = c;
            c = b.rotate_left(30);
            b = a;
            a = temp;
        }
        h[0] = h[0].wrapping_add(a);
        h[1] = h[1].wrapping_add(b);
        h[2] = h[2].wrapping_add(c);
        h[3] = h[3].wrapping_add(d);
        h[4] = h[4].wrapping_add(e);
    }
    let mut out = [0u8; 20];
    for i in 0..5 {
        out[i * 4..i * 4 + 4].copy_from_slice(&h[i].to_be_bytes());
    }
    out
}

fn base64(data: &[u8]) -> String {
    const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut s = String::new();
    for chunk in data.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = *chunk.get(1).unwrap_or(&0) as u32;
        let b2 = *chunk.get(2).unwrap_or(&0) as u32;
        let n = (b0 << 16) | (b1 << 8) | b2;
        s.push(T[(n >> 18 & 63) as usize] as char);
        s.push(T[(n >> 12 & 63) as usize] as char);
        s.push(if chunk.len() > 1 { T[(n >> 6 & 63) as usize] as char } else { '=' });
        s.push(if chunk.len() > 2 { T[(n & 63) as usize] as char } else { '=' });
    }
    s
}

// --- Server ---------------------------------------------------------------

pub fn serve(addr: &str, bc: Arc<Broadcaster>, iq: Arc<InputQueue>) -> std::io::Result<()> {
    let listener = TcpListener::bind(addr)?;
    for stream in listener.incoming() {
        let stream = match stream {
            Ok(s) => s,
            Err(_) => continue,
        };
        let bc = bc.clone();
        let iq = iq.clone();
        thread::spawn(move || {
            let _ = handle_client(stream, bc, iq);
        });
    }
    Ok(())
}

fn handle_client(stream: TcpStream, bc: Arc<Broadcaster>, iq: Arc<InputQueue>) -> std::io::Result<()> {
    stream.set_nodelay(true).ok();
    let mut reader = BufReader::new(stream.try_clone()?);

    // Read the HTTP request head.
    let mut request = String::new();
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line)? == 0 {
            return Ok(());
        }
        if line == "\r\n" || line == "\n" {
            break;
        }
        request.push_str(&line);
    }

    let is_ws = request
        .lines()
        .any(|l| l.to_ascii_lowercase().starts_with("upgrade:") && l.to_ascii_lowercase().contains("websocket"));

    if !is_ws {
        // Serve the reference frontend.
        let mut w = stream;
        let resp = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            INDEX_HTML.len()
        );
        w.write_all(resp.as_bytes())?;
        w.write_all(INDEX_HTML.as_bytes())?;
        return Ok(());
    }

    // WebSocket handshake.
    let key = request
        .lines()
        .find_map(|l| {
            let l = l.trim_end();
            let lower = l.to_ascii_lowercase();
            if lower.starts_with("sec-websocket-key:") {
                Some(l[l.find(':').unwrap() + 1..].trim().to_string())
            } else {
                None
            }
        })
        .unwrap_or_default();
    let accept = base64(&sha1(format!("{}258EAFA5-E914-47DA-95CA-C5AB0DC85B11", key).as_bytes()));
    let resp = format!(
        "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {}\r\n\r\n",
        accept
    );

    let writer = Arc::new(Mutex::new(stream));
    writer.lock().unwrap().write_all(resp.as_bytes())?;

    let alive = Arc::new(AtomicBool::new(true));

    // Reader thread: key events + control frames.
    {
        let iq = iq.clone();
        let alive = alive.clone();
        let writer = writer.clone();
        thread::spawn(move || {
            while alive.load(Ordering::Relaxed) {
                match read_frame(&mut reader) {
                    Some((OP_TEXT, payload)) => {
                        if let Ok(s) = std::str::from_utf8(&payload) {
                            if let Some(ev) = parse_input(s) {
                                iq.push(ev);
                            }
                        }
                    }
                    Some((OP_BINARY, payload)) => {
                        // Binary uploads: 1-byte tag + file bytes.
                        //   'S' = .SNA snapshot, 'Z' = .Z80 snapshot, 'T' = .TAP tape
                        match payload.first() {
                            Some(&b'S') => iq.push(Input::LoadSna(payload[1..].to_vec())),
                            Some(&b'Z') => iq.push(Input::LoadZ80(payload[1..].to_vec())),
                            Some(&b'T') => iq.push(Input::LoadTap(payload[1..].to_vec())),
                            _ => {}
                        }
                    }
                    Some((OP_PING, payload)) => {
                        let pong = build_frame(0xA, &payload);
                        let _ = writer.lock().unwrap().write_all(&pong);
                    }
                    Some((OP_CLOSE, _)) | None => {
                        alive.store(false, Ordering::Relaxed);
                        break;
                    }
                    Some((_op, _)) => {}
                }
            }
        });
    }

    // Writer loop: push frames as they are produced. The config goes out
    // first (on connect, and again whenever it is re-published).
    let mut last_gen = 0;
    let mut last_cfg = 0;
    while alive.load(Ordering::Relaxed) {
        let (gen, cfg_gen, cfg, video, audio) = bc.wait(last_gen);
        last_gen = gen;
        let mut w = writer.lock().unwrap();
        if cfg_gen != last_cfg && !cfg.is_empty() {
            last_cfg = cfg_gen;
            if w.write_all(&cfg).is_err() {
                alive.store(false, Ordering::Relaxed);
                break;
            }
        }
        // Audio first: it's tiny and latency-sensitive, so don't make it wait
        // behind the ~76 KB video frame in the socket buffer.
        if !audio.is_empty() && w.write_all(&audio).is_err() {
            alive.store(false, Ordering::Relaxed);
            break;
        }
        if !video.is_empty() && w.write_all(&video).is_err() {
            alive.store(false, Ordering::Relaxed);
            break;
        }
    }
    Ok(())
}

fn parse_input(s: &str) -> Option<Input> {
    let s = s.trim();
    if s == "R" {
        Some(Input::Reset)
    } else if s == "TAPE" {
        Some(Input::TapeToggle)
    } else if s == "M:48" {
        Some(Input::SetModel(Model::Spectrum48))
    } else if s == "M:128" {
        Some(Input::SetModel(Model::Spectrum128))
    } else if let Some(v) = s.strip_prefix("V:") {
        v.parse::<u32>().ok().map(|v| Input::SetVolume(v.min(100) as u8))
    } else if let Some(code) = s.strip_prefix("D:") {
        Some(Input::Key(code.to_string(), true))
    } else if let Some(code) = s.strip_prefix("U:") {
        Some(Input::Key(code.to_string(), false))
    } else if let Some(code) = s.strip_prefix("P:") {
        Some(Input::Tap(code.to_string()))
    } else {
        None
    }
}

/// Convenience wrappers used by the emulator thread to build WS frames.
pub fn video_frame(tagged: &[u8]) -> Vec<u8> {
    build_frame(OP_BINARY, tagged)
}
pub fn audio_frame(tagged: &[u8]) -> Vec<u8> {
    build_frame(OP_BINARY, tagged)
}
