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

fn feed_one_byte_at_a_time(device: &mut impl Write, data: &[u8]) {
    for &b in data {
        device.write_all(&[b]).unwrap();
        std::thread::sleep(Duration::from_micros(250));
    }
}

/// A serial device (a pty in place of the UART) fed one byte at a time, so
/// that device reads are paused and resumed between flushes, delivers every
/// byte in order.
#[tokio::test]
async fn test_serial_device_paused_reads_deliver_everything() {
    let mut master: libc::c_int = 0;
    let mut slave: libc::c_int = 0;
    let rc = unsafe {
        libc::openpty(
            &mut master,
            &mut slave,
            std::ptr::null_mut(),
            std::ptr::null(),
            std::ptr::null(),
        )
    };
    assert_eq!(rc, 0, "openpty failed");
    let mut name = [0 as libc::c_char; 128];
    let rc = unsafe { libc::ttyname_r(slave, name.as_mut_ptr(), name.len()) };
    assert_eq!(rc, 0, "ttyname_r failed");
    let slave_path = unsafe { std::ffi::CStr::from_ptr(name.as_ptr()) }
        .to_str()
        .unwrap()
        .to_string();
    let mut device = unsafe { <std::fs::File as std::os::fd::FromRawFd>::from_raw_fd(master) };

    let port_file = temp_port_file();
    let mut crabterm = CrabtermProcess::builder()
        .device(&slave_path)
        .rw_port(0)
        .rw_port_file(port_file.clone())
        .spawn();
    let (_, port) = wait_for_rw_port_file(&port_file, 10000).await;
    let mut client = TcpStream::connect(format!("127.0.0.1:{}", port)).unwrap();
    client
        .set_read_timeout(Some(Duration::from_millis(50)))
        .unwrap();
    assert!(
        crabterm.wait_for_log(" registered", 1, 10000).await,
        "client should be registered"
    );

    // Bytes the serial device delivers right after it is opened are
    // discarded, so repeat a sync byte until one reaches the client.
    let end = Instant::now() + Duration::from_secs(10);
    let mut synced = false;
    while !synced && Instant::now() < end {
        device.write_all(b"S").unwrap();
        let (got, _) = read_until(&mut client, 1, Duration::from_millis(50));
        synced = got.contains(&b'S');
    }
    assert!(synced, "sync byte should reach the client");

    let expected: Vec<u8> = (0..400u32).map(|i| b'a' + (i % 26) as u8).collect();
    feed_one_byte_at_a_time(&mut device, &expected);
    let end = Instant::now() + Duration::from_secs(5);
    let mut data = Vec::new();
    while data.len() < expected.len() && Instant::now() < end {
        let (got, _) = read_until(&mut client, 1, Duration::from_millis(50));
        data.extend(got);
        while data.first() == Some(&b'S') {
            data.remove(0);
        }
    }

    assert_eq!(data, expected, "client must get every byte in order");

    assert!(crabterm.is_running());
    crabterm.stop();
    unsafe { libc::close(slave) };
}
