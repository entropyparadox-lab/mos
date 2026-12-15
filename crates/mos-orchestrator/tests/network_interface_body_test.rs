//! Firecracker's PUT /network-interfaces accepts `rx_rate_limiter` / `tx_rate_limiter` only;
//! an unknown `rate_limiter` field makes it answer 400 and the VM never boots with a TAP device.
use m_os_orchestrator::{FirecrackerClient, RateLimiterConfig};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::UnixListener;

#[tokio::test]
async fn network_interface_uses_rx_and_tx_rate_limiters() {
    let dir = tempfile::tempdir().unwrap();
    let sock = dir.path().join("api.sock");
    let listener = UnixListener::bind(&sock).unwrap();
    let server = tokio::spawn(async move {
        let (mut s, _) = listener.accept().await.unwrap();
        let mut buf = Vec::new();
        let mut chunk = [0u8; 4096];
        // Read headers + body (Content-Length) of one request.
        loop {
            let n = s.read(&mut chunk).await.unwrap();
            buf.extend_from_slice(&chunk[..n]);
            let text = String::from_utf8_lossy(&buf).to_string();
            if let Some(i) = text.find("\r\n\r\n") {
                let len: usize = text
                    .lines()
                    .find_map(|l| {
                        l.to_ascii_lowercase()
                            .strip_prefix("content-length:")
                            .map(|v| v.trim().parse().unwrap())
                    })
                    .unwrap_or(0);
                if buf.len() >= i + 4 + len {
                    s.write_all(b"HTTP/1.1 204 No Content\r\nContent-Length: 0\r\n\r\n")
                        .await
                        .unwrap();
                    return String::from_utf8_lossy(&buf[i + 4..i + 4 + len]).to_string();
                }
            }
        }
    });

    let client = FirecrackerClient::new(sock);
    client
        .set_network_interface(
            "eth0",
            "kxtap0",
            "AA:FC:00:00:00:02",
            Some(&RateLimiterConfig::network_default()),
        )
        .await
        .expect("PUT /network-interfaces");
    let body: serde_json::Value = serde_json::from_str(&server.await.unwrap()).unwrap();
    assert!(body.get("rate_limiter").is_none(), "body: {body}");
    assert!(body.get("rx_rate_limiter").is_some(), "body: {body}");
    assert!(body.get("tx_rate_limiter").is_some(), "body: {body}");
    assert_eq!(body["host_dev_name"], "kxtap0");
}
