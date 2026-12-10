#[macro_use]
mod common;

use common::{CrabtermProcess, temp_port_file, wait_for_rw_port_file};
use std::io::{ErrorKind, Read, Write};
use std::net::TcpStream;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};
use tokio::net::{TcpListener, TcpSocket};
use tokio::time::timeout;

const TOTAL: usize = 16 * 1024 * 1024;

fn pattern(i: usize) -> u8 {
    (i % 251) as u8
}

struct Harness {
    _device_listener: TcpListener,
    sender: Option<JoinHandle<TcpStream>>,
    device: Option<TcpStream>,
    client: TcpStream,
    crabterm: CrabtermProcess,
}

impl Harness {
    async fn start(queue_limit: usize) -> Self {
        let device_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let device_port = device_listener.local_addr().unwrap().port();
        let port_file = temp_port_file();

        let crabterm = CrabtermProcess::builder()
            .device(&format!("127.0.0.1:{}", device_port))
            .rw_port(0)
            .rw_port_file(port_file.clone())
            .arg("--client-queue-limit")
            .arg(&queue_limit.to_string())
            .spawn();

        let (device, _) = timeout(Duration::from_secs(10), device_listener.accept())
            .await
            .expect("Timeout waiting for crabterm to connect to device")
            .unwrap();
        let device = device.into_std().unwrap();
        device.set_nonblocking(false).unwrap();
        let (_, port) = wait_for_rw_port_file(&port_file, 10000).await;

        let socket = TcpSocket::new_v4().unwrap();
        socket.set_recv_buffer_size(4096).unwrap();
        let client = socket
            .connect(format!("127.0.0.1:{}", port).parse().unwrap())
            .await
            .unwrap()
            .into_std()
            .unwrap();
        client.set_nonblocking(false).unwrap();
        client
            .set_read_timeout(Some(Duration::from_millis(500)))
            .unwrap();
        assert!(
            crabterm.wait_for_log(" registered", 1, 10000).await,
            "client should be registered"
        );

        Harness {
            _device_listener: device_listener,
            sender: None,
            device: Some(device),
            client,
            crabterm,
        }
    }

    fn send_all(&mut self) {
        let mut device = self.device.take().unwrap();
        self.sender = Some(std::thread::spawn(move || {
            let data: Vec<u8> = (0..TOTAL).map(pattern).collect();
            for chunk in data.chunks(64 * 1024) {
                device.write_all(chunk).unwrap();
            }
            device
        }));
    }

    fn wait_sent(&mut self) -> TcpStream {
        self.sender.take().unwrap().join().unwrap()
    }
}

/// Read until `TOTAL` bytes, EOF or an error. Returns the bytes read and
/// whether every byte matched the pattern.
fn read_all(client: &mut TcpStream) -> (usize, bool) {
    let end = Instant::now() + Duration::from_secs(30);
    let mut got = 0;
    let mut in_order = true;
    let mut buf = vec![0u8; 64 * 1024];
    while got < TOTAL && Instant::now() < end {
        match client.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                if in_order {
                    in_order = buf[..n]
                        .iter()
                        .enumerate()
                        .all(|(i, &b)| b == pattern(got + i));
                }
                got += n;
            }
            Err(e) if e.kind() == ErrorKind::WouldBlock || e.kind() == ErrorKind::TimedOut => {}
            Err(_) => break,
        }
    }
    (got, in_order)
}

/// A client that stops reading while the device produces more than the
/// kernel buffers hold stays connected and then gets everything in order.
#[tokio::test]
#[serial_test::serial]
async fn test_paused_client_gets_all_output_in_order() {
    let mut h = Harness::start(64 * 1024 * 1024).await;

    h.send_all();
    let _device = h.wait_sent();

    let (got, in_order) = read_all(&mut h.client);
    assert_eq!(got, TOTAL, "client should get all output after the pause");
    assert!(in_order, "output must arrive in order");

    assert!(h.crabterm.is_running(), "crabterm must not crash");
    h.crabterm.stop();
}

/// A client whose queued output would exceed --client-queue-limit is
/// disconnected, and the drop is logged. With a limit of 0 the client is
/// disconnected as soon as its send buffer is full.
#[tokio::test]
#[serial_test::serial]
async fn test_client_dropped_when_queue_limit_exceeded() {
    for limit in [64 * 1024, 0] {
        let mut h = Harness::start(limit).await;

        h.send_all();
        let _device = h.wait_sent();
        assert!(
            h.crabterm.wait_for_log("Client too slow", 1, 10000).await,
            "limit {}: crabterm should drop the client",
            limit
        );

        let (got, in_order) = read_all(&mut h.client);
        assert!(
            got < TOTAL,
            "limit {}: client should be disconnected, got {} bytes",
            limit,
            got
        );
        assert!(
            in_order,
            "limit {}: output before the drop must be in order",
            limit
        );

        let drops = h.crabterm.grep_log(&["Client too slow"]);
        assert_eq!(
            drops.len(),
            1,
            "limit {}: expected one logged drop, got {:?}",
            limit,
            drops
        );

        assert!(h.crabterm.is_running(), "crabterm must not crash");
        h.crabterm.stop();
    }
}
