#![cfg(unix)]

use serialport::{SerialPort, TTYPort};
use ss_core::{
    EventBus, PortIo, PortOpener, SerialConfig, SerialError, SerialEvent, SerialManager,
    SerialPortIo, SessionId,
};
use std::io::Write;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

struct Pty(Mutex<Option<TTYPort>>);

impl PortOpener for Pty {
    fn open(&self, _: &str, _: &SerialConfig) -> Result<Box<dyn PortIo>, SerialError> {
        let port = self.0.lock().unwrap().take().unwrap();
        Ok(Box::new(SerialPortIo::new(Box::new(port))))
    }
}

#[tokio::test]
#[ignore]
async fn transport_latency_pty() {
    let (mut master, mut slave) = TTYPort::pair().unwrap();
    slave.set_timeout(Duration::from_millis(30)).unwrap();
    let bus = Arc::new(EventBus::new(256));
    let mut events = bus.subscribe();
    let manager = SerialManager::new(bus, Arc::new(Pty(Mutex::new(Some(slave)))));
    let session = SessionId::next();
    manager
        .acquire("pty".into(), SerialConfig::default(), session)
        .await
        .unwrap();
    let mut samples = Vec::new();
    let result = tokio::time::timeout(Duration::from_secs(10), async {
        for i in 0..220 {
            let byte = b'a' + (i % 26) as u8;
            let start = Instant::now();
            master.write_all(&[byte]).unwrap();
            while let Ok(event) = events.recv().await {
                if let SerialEvent::DataReceived { data, .. } = event {
                    assert_eq!(data.as_slice(), &[byte]);
                    if i >= 20 {
                        samples.push(start.elapsed().as_micros());
                    }
                    break;
                }
            }
        }
    })
    .await;
    manager.release("pty", session).await.unwrap();
    result.unwrap();
    assert_eq!(samples.len(), 200);
    samples.sort_unstable();
    println!(
        "pty -> EventBus us p50={} p95={} p99={}",
        samples[99], samples[189], samples[197]
    );
}

#[tokio::test]
async fn serial_edits_reach_pty_in_order_before_close() {
    use std::io::Read;
    let (mut master, mut slave) = TTYPort::pair().unwrap();
    slave.set_timeout(Duration::from_secs(1)).unwrap();
    master.set_timeout(Duration::from_secs(2)).unwrap();
    let manager = SerialManager::new(
        Arc::new(EventBus::new(256)),
        Arc::new(Pty(Mutex::new(Some(slave)))),
    );
    let session = SessionId::next();
    manager
        .acquire("pty".into(), SerialConfig::default(), session)
        .await
        .unwrap();
    let keys = ["abc", "\x1b[D", "\x1b[C", "\x7f", "\x08", "\x1b[3~"];
    let expected = keys.concat().repeat(24).into_bytes();
    let size = expected.len();
    let read = tokio::task::spawn_blocking(move || {
        let mut actual = vec![0; size];
        master.read_exact(&mut actual).unwrap();
        (master, actual)
    });
    let mut receipts = Vec::new();
    for _ in 0..24 {
        for key in keys {
            receipts.push(
                manager
                    .enqueue_write_canonical("pty".into(), key.into())
                    .await
                    .unwrap(),
            );
        }
    }
    for receipt in receipts {
        receipt.finish().await.unwrap();
    }
    let (_master, actual) = read.await.unwrap();
    assert_eq!(actual, expected);
    manager.release("pty", session).await.unwrap();
}

#[tokio::test]
#[ignore]
async fn transport_latency_serial_edit_echo() {
    use std::io::Read;
    let (mut master, mut slave) = TTYPort::pair().unwrap();
    slave.set_timeout(Duration::from_millis(100)).unwrap();
    master.set_timeout(Duration::from_secs(3)).unwrap();
    let bus = Arc::new(EventBus::new(256));
    let mut events = bus.subscribe();
    let manager = SerialManager::new(bus, Arc::new(Pty(Mutex::new(Some(slave)))));
    let session = SessionId::next();
    manager
        .acquire("pty".into(), SerialConfig::default(), session)
        .await
        .unwrap();
    let keys = ["a", "\x1b[D", "\x1b[C", "\x7f", "\x1b[3~"];
    let peer = tokio::task::spawn_blocking(move || {
        for key in keys.into_iter().cycle().take(205) {
            let mut buf = [0; 4];
            let frame = &mut buf[..key.len()];
            master.read_exact(frame).unwrap();
            assert_eq!(frame, key.as_bytes());
            master.write_all(frame).unwrap();
        }
        master
    });
    let mut samples = Vec::new();
    let result = tokio::time::timeout(Duration::from_secs(12), async {
        for key in keys.into_iter().cycle().take(205) {
            let start = Instant::now();
            manager.write("pty".into(), key.into()).await.unwrap();
            let mut echo = Vec::new();
            while echo.len() < key.len() {
                if let SerialEvent::DataReceived { data, .. } = events.recv().await.unwrap() {
                    echo.extend_from_slice(&data);
                }
            }
            samples.push(start.elapsed().as_micros());
            assert_eq!(echo, key.as_bytes());
        }
    })
    .await;
    manager.release("pty", session).await.unwrap();
    result.unwrap();
    let _master = peer.await.unwrap();
    let first = samples[0];
    let warm = &mut samples[5..];
    warm.sort_unstable();
    println!(
        "serial edit echo us first={first} p50={} p95={} p99={}",
        warm[99], warm[189], warm[197]
    );
}
