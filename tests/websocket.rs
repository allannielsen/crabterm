#[macro_use]
mod common;

use common::{
    CrabtermProcess, find_available_port, read_rw_port_file, temp_port_file, wait_for_port,
    wait_for_rw_port_file,
};
use std::io::{ErrorKind, Read, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::time::timeout;

const OP_TEXT: u8 = 0x1;
const OP_BINARY: u8 = 0x2;
const OP_CLOSE: u8 = 0x8;
const OP_PING: u8 = 0x9;
const OP_PONG: u8 = 0xA;

// The example key and accept value from RFC 6455.
const KEY: &str = "dGhlIHNhbXBsZSBub25jZQ==";
const ACCEPT: &str = "s3pPLMBiTxaQ9kYGzzhZRbK+xOo=";

fn handshake_request(key: &str) -> String {
    format!(
        "GET /term HTTP/1.1\r\nHost: localhost\r\nUpgrade: websocket\r\n\
         Connection: Upgrade\r\nSec-WebSocket-Key: {}\r\n\
         Sec-WebSocket-Version: 13\r\nOrigin: http://example.com\r\n\r\n",
        key
    )
}

/// Build a masked client frame, as a browser would send it.
fn client_frame(opcode: u8, payload: &[u8]) -> Vec<u8> {
    let mask = [0x12, 0x34, 0x56, 0x78];
    let mut f = vec![0x80 | opcode];
    if payload.len() < 126 {
        f.push(0x80 | payload.len() as u8);
    } else {
        f.push(0x80 | 126);
        f.extend_from_slice(&(payload.len() as u16).to_be_bytes());
    }
    f.extend_from_slice(&mask);
    f.extend(payload.iter().enumerate().map(|(i, b)| b ^ mask[i % 4]));
    f
}

/// Minimal blocking WebSocket client for the tests.
struct Ws {
    stream: TcpStream,
    buf: Vec<u8>,
}

impl Ws {
    fn raw(port: u16) -> Self {
        let stream = TcpStream::connect(format!("127.0.0.1:{}", port))
            .unwrap_or_else(|e| panic!("connect to {} failed: {}", port, e));
        stream
            .set_read_timeout(Some(Duration::from_millis(500)))
            .unwrap();
        Ws {
            stream,
            buf: Vec::new(),
        }
    }

    /// Connect and complete the handshake.
    fn connect(port: u16) -> Self {
        let mut ws = Self::raw(port);
        ws.stream
            .write_all(handshake_request(KEY).as_bytes())
            .unwrap();
        ws.expect_upgrade();
        ws
    }

    /// Read the HTTP response header; bytes after it stay in `buf`.
    fn read_http_response(&mut self) -> String {
        loop {
            if let Some(end) = self.buf.windows(4).position(|w| w == b"\r\n\r\n") {
                let head = String::from_utf8_lossy(&self.buf[..end]).to_string();
                self.buf.drain(..end + 4);
                return head;
            }
            self.fill().expect("reading HTTP response");
        }
    }

    fn expect_upgrade(&mut self) {
        let head = self.read_http_response();
        assert!(head.starts_with("HTTP/1.1 101"), "got: {}", head);
        assert!(
            head.contains(&format!("Sec-WebSocket-Accept: {}", ACCEPT)),
            "got: {}",
            head
        );
    }

    fn fill(&mut self) -> std::io::Result<()> {
        let mut tmp = [0u8; 4096];
        let n = self.stream.read(&mut tmp)?;
        if n == 0 {
            return Err(ErrorKind::UnexpectedEof.into());
        }
        self.buf.extend_from_slice(&tmp[..n]);
        Ok(())
    }

    fn send(&mut self, opcode: u8, payload: &[u8]) {
        self.stream
            .write_all(&client_frame(opcode, payload))
            .unwrap();
    }

    /// Read one (unmasked) server frame.
    fn read_frame(&mut self) -> std::io::Result<(u8, Vec<u8>)> {
        loop {
            if self.buf.len() >= 2 {
                assert_eq!(self.buf[1] & 0x80, 0, "server frames must not be masked");
                let (hdr, len) = match self.buf[1] & 0x7F {
                    126 if self.buf.len() >= 4 => {
                        (4, u16::from_be_bytes([self.buf[2], self.buf[3]]) as usize)
                    }
                    126 => (4, usize::MAX),
                    127 => panic!("unexpectedly large frame"),
                    n => (2, n as usize),
                };
                if len != usize::MAX && self.buf.len() >= hdr + len {
                    let opcode = self.buf[0] & 0x0F;
                    assert_ne!(self.buf[0] & 0x80, 0, "FIN expected");
                    let payload = self.buf[hdr..hdr + len].to_vec();
                    self.buf.drain(..hdr + len);
                    return Ok((opcode, payload));
                }
            }
            self.fill()?;
        }
    }

    /// Read binary frames until at least `want` bytes arrived.
    fn read_data(&mut self, want: usize) -> Vec<u8> {
        let mut data = Vec::new();
        while data.len() < want {
            let (op, payload) = self.read_frame().expect("expected a data frame");
            assert_eq!(op, OP_BINARY, "device data must be sent as binary frames");
            data.extend(payload);
        }
        data
    }

    /// True if the connection is closed (EOF or reset) with no more frames.
    fn is_closed(&mut self) -> bool {
        loop {
            match self.read_frame() {
                Ok(_) => continue, // drain e.g. a close frame
                Err(e) if e.kind() == ErrorKind::UnexpectedEof => return true,
                Err(e) if e.kind() == ErrorKind::ConnectionReset => return true,
                Err(_) => return false,
            }
        }
    }
}

struct DeviceHarness {
    _listener: TcpListener,
    device: tokio::net::TcpStream,
}

/// Listener standing in for the device, with crabterm already connected to it.
async fn start_device_crabterm(
    configure: impl FnOnce(common::CrabtermBuilder) -> common::CrabtermBuilder,
) -> (DeviceHarness, CrabtermProcess) {
    let listener = common::bind_listener().await;
    let device_port = listener.local_addr().unwrap().port();

    let crabterm =
        configure(CrabtermProcess::builder().device(&format!("127.0.0.1:{}", device_port))).spawn();

    let (device, _) = timeout(Duration::from_secs(2), listener.accept())
        .await
        .expect("Timeout waiting for crabterm to connect to device")
        .unwrap();

    (
        DeviceHarness {
            _listener: listener,
            device,
        },
        crabterm,
    )
}

async fn device_read(device: &mut tokio::net::TcpStream, want: usize) -> Vec<u8> {
    let mut data = Vec::new();
    while data.len() < want {
        let mut buf = [0u8; 256];
        let n = timeout(Duration::from_secs(2), device.read(&mut buf))
            .await
            .expect("Timeout reading from device")
            .expect("device read error");
        assert!(n > 0, "device socket closed");
        data.extend_from_slice(&buf[..n]);
    }
    data
}

async fn wait_for_port_change(path: &Path, old: u16) -> u16 {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    while tokio::time::Instant::now() < deadline {
        if let Some((_, port)) = read_rw_port_file(path)
            && port != old
        {
            return port;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    panic!("port in {} did not change from {}", path.display(), old);
}

/// Binary and text frames from the client reach the device; the device output
/// comes back as binary frames. Uses --ws-port (the alias).
#[tokio::test]
async fn test_echo_roundtrip_via_ws_port_alias() {
    let port = find_available_port().await;
    let mut crabterm = CrabtermProcess::builder()
        .echo_device()
        .ws_port(port)
        .spawn();
    assert!(wait_for_port(port, 2000).await, "WS server should start");

    let mut ws = Ws::connect(port);

    ws.send(OP_BINARY, b"hello\x00\xff");
    assert_eq!(ws.read_data(7), b"hello\x00\xff");

    // JS `ws.send("string")` produces a text frame; it is plain input too.
    ws.send(OP_TEXT, b"text");
    assert_eq!(ws.read_data(4), b"text");

    // A payload that needs the 16-bit length encoding in both directions.
    let big: Vec<u8> = (0..1000u32).map(|i| (i % 251) as u8).collect();
    ws.send(OP_BINARY, &big);
    assert_eq!(ws.read_data(big.len()), big);

    assert!(crabterm.is_running());
    crabterm.stop();
}

/// Input from RW WebSocket clients is forwarded to the device, input from RO
/// clients is discarded, and device output reaches RW WS, RO WS and plain TCP.
#[tokio::test]
async fn test_rw_ro_and_tcp_together() {
    let rw_port = find_available_port().await;
    let ro_port = find_available_port().await;
    let tcp_port = find_available_port().await;
    let (mut h, mut crabterm) =
        start_device_crabterm(|b| b.ws_rw_port(rw_port).ws_ro_port(ro_port).listen(tcp_port)).await;
    assert!(wait_for_port(rw_port, 2000).await);
    assert!(wait_for_port(ro_port, 2000).await);
    assert!(wait_for_port(tcp_port, 2000).await);

    let mut rw = Ws::connect(rw_port);
    let mut ro = Ws::connect(ro_port);
    let mut tcp = TcpStream::connect(format!("127.0.0.1:{}", tcp_port)).unwrap();
    tcp.set_read_timeout(Some(Duration::from_millis(500)))
        .unwrap();
    tokio::time::sleep(Duration::from_millis(100)).await;

    ro.send(OP_BINARY, b"IGNORE_ME");
    tokio::time::sleep(Duration::from_millis(150)).await;
    rw.send(OP_BINARY, b"FROM_WS");
    assert_eq!(device_read(&mut h.device, 7).await, b"FROM_WS");

    tcp.write_all(b"FROM_TCP").unwrap();
    assert_eq!(device_read(&mut h.device, 8).await, b"FROM_TCP");

    h.device.write_all(b"DEVICE_SAYS").await.unwrap();
    assert_eq!(rw.read_data(11), b"DEVICE_SAYS");
    assert_eq!(ro.read_data(11), b"DEVICE_SAYS");
    let mut got = [0u8; 64];
    let n = tcp.read(&mut got).unwrap();
    assert_eq!(&got[..n], b"DEVICE_SAYS", "plain TCP clients get raw bytes");

    assert!(crabterm.is_running());
    crabterm.stop();
}

#[tokio::test]
async fn test_ping_pong_and_close() {
    let port = find_available_port().await;
    let mut crabterm = CrabtermProcess::builder()
        .echo_device()
        .ws_rw_port(port)
        .spawn();
    assert!(wait_for_port(port, 2000).await);

    let mut ws = Ws::connect(port);
    ws.send(OP_PING, b"are-you-there");
    assert_eq!(
        ws.read_frame().unwrap(),
        (OP_PONG, b"are-you-there".to_vec())
    );

    // The ping must not have disturbed the data stream.
    ws.send(OP_BINARY, b"after");
    assert_eq!(ws.read_data(5), b"after");

    ws.send(OP_CLOSE, &1000u16.to_be_bytes());
    assert_eq!(
        ws.read_frame().unwrap(),
        (OP_CLOSE, 1000u16.to_be_bytes().to_vec())
    );
    assert!(
        ws.is_closed(),
        "server should close after the close handshake"
    );

    // And the server keeps serving others.
    let mut ws2 = Ws::connect(port);
    ws2.send(OP_BINARY, b"x");
    assert_eq!(ws2.read_data(1), b"x");

    assert!(crabterm.is_running());
    crabterm.stop();
}

/// The handshake and the frames may arrive in arbitrary pieces, and a client
/// may already send its first frame together with the handshake.
#[tokio::test]
async fn test_fragmented_and_pipelined_input() {
    let port = find_available_port().await;
    let mut crabterm = CrabtermProcess::builder()
        .echo_device()
        .ws_rw_port(port)
        .spawn();
    assert!(wait_for_port(port, 2000).await);

    // Handshake in small pieces, then a frame byte by byte.
    let mut ws = Ws::raw(port);
    ws.stream.set_nodelay(true).unwrap();
    for piece in handshake_request(KEY).as_bytes().chunks(7) {
        ws.stream.write_all(piece).unwrap();
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    ws.expect_upgrade();
    for b in client_frame(OP_BINARY, b"slow") {
        ws.stream.write_all(&[b]).unwrap();
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert_eq!(ws.read_data(4), b"slow");

    // Handshake and two frames in one write.
    let mut ws = Ws::raw(port);
    let mut all = handshake_request(KEY).into_bytes();
    all.extend(client_frame(OP_BINARY, b"one"));
    all.extend(client_frame(OP_BINARY, b"two"));
    ws.stream.write_all(&all).unwrap();
    ws.expect_upgrade();
    assert_eq!(ws.read_data(6), b"onetwo");

    assert!(crabterm.is_running());
    crabterm.stop();
}

#[tokio::test]
async fn test_invalid_requests_are_rejected() {
    let port = find_available_port().await;
    let mut crabterm = CrabtermProcess::builder()
        .echo_device()
        .ws_rw_port(port)
        .spawn();
    assert!(wait_for_port(port, 2000).await);

    // A plain HTTP request (e.g. someone opening the URL in a browser).
    let mut ws = Ws::raw(port);
    ws.stream
        .write_all(b"GET / HTTP/1.1\r\nHost: localhost\r\n\r\n")
        .unwrap();
    let head = ws.read_http_response();
    assert!(head.starts_with("HTTP/1.1 400"), "got: {}", head);
    assert!(ws.is_closed());

    // Garbage after a valid handshake: protocol error, connection closed.
    let mut ws = Ws::connect(port);
    ws.stream.write_all(&[0x82, 0x01, b'x']).unwrap(); // unmasked
    let (op, payload) = ws.read_frame().unwrap();
    assert_eq!(op, OP_CLOSE);
    assert_eq!(payload, 1002u16.to_be_bytes());
    assert!(ws.is_closed());

    assert!(crabterm.is_running());
    crabterm.stop();
}

/// Device output produced while the handshake is pending is not lost.
#[tokio::test]
async fn test_early_output_is_delivered_after_handshake() {
    let port = find_available_port().await;
    let (mut h, mut crabterm) = start_device_crabterm(|b| b.ws_rw_port(port)).await;
    assert!(wait_for_port(port, 2000).await);

    let mut ws = Ws::raw(port);
    tokio::time::sleep(Duration::from_millis(100)).await; // accepted, no handshake yet
    h.device.write_all(b"EARLY").await.unwrap();
    tokio::time::sleep(Duration::from_millis(100)).await;

    ws.stream
        .write_all(handshake_request(KEY).as_bytes())
        .unwrap();
    ws.expect_upgrade();
    assert_eq!(ws.read_data(5), b"EARLY");

    crabterm.stop();
}

/// SIGUSR1 rotates the WS RW port (published in --ws-rw-port-file) and drops
/// WS RW clients, together with the TCP RW port. WS RO clients are untouched.
#[tokio::test]
async fn test_force_release_rotates_ws_rw_port() {
    let ro_port = find_available_port().await;
    let rw_file: PathBuf = temp_port_file();
    let ws_file: PathBuf = temp_port_file();
    let (mut h, mut crabterm) = start_device_crabterm(|b| {
        b.rw_port(0)
            .rw_port_file(rw_file.clone())
            .ws_rw_port(0)
            .ws_rw_port_file(ws_file.clone())
            .ws_ro_port(ro_port)
    })
    .await;

    let (pid, ws_port) = wait_for_rw_port_file(&ws_file, 2000).await;
    let (_, rw_port) = wait_for_rw_port_file(&rw_file, 2000).await;
    assert_eq!(pid as i32, crabterm.pid());
    assert!(wait_for_port(ws_port, 2000).await);
    assert!(wait_for_port(ro_port, 2000).await);

    let mut rw = Ws::connect(ws_port);
    let mut ro = Ws::connect(ro_port);
    tokio::time::sleep(Duration::from_millis(100)).await;

    h.device.write_all(b"BEFORE").await.unwrap();
    assert_eq!(rw.read_data(6), b"BEFORE");
    assert_eq!(ro.read_data(6), b"BEFORE");

    crabterm.send_signal(libc::SIGUSR1);

    let new_ws_port = wait_for_port_change(&ws_file, ws_port).await;
    let new_rw_port = wait_for_port_change(&rw_file, rw_port).await;
    assert_ne!(new_ws_port, new_rw_port);

    // The old WS RW client is told it is going away, then disconnected.
    let (op, payload) = rw.read_frame().expect("close frame");
    assert_eq!(op, OP_CLOSE);
    assert_eq!(payload, 1001u16.to_be_bytes());
    assert!(rw.is_closed());

    // The RO client keeps working.
    h.device.write_all(b"AFTER").await.unwrap();
    assert_eq!(ro.read_data(5), b"AFTER");

    // The new port serves new clients.
    assert!(wait_for_port(new_ws_port, 2000).await);
    let mut rw2 = Ws::connect(new_ws_port);
    rw2.send(OP_BINARY, b"NEW");
    assert_eq!(device_read(&mut h.device, 3).await, b"NEW");

    assert!(crabterm.is_running());
    crabterm.stop();

    // Port files are removed on graceful shutdown.
    assert!(!ws_file.exists());
    assert!(!rw_file.exists());
}

#[tokio::test]
async fn test_ws_port_file_requires_ws_port() {
    let file = temp_port_file();
    let out = {
        let _no_probe = common::fork_guard();
        std::process::Command::new(env!("CARGO_BIN_EXE_crabterm"))
            .arg("echo")
            .arg("--headless")
            .arg("--ws-rw-port-file")
            .arg(&file)
            .output()
            .unwrap()
    };
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stdout).contains("--ws-rw-port-file requires"));
}

#[tokio::test]
async fn test_headless_accepts_ws_port_only() {
    let port = find_available_port().await;
    let mut crabterm = CrabtermProcess::builder()
        .echo_device()
        .ws_ro_port(port)
        .spawn();
    assert!(wait_for_port(port, 2000).await);
    assert!(crabterm.is_running());
    crabterm.stop();
}
