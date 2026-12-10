#[macro_use]
mod common;

use common::{CrabtermProcess, temp_port_file, wait_for_rw_port_file};
use std::io::{Read, Write};
use std::net::TcpStream;
use std::time::{Duration, Instant};
use tokio::net::TcpListener;
use tokio::time::timeout;

struct Harness {
    _device_listener: TcpListener,
    device: TcpStream,
    client: TcpStream,
    crabterm: CrabtermProcess,
}

impl Harness {
    async fn start(flush_interval_ms: u64) -> Self {
        let device_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let device_port = device_listener.local_addr().unwrap().port();
        let port_file = temp_port_file();

        let crabterm = CrabtermProcess::builder()
            .device(&format!("127.0.0.1:{}", device_port))
            .rw_port(0)
            .rw_port_file(port_file.clone())
            .arg("--flush-interval")
            .arg(&flush_interval_ms.to_string())
            .spawn();

        let (device, _) = timeout(Duration::from_secs(10), device_listener.accept())
            .await
            .expect("Timeout waiting for crabterm to connect to device")
            .unwrap();
        let device = device.into_std().unwrap();
        device.set_nonblocking(false).unwrap();
        device.set_nodelay(true).unwrap();
        let (_, port) = wait_for_rw_port_file(&port_file, 10000).await;

        let client = TcpStream::connect(format!("127.0.0.1:{}", port)).unwrap();
        client
            .set_read_timeout(Some(Duration::from_millis(50)))
            .unwrap();
        assert!(
            crabterm.wait_for_log(" registered", 1, 10000).await,
            "client should be registered"
        );

        Harness {
            _device_listener: device_listener,
            device,
            client,
            crabterm,
        }
    }
}

fn read_until(client: &mut TcpStream, len: usize, deadline: Duration) -> (Vec<u8>, usize) {
    let end = Instant::now() + deadline;
    let mut data = Vec::new();
    let mut reads = 0;
    let mut buf = [0u8; 4096];
    while data.len() < len && Instant::now() < end {
        match client.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                data.extend_from_slice(&buf[..n]);
                reads += 1;
            }
            Err(_) => {}
        }
    }
    (data, reads)
}

/// One-byte device reads reach the client in a few larger writes, in order.
#[tokio::test]
async fn test_single_byte_device_output_is_coalesced() {
    let Harness {
        mut device,
        mut client,
        mut crabterm,
        ..
    } = Harness::start(10).await;

    let expected: Vec<u8> = (0..400u32).map(|i| b'a' + (i % 26) as u8).collect();
    let feed = expected.clone();
    let sender = std::thread::spawn(move || {
        let start = Instant::now();
        for b in feed {
            device.write_all(&[b]).unwrap();
            std::thread::sleep(Duration::from_micros(250));
        }
        (device, start.elapsed())
    });

    let (data, reads) = read_until(&mut client, expected.len(), Duration::from_secs(5));
    let (_device, feed_time) = sender.join().unwrap();

    assert_eq!(data, expected, "client must get every byte in order");
    let flushes = feed_time.as_millis() as usize / 10 + 1;
    let limit = (2 * flushes + 10).min(data.len() / 2);
    tprintln!(
        "{} bytes in {} reads over {:?} (limit {})",
        data.len(),
        reads,
        feed_time,
        limit
    );
    assert!(
        reads <= limit,
        "expected at most {} reads (two per 10 ms flush), got {} for {} bytes",
        limit,
        reads,
        data.len()
    );

    assert!(crabterm.is_running());
    crabterm.stop();
}

/// After an idle period the first byte is written right away; bytes that
/// follow within the flush interval wait for it.
#[tokio::test]
async fn test_first_byte_after_idle_is_not_delayed() {
    let Harness {
        mut device,
        mut client,
        mut crabterm,
        ..
    } = Harness::start(1000).await;

    let t0 = Instant::now();
    device.write_all(b"A").unwrap();
    let (first, _) = read_until(&mut client, 1, Duration::from_secs(3));
    let first_at = t0.elapsed();
    assert_eq!(first, b"A");
    assert!(
        first_at < Duration::from_millis(500),
        "isolated byte took {:?}",
        first_at
    );

    let t1 = Instant::now();
    device.write_all(b"B").unwrap();
    let (second, _) = read_until(&mut client, 1, Duration::from_secs(3));
    let second_at = t1.elapsed();
    assert_eq!(second, b"B");
    assert!(
        second_at >= Duration::from_millis(500),
        "byte within the flush interval arrived after {:?}",
        second_at
    );

    assert!(crabterm.is_running());
    crabterm.stop();
}
