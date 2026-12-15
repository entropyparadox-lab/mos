//! Wake-time guest clock sync over the Firecracker vsock UDS.
//! A fake guest speaks the Firecracker host-initiated handshake ("CONNECT <port>\n" -> "OK <n>\n")
//! and the mos-init control protocol (`HostCommand::TimeSync`, one JSON object per line).
use m_os_orchestrator::clock_sync::{sync_guest_clock, VSOCK_PORT_CONTROL};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixListener;

fn now_nanos() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos() as u64
}

/// Guest clock that is `lag` behind the host, like a VM restored from an old snapshot.
async fn fake_guest(listener: UnixListener, lag: Duration) -> (u64, bool) {
    let (stream, _) = listener.accept().await.unwrap();
    let mut rd = BufReader::new(stream);
    let mut line = String::new();
    rd.read_line(&mut line).await.unwrap();
    assert_eq!(line, format!("CONNECT {}\n", VSOCK_PORT_CONTROL));
    rd.get_mut().write_all(b"OK 1073741824\n").await.unwrap();
    line.clear();
    rd.read_line(&mut line).await.unwrap();
    let cmd: serde_json::Value = serde_json::from_str(&line).unwrap();
    assert_eq!(cmd["type"], "time_sync");
    let host_nanos = cmd["epoch_nanos"].as_u64().unwrap();
    let before = host_nanos - lag.as_nanos() as u64;
    let ack = serde_json::json!({"type": "time_synced", "guest_before_nanos": before, "guest_after_nanos": host_nanos});
    rd.get_mut()
        .write_all(format!("{}\n", ack).as_bytes())
        .await
        .unwrap();
    // The lease stays open until the host drops it; the guest sees EOF then.
    let mut rest = Vec::new();
    let eof = rd.read_to_end(&mut rest).await.is_ok();
    (host_nanos, eof)
}

#[tokio::test]
async fn sync_sends_host_time_and_reports_guest_skew() {
    let dir = tempfile::tempdir().unwrap();
    let uds = dir.path().join("vm.vsock");
    let listener = UnixListener::bind(&uds).unwrap();
    let guest = tokio::spawn(fake_guest(listener, Duration::from_secs(197)));

    let t0 = now_nanos();
    let lease = sync_guest_clock(&uds, VSOCK_PORT_CONTROL, Duration::from_secs(5))
        .await
        .expect("clock sync");
    let t1 = now_nanos();

    let r = &lease.report;
    assert!(
        r.host_sent_nanos >= t0 && r.host_sent_nanos <= t1,
        "host time must be taken at send"
    );
    assert!(
        (r.skew_before_secs() - 197.0).abs() < 0.001,
        "skew {}",
        r.skew_before_secs()
    );
    assert!(r.skew_after_secs().abs() < 0.001);
    assert!(r.round_trip < Duration::from_secs(1));

    drop(lease);
    let (_, eof) = tokio::time::timeout(Duration::from_secs(5), guest)
        .await
        .unwrap()
        .unwrap();
    assert!(eof, "dropping the lease must close the control connection");
}

#[tokio::test]
async fn sync_fails_within_timeout_when_guest_never_answers() {
    let dir = tempfile::tempdir().unwrap();
    let uds = dir.path().join("vm.vsock");
    let listener = UnixListener::bind(&uds).unwrap();
    // Firecracker closes the UDS connection when nothing listens on the guest port.
    tokio::spawn(async move {
        loop {
            let (mut s, _) = listener.accept().await.unwrap();
            let mut b = [0u8; 64];
            let _ = s.read(&mut b).await;
            drop(s);
        }
    });
    let t = std::time::Instant::now();
    let err = sync_guest_clock(&uds, VSOCK_PORT_CONTROL, Duration::from_millis(100)).await;
    assert!(err.is_err());
    assert!(t.elapsed() < Duration::from_secs(3));
}
