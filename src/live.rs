//! Live in-game debugging.
//!
//! A small bridge script (`examples/live_bridge.lua`) runs on a microcontroller in the real game.
//! Every time its previous request has been answered it sends the block's composite input to
//! this server with `async.httpGet`, and writes the composite output from the reply to its own
//! output. The simulator runs the user's script against those live inputs at its normal
//! 60 ticks/s and hands back the latest outputs. So the in-game block acts as remote I/O.
//!
//! Wire format (all ASCII, no URL escaping needed):
//!
//! request path: `/sw?s=<seq>&l=<lag>[&w=<width>&h=<height>&d=<frame id>]&b=<bools>&n=<numbers>`
//! - `seq`: request counter, `lag`: round trip of the previous request in game ticks
//! - `bools`: one `0`/`1` per channel starting at channel 1, trailing zeros dropped
//! - `numbers`: comma separated, channel 1 first, `""` for 0, trailing empty fields dropped,
//!   formatted with `%.9g` (enough digits for any 32-bit float), `e+` written as `e`
//! - `width`, `height`: size in pixels of the monitor the bridge draws on, `frame id`: the frame
//!   it is showing. Only sent while the game is drawing a monitor.
//!
//! reply body: `<seq>;<mode>;<bools>;<numbers>[;<frame id>;<draw commands>]` with mode `L` (live:
//! write outputs) or `O` (observe only: the bridge leaves its outputs off). Same encodings as
//! above. The frame is only sent to a bridge that has a monitor and shows a different frame, see
//! [`frame`] for the commands.

use std::collections::VecDeque;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use crate::screen::DrawCall;
use crate::sim::{CHANNEL_COUNT, Composite};

pub mod frame;

use frame::{EncodedFrame, FrameEncoder};

pub const DEFAULT_PORT: u16 = 52700;
/// The bridge script, with `PORT = 52700` on its own line.
pub const BRIDGE_SCRIPT: &str = include_str!("../examples/live_bridge.lua");
/// The bridge counts as connected while it has been heard from within this time.
pub const CONNECTED_TIMEOUT: Duration = Duration::from_secs(1);
const MAX_REQUEST_BYTES: usize = 8192;

/// The bridge script with the given port filled in.
pub fn bridge_script(port: u16) -> String {
    BRIDGE_SCRIPT.replacen(
        &format!("PORT = {DEFAULT_PORT}"),
        &format!("PORT = {port}"),
        1,
    )
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum LiveMode {
    /// Run the script on live inputs and send its outputs back to the game.
    #[default]
    Proxy,
    /// Only receive and show the inputs; the bridge keeps its outputs off.
    Observe,
}

#[derive(Clone, Debug, PartialEq)]
pub struct BridgeRequest {
    pub seq: u64,
    /// Round trip of the previous request, in game ticks, as measured by the bridge.
    pub lag_ticks: i64,
    pub inputs: Composite,
    /// The in-game monitor, if one is being drawn.
    pub monitor: Option<BridgeMonitor>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BridgeMonitor {
    /// Size in pixels.
    pub width: u32,
    pub height: u32,
    /// The frame the bridge is showing, empty if none.
    pub frame_id: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ProtoError {
    NotBridgePath,
    BadField(&'static str),
    TooManyChannels,
}

fn encode_bools(b: &[bool; CHANNEL_COUNT]) -> String {
    let s: String = b.iter().map(|&v| if v { '1' } else { '0' }).collect();
    s.trim_end_matches('0').to_owned()
}

fn decode_bools(s: &str) -> Result<[bool; CHANNEL_COUNT], ProtoError> {
    if s.len() > CHANNEL_COUNT {
        return Err(ProtoError::TooManyChannels);
    }
    let mut out = [false; CHANNEL_COUNT];
    for (i, c) in s.bytes().enumerate() {
        out[i] = match c {
            b'1' => true,
            b'0' => false,
            _ => return Err(ProtoError::BadField("b")),
        };
    }
    Ok(out)
}

/// Shortest text that round-trips the value as a 32-bit float (composite numbers in the game
/// are believed to be 32-bit). Non-finite values are sent as 0.
fn encode_number(v: f64) -> String {
    if v == 0.0 || !v.is_finite() {
        return String::new();
    }
    let f = v as f32;
    if !f.is_finite() {
        return String::new();
    }
    // Plain notation for everyday magnitudes, exponent notation (like %g) otherwise.
    let exp = f.abs().log10().floor();
    if (-5.0..=9.0).contains(&exp) {
        format!("{f}")
    } else {
        format!("{f:e}")
    }
}

fn encode_numbers(n: &[f64; CHANNEL_COUNT]) -> String {
    let s = n
        .iter()
        .map(|&v| encode_number(v))
        .collect::<Vec<_>>()
        .join(",");
    s.trim_end_matches(',').to_owned()
}

fn decode_numbers(s: &str) -> Result<[f64; CHANNEL_COUNT], ProtoError> {
    let mut out = [0.0; CHANNEL_COUNT];
    if s.is_empty() {
        return Ok(out);
    }
    let fields: Vec<&str> = s.split(',').collect();
    if fields.len() > CHANNEL_COUNT {
        return Err(ProtoError::TooManyChannels);
    }
    for (i, f) in fields.iter().enumerate() {
        if f.is_empty() {
            continue;
        }
        let v: f64 = f.parse().map_err(|_| ProtoError::BadField("n"))?;
        // NaN/inf from the game are not useful to a script; treat them as 0.
        out[i] = if v.is_finite() { v } else { 0.0 };
    }
    Ok(out)
}

/// Build the request path the same way the bridge script does (used by tests and tools).
pub fn encode_request(seq: u64, lag_ticks: i64, inputs: &Composite) -> String {
    format!(
        "/sw?s={seq}&l={lag_ticks}&b={}&n={}",
        encode_bools(&inputs.bools),
        encode_numbers(&inputs.numbers)
    )
}

pub fn parse_request(path: &str) -> Result<BridgeRequest, ProtoError> {
    let query = path.strip_prefix("/sw?").ok_or(ProtoError::NotBridgePath)?;
    let mut req = BridgeRequest {
        seq: 0,
        lag_ticks: 0,
        inputs: Composite::default(),
        monitor: None,
    };
    let (mut width, mut height, mut frame_id) = (0, 0, String::new());
    for pair in query.split('&') {
        let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
        match k {
            "s" => req.seq = v.parse().map_err(|_| ProtoError::BadField("s"))?,
            "l" => req.lag_ticks = v.parse().map_err(|_| ProtoError::BadField("l"))?,
            "w" => width = v.parse().map_err(|_| ProtoError::BadField("w"))?,
            "h" => height = v.parse().map_err(|_| ProtoError::BadField("h"))?,
            "d" => frame_id = v.to_owned(),
            "b" => req.inputs.bools = decode_bools(v)?,
            "n" => req.inputs.numbers = decode_numbers(v)?,
            _ => {}
        }
    }
    if width > 0 && height > 0 {
        req.monitor = Some(BridgeMonitor {
            width,
            height,
            frame_id,
        });
    }
    Ok(req)
}

pub fn encode_reply(seq: u64, mode: LiveMode, outputs: &Composite) -> String {
    match mode {
        LiveMode::Proxy => format!(
            "{seq};L;{};{}",
            encode_bools(&outputs.bools),
            encode_numbers(&outputs.numbers)
        ),
        LiveMode::Observe => format!("{seq};O;;"),
    }
}

/// What to add to the reply for the monitor: nothing if there is none or its frame is current.
fn encode_frame(monitor: Option<&BridgeMonitor>, frame: &EncodedFrame) -> String {
    match monitor {
        Some(m) if m.frame_id != frame.id => format!(";{};{}", frame.id, frame.commands),
        _ => String::new(),
    }
}

/// Inverse of [`encode_reply`], mirroring what the bridge script does.
pub fn parse_reply(body: &str) -> Option<(u64, LiveMode, Composite)> {
    let mut parts = body.splitn(4, ';');
    let seq = parts.next()?.parse().ok()?;
    let mode = match parts.next()? {
        "L" => LiveMode::Proxy,
        "O" => LiveMode::Observe,
        _ => return None,
    };
    let bools = decode_bools(parts.next()?).ok()?;
    let numbers = decode_numbers(parts.next()?).ok()?;
    Some((seq, mode, Composite { numbers, bools }))
}

/// Connection statistics shown in the GUI.
#[derive(Clone, Debug, Default)]
pub struct LiveStatus {
    pub inputs: Composite,
    pub last_contact: Option<Instant>,
    /// Requests received during the last second.
    pub samples_per_sec: usize,
    pub lag_ticks: Option<i64>,
    pub seq: u64,
    pub received: u64,
    pub malformed: u64,
    pub last_malformed: Option<String>,
    /// Size in pixels of the in-game monitor, if the last request came with one.
    pub monitor: Option<(u32, u32)>,
    /// Length of the current frame's draw commands.
    pub frame_bytes: usize,
    /// The current frame was too long and has been cut off.
    pub frame_truncated: bool,
}

impl LiveStatus {
    pub fn connected(&self) -> bool {
        self.last_contact
            .is_some_and(|t| t.elapsed() < CONNECTED_TIMEOUT)
    }
}

#[derive(Default)]
struct Shared {
    status: LiveStatus,
    recent: VecDeque<Instant>,
    outputs: Composite,
    mode: LiveMode,
    encoder: FrameEncoder,
    frame: EncodedFrame,
}

/// HTTP server for the bridge. Binds to 127.0.0.1 only. Stops when dropped.
pub struct LiveServer {
    shared: Arc<Mutex<Shared>>,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
    port: u16,
}

impl LiveServer {
    /// Start listening on 127.0.0.1:`port` (0 picks a free port).
    pub fn start(port: u16, mode: LiveMode) -> std::io::Result<Self> {
        let listener = TcpListener::bind(("127.0.0.1", port))?;
        listener.set_nonblocking(true)?;
        let port = listener.local_addr()?.port();
        let shared = Arc::new(Mutex::new(Shared {
            mode,
            ..Default::default()
        }));
        let stop = Arc::new(AtomicBool::new(false));
        let (s, st) = (shared.clone(), stop.clone());
        let thread = std::thread::Builder::new()
            .name("live-server".into())
            .spawn(move || serve(listener, s, st))?;
        Ok(Self {
            shared,
            stop,
            thread: Some(thread),
            port,
        })
    }

    pub fn port(&self) -> u16 {
        self.port
    }

    pub fn status(&self) -> LiveStatus {
        let mut sh = self.shared.lock().unwrap();
        prune(&mut sh.recent);
        sh.status.samples_per_sec = sh.recent.len();
        sh.status.clone()
    }

    pub fn set_outputs(&self, outputs: &Composite) {
        self.shared.lock().unwrap().outputs = outputs.clone();
    }

    /// Set what the in-game monitor should show. An empty frame blanks it.
    pub fn set_frame(&self, frame: &[DrawCall]) {
        let mut sh = self.shared.lock().unwrap();
        let encoded = sh.encoder.encode(frame);
        sh.status.frame_bytes = encoded.commands.len();
        sh.status.frame_truncated = encoded.truncated;
        sh.frame = encoded;
    }

    pub fn set_mode(&self, mode: LiveMode) {
        self.shared.lock().unwrap().mode = mode;
    }
}

impl Drop for LiveServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

fn prune(recent: &mut VecDeque<Instant>) {
    while recent
        .front()
        .is_some_and(|t| t.elapsed() > Duration::from_secs(1))
    {
        recent.pop_front();
    }
}

fn serve(listener: TcpListener, shared: Arc<Mutex<Shared>>, stop: Arc<AtomicBool>) {
    while !stop.load(Ordering::Relaxed) {
        match listener.accept() {
            Ok((stream, _)) => handle(stream, &shared),
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                std::thread::sleep(Duration::from_millis(1))
            }
            Err(_) => std::thread::sleep(Duration::from_millis(10)),
        }
    }
}

/// Read the request head (up to the blank line, capped at MAX_REQUEST_BYTES).
fn read_head(stream: &mut TcpStream) -> Option<String> {
    let mut buf = Vec::new();
    let mut chunk = [0u8; 1024];
    while !buf.windows(4).any(|w| w == b"\r\n\r\n") && !buf.windows(2).any(|w| w == b"\n\n") {
        let n = stream.read(&mut chunk).ok()?;
        if n == 0 {
            break;
        }
        buf.extend_from_slice(&chunk[..n]);
        if buf.len() > MAX_REQUEST_BYTES {
            return None;
        }
    }
    String::from_utf8(buf).ok()
}

fn respond(stream: &mut TcpStream, status: &str, body: &str) {
    let msg = format!(
        "HTTP/1.1 {status}\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    let _ = stream.write_all(msg.as_bytes());
    let _ = stream.flush();
}

fn handle(mut stream: TcpStream, shared: &Mutex<Shared>) {
    let _ = stream.set_nonblocking(false);
    let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(2)));
    let head = read_head(&mut stream);
    let path = head.as_deref().and_then(|h| {
        let line = h.lines().next()?;
        let mut parts = line.split_whitespace();
        (parts.next()? == "GET").then_some(())?;
        parts.next().map(str::to_owned)
    });
    let parsed = match &path {
        Some(p) => parse_request(p).map_err(|e| format!("{e:?} in {p}")),
        None => Err("unreadable request".to_owned()),
    };
    let mut sh = shared.lock().unwrap();
    match parsed {
        Ok(req) => {
            let now = Instant::now();
            sh.recent.push_back(now);
            prune(&mut sh.recent);
            let st = &mut sh.status;
            st.inputs = req.inputs;
            st.last_contact = Some(now);
            st.lag_ticks = Some(req.lag_ticks);
            st.seq = req.seq;
            st.received += 1;
            st.monitor = req.monitor.as_ref().map(|m| (m.width, m.height));
            let mut body = encode_reply(req.seq, sh.mode, &sh.outputs);
            body += &match sh.mode {
                LiveMode::Proxy => encode_frame(req.monitor.as_ref(), &sh.frame),
                // The bridge draws nothing in this mode, like its other outputs.
                LiveMode::Observe => encode_frame(req.monitor.as_ref(), &EncodedFrame::default()),
            };
            drop(sh);
            respond(&mut stream, "200 OK", &body);
        }
        Err(e) => {
            sh.status.malformed += 1;
            let mut e = e;
            e.truncate(200);
            sh.status.last_malformed = Some(e);
            drop(sh);
            respond(&mut stream, "400 Bad Request", "bad request");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> Composite {
        let mut c = Composite::default();
        c.numbers[0] = 21.0;
        c.numbers[2] = -0.123_456_7;
        c.numbers[9] = 1.0e20;
        c.numbers[31] = 3.5;
        c.bools[1] = true;
        c.bools[31] = true;
        c
    }

    fn as_f32(c: &Composite) -> Vec<f32> {
        c.numbers.iter().map(|&v| v as f32).collect()
    }

    #[test]
    fn request_round_trip() {
        let c = sample();
        let path = encode_request(7, 3, &c);
        assert!(!path.contains('+'));
        let r = parse_request(&path).unwrap();
        assert_eq!((r.seq, r.lag_ticks), (7, 3));
        assert_eq!(r.inputs.bools, c.bools);
        assert_eq!(as_f32(&r.inputs), as_f32(&c));
    }

    #[test]
    fn reply_round_trip() {
        let c = sample();
        let body = encode_reply(9, LiveMode::Proxy, &c);
        let (seq, mode, back) = parse_reply(&body).unwrap();
        assert_eq!((seq, mode), (9, LiveMode::Proxy));
        assert_eq!(back.bools, c.bools);
        assert_eq!(as_f32(&back), as_f32(&c));
        assert_eq!(
            parse_reply(&encode_reply(1, LiveMode::Observe, &c))
                .unwrap()
                .2,
            Composite::default()
        );
    }

    #[test]
    fn compact_encoding() {
        assert_eq!(
            encode_request(1, 0, &Composite::default()),
            "/sw?s=1&l=0&b=&n="
        );
        let mut c = Composite::default();
        c.numbers[1] = 0.5;
        c.bools[2] = true;
        assert_eq!(encode_request(2, 1, &c), "/sw?s=2&l=1&b=001&n=,0.5");
        // Worst case stays well under 1000 characters.
        let mut worst = Composite::default();
        worst.numbers = [-1.234_567_9e-30; 32];
        worst.bools = [true; 32];
        assert!(encode_request(u32::MAX as u64, 9999, &worst).len() < 1000);
    }

    #[test]
    fn lua_style_numbers_parse() {
        // What Lua's %.9g produces, after the bridge rewrites e+ to e.
        let r = parse_request("/sw?s=1&l=0&n=0.100000001,1e20,-2.5e-07,nan,-nan,inf,-inf").unwrap();
        assert_eq!(r.inputs.numbers[0] as f32, 0.1f32);
        assert_eq!(r.inputs.numbers[1], 1e20);
        assert_eq!(r.inputs.numbers[2], -2.5e-7);
        assert!(r.inputs.numbers[3..7].iter().all(|v| *v == 0.0));
    }

    #[test]
    fn frames_are_only_sent_when_needed() {
        let r = parse_request("/sw?s=1&l=0&w=96&h=64&d=abc&b=&n=").unwrap();
        let m = r.monitor.unwrap();
        assert_eq!((m.width, m.height, m.frame_id.as_str()), (96, 64, "abc"));
        let mut frame = EncodedFrame {
            id: "12".into(),
            commands: "C".into(),
            truncated: false,
        };
        assert_eq!(encode_frame(Some(&m), &frame), ";12;C");
        frame.id = "abc".into();
        assert_eq!(encode_frame(Some(&m), &frame), "");
        // Bridges without a monitor (or from before mirroring) get the short reply.
        assert_eq!(parse_request("/sw?s=1&l=0&b=&n=").unwrap().monitor, None);
        assert_eq!(encode_frame(None, &frame), "");
    }

    #[test]
    fn malformed_requests_are_rejected() {
        for bad in [
            "/other",
            "/sw?s=x",
            "/sw?b=2",
            "/sw?b=111111111111111111111111111111111",
            "/sw?n=1,2,3,4,5,6,7,8,9,10,11,12,13,14,15,16,17,18,19,20,21,22,23,24,25,26,27,28,29,30,31,32,33",
            "/sw?n=abc",
            "/sw?l=1.5",
            "/sw?w=-1&h=32",
        ] {
            assert!(parse_request(bad).is_err(), "{bad}");
        }
        assert!(parse_request("/sw?").is_ok());
        assert!(parse_reply("connect(): Connection refused").is_none());
        assert!(parse_reply("1;X;;").is_none());
    }

    #[test]
    fn bridge_script_port_substitution() {
        let s = bridge_script(1234);
        assert!(s.contains("PORT = 1234"));
        assert!(!s.contains(&format!("PORT = {DEFAULT_PORT}")));
        assert!(
            BRIDGE_SCRIPT.chars().count() < crate::sim::CHAR_LIMIT,
            "bridge must fit in a Lua block"
        );
    }
}
