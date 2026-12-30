//! Live debugging end to end: the bridge script runs inside a simulator (standing in for the
//! game) and talks to the live server over real HTTP, while a second simulator runs the user's
//! script on the live inputs.

use std::io::{Read, Write};
use std::net::TcpStream;
use std::time::{Duration, Instant};

use stormworks_lua_simulator_rs::live::{LiveMode, LiveServer, bridge_script};
use stormworks_lua_simulator_rs::screen::{DrawCall, Shape};
use stormworks_lua_simulator_rs::sim::{Config, LogLevel, Simulator};

const USER_SCRIPT: &str = r#"
function onTick()
    output.setNumber(1, input.getNumber(1) * 2)
    output.setNumber(32, input.getNumber(3))
    output.setBool(5, input.getBool(2))
end
"#;

fn game_side(port: u16) -> Simulator {
    let mut game = Simulator::new(Config {
        allow_http: true,
        ..Config::default()
    })
    .unwrap();
    game.load(&bridge_script(port), "live_bridge.lua").unwrap();
    game.with_inputs(|i| {
        i.numbers[0] = 21.0;
        i.numbers[2] = -0.1234567;
        i.bools[1] = true;
    });
    game
}

/// One step of both worlds. Returns once `done` holds or after 10 s.
fn run_until(
    game: &mut Simulator,
    user: &mut Simulator,
    server: &LiveServer,
    mut done: impl FnMut(&Simulator, &LiveServer) -> bool,
) -> bool {
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline {
        game.tick().unwrap();
        let status = server.status();
        if status.connected() {
            user.set_inputs(&status.inputs);
        }
        user.tick().unwrap();
        server.set_outputs(&user.outputs());
        if done(game, server) {
            return true;
        }
        std::thread::sleep(Duration::from_millis(2));
    }
    false
}

#[test]
fn bridge_proxies_io_through_simulator() {
    let server = LiveServer::start(0, LiveMode::Proxy).unwrap();
    let mut game = game_side(server.port());
    let mut user = Simulator::new(Config::default()).unwrap();
    user.load(USER_SCRIPT, "user.lua").unwrap();

    let ok = run_until(&mut game, &mut user, &server, |g, _| {
        let o = g.outputs();
        o.numbers[0] == 42.0 && o.bools[4] && (o.numbers[31] as f32) == -0.1234567f32
    });
    let log: Vec<_> = game
        .take_log()
        .into_iter()
        .filter(|l| l.level != LogLevel::Script)
        .collect();
    assert!(
        ok,
        "bridge outputs never matched: {:?} log {log:?}",
        game.outputs()
    );
    assert!(log.is_empty(), "bridge produced warnings: {log:?}");

    let st = server.status();
    assert!(st.connected());
    assert!(st.received >= 2 && st.malformed == 0, "{st:?}");
    assert_eq!(st.inputs.numbers[0], 21.0);
    // Only one request is ever in flight, so nothing piles up in the game's HTTP queue.
    assert_eq!(game.pending_http(), 0);
    // The bridge reports its measured round trip from the second request on.
    assert!(
        run_until(&mut game, &mut user, &server, |_, s| s
            .status()
            .lag_ticks
            .unwrap_or(0)
            > 0),
        "lag never reported"
    );
}

#[test]
fn observe_mode_sends_no_outputs() {
    let server = LiveServer::start(0, LiveMode::Observe).unwrap();
    let mut game = game_side(server.port());
    let mut user = Simulator::new(Config::default()).unwrap();
    user.load(USER_SCRIPT, "user.lua").unwrap();
    let ok = run_until(&mut game, &mut user, &server, |_, s| {
        s.status().received >= 5
    });
    assert!(ok);
    assert_eq!(server.status().inputs.numbers[0], 21.0);
    let o = game.outputs();
    assert!(o.numbers.iter().all(|v| *v == 0.0) && o.bools.iter().all(|b| !b));
}

#[test]
fn bridge_backs_off_without_server() {
    // Nothing listens on this port: the bridge gets "connect(): Connection refused" and must
    // wait about a second before retrying instead of sending every tick.
    let port = {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        l.local_addr().unwrap().port()
    };
    let mut game = game_side(port);
    for _ in 0..40 {
        game.tick().unwrap();
        std::thread::sleep(Duration::from_millis(5));
    }
    // The bridge's request counter is a global.
    assert_eq!(
        game.global_number("seq"),
        Some(1.0),
        "bridge should not retry within a second"
    );
}

fn raw(port: u16, data: &[u8]) -> String {
    let mut s = TcpStream::connect(("127.0.0.1", port)).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
    let _ = s.write_all(data);
    let _ = s.shutdown(std::net::Shutdown::Write);
    let mut out = String::new();
    let _ = s.read_to_string(&mut out);
    out
}

#[test]
fn malformed_requests_do_not_break_the_server() {
    let server = LiveServer::start(0, LiveMode::Proxy).unwrap();
    let p = server.port();
    let huge = format!("GET /sw?n={} HTTP/1.0\r\n\r\n", "1".repeat(20000));
    let cases: Vec<&[u8]> = vec![
        b"GET /sw?b=2 HTTP/1.0\r\n\r\n",
        b"GET /nope HTTP/1.0\r\n\r\n",
        b"POST /sw?s=1 HTTP/1.0\r\n\r\n",
        b"GARBAGE\r\n\r\n",
        b"\xff\xfe\x00\x01\r\n\r\n",
        b"",
        huge.as_bytes(),
    ];
    for c in &cases {
        let reply = raw(p, c);
        assert!(!reply.contains("200 OK"), "{reply}");
    }
    // Still serving.
    let ok = raw(p, b"GET /sw?s=5&l=2&b=1&n=3.5 HTTP/1.0\r\n\r\n");
    assert!(ok.starts_with("HTTP/1.1 200 OK"), "{ok}");
    assert!(ok.ends_with("5;L;;"), "{ok}");
    let st = server.status();
    assert_eq!(st.received, 1);
    assert!(st.malformed >= 5, "{st:?}");
    assert_eq!(st.inputs.numbers[0], 3.5);
    assert!(st.inputs.bools[0]);
    assert_eq!(st.lag_ticks, Some(2));
}

#[test]
fn server_binds_localhost_only() {
    let server = LiveServer::start(0, LiveMode::Proxy).unwrap();
    // Connecting via a non-loopback address must fail (if the machine has one).
    if let Ok(addrs) = std::net::UdpSocket::bind("0.0.0.0:0").and_then(|s| {
        s.connect("192.0.2.1:9")?;
        s.local_addr()
    }) {
        let ip = addrs.ip();
        if !ip.is_loopback() && !ip.is_unspecified() {
            assert!(
                TcpStream::connect_timeout(&(ip, server.port()).into(), Duration::from_millis(500))
                    .is_err()
            );
        }
    }
}

const DRAWING_SCRIPT: &str = r#"
n = 0
function onTick() n = input.getNumber(1) end
function onDraw()
    local w, h = screen.getWidth(), screen.getHeight()
    screen.setMapColorOcean(10, 20, 30)
    screen.drawMap(1234.5, -987.25, 2.5)
    screen.setColor(20, 30, 40, 128)
    screen.drawClear()
    screen.drawRect(1, 2, w - 3, h - 4)
    screen.setColor(255, 0, 0)
    screen.drawRectF(0.5, 1.25, 3, 4)
    screen.drawLine(0, 0, w, h)
    screen.drawCircle(16, 16, 5)
    screen.drawCircleF(16, 16, 3)
    screen.drawTriangle(1, 2, 3, 4, 5, 6)
    screen.drawTriangleF(-1, -2, 3, 4, 5, 6)
    screen.drawText(1, 1, "100%, a|b; 'q'\n\195\169")
    screen.drawText(1, 9, 42)
    screen.drawText(1, 9, "")
    screen.drawTextBox(0, 0, w, h, "1e5", 0, 1)
    screen.drawText(2, 20, string.format("%d", n))
end
"#;

/// Like `run_until`, with a 96x64 monitor on the game side and the GUI's drawing in between.
fn run_with_monitor(
    game: &mut Simulator,
    user: &mut Simulator,
    server: &LiveServer,
    done: impl Fn(&[DrawCall], &[DrawCall]) -> bool,
) -> bool {
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline {
        game.tick().unwrap();
        let shown = game.draw(96, 64).unwrap();
        let status = server.status();
        user.set_inputs(&status.inputs);
        user.tick().unwrap();
        let (w, h) = status.monitor.unwrap_or((32, 32));
        let wanted = user.draw(w, h).unwrap();
        server.set_frame(&wanted);
        if done(&shown, &wanted) {
            return true;
        }
        std::thread::sleep(Duration::from_millis(2));
    }
    false
}

#[test]
fn monitor_is_mirrored() {
    let server = LiveServer::start(0, LiveMode::Proxy).unwrap();
    let mut game = game_side(server.port());
    let mut user = Simulator::new(Config::default()).unwrap();
    user.load(DRAWING_SCRIPT, "draw.lua").unwrap();

    // Exactly the same draw calls, made for the in-game monitor's size.
    let same = |shown: &[DrawCall], wanted: &[DrawCall]| shown.len() == 14 && shown == wanted;
    let ok = run_with_monitor(&mut game, &mut user, &server, same);
    assert!(
        ok,
        "shown: {:#?}\nlog: {:?}",
        game.draw(96, 64),
        game.take_log()
    );
    assert_eq!(server.status().monitor, Some((96, 64)));

    // A change in the game's inputs shows up on its monitor.
    game.with_inputs(|i| i.numbers[0] = 77.0);
    let has_77 = |shown: &[DrawCall], _: &[DrawCall]| matches!(shown.last().map(|c| &c.shape), Some(Shape::Text { text, .. }) if text == "77");
    assert!(run_with_monitor(&mut game, &mut user, &server, has_77));
    assert!(game.take_log().is_empty());

    // Observe mode blanks the monitor, and so does losing the simulator.
    let blank = |shown: &[DrawCall], _: &[DrawCall]| shown.is_empty();
    server.set_mode(LiveMode::Observe);
    assert!(run_with_monitor(&mut game, &mut user, &server, blank));
    server.set_mode(LiveMode::Proxy);
    assert!(run_with_monitor(&mut game, &mut user, &server, same));
    drop(server);
    let deadline = Instant::now() + Duration::from_secs(10);
    while !game.draw(96, 64).unwrap().is_empty() {
        assert!(Instant::now() < deadline, "monitor still on");
        game.tick().unwrap();
        std::thread::sleep(Duration::from_millis(2));
    }
}

#[test]
fn no_frames_without_a_monitor() {
    let server = LiveServer::start(0, LiveMode::Proxy).unwrap();
    let mut user = Simulator::new(Config::default()).unwrap();
    user.load(DRAWING_SCRIPT, "draw.lua").unwrap();
    server.set_frame(&user.draw(96, 64).unwrap());
    let get = |query: &str| {
        raw(
            server.port(),
            format!("GET /sw?{query} HTTP/1.0\r\n\r\n").as_bytes(),
        )
    };
    assert!(get("s=1&l=0&b=&n=").ends_with("\r\n\r\n1;L;;"));
    let with = get("s=2&l=0&w=96&h=64&d=&b=&n=");
    let frame = with.split("2;L;;;").nth(1).expect("a frame");
    let (id, commands) = frame.split_once(';').unwrap();
    assert!(commands.contains("|L0,0,96,64|"), "{commands}");
    // Already showing it: not sent again.
    assert!(get(&format!("s=3&l=0&w=96&h=64&d={id}&b=&n=")).ends_with("3;L;;"));
}
