//! Guest wall-clock sync right after a snapshot restore.
//!
//! Firecracker restores the guest wall clock at the moment the snapshot was taken, so a VM
//! that slept for minutes wakes up minutes in the past (measured: 197 s behind after 170 s of
//! sleep). Expired cookies keep being sent, TOTP and signed requests drift. The host therefore
//! pushes its `CLOCK_REALTIME` over vsock as `HostCommand::TimeSync` (mos-init protocol) and the
//! guest steps its clock before it serves any request.
//!
//! The control connection stays open as a lease: guests may keep their request gate closed while
//! no lease is alive, which also closes the gate on the vsock transport reset of the next restore.
use anyhow::{anyhow, bail, Context, Result};
use serde::{Deserialize, Serialize};
use std::path::Path;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixStream;

/// Same port as `mos_init::vsock_ipc::VSOCK_PORT_CONTROL`.
pub const VSOCK_PORT_CONTROL: u32 = 54;

#[derive(Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum HostCommand {
    TimeSync { epoch_nanos: u64 },
}

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum GuestReply {
    TimeSynced {
        guest_before_nanos: u64,
        guest_after_nanos: u64,
    },
}

#[derive(Debug, Clone)]
pub struct ClockSyncReport {
    /// Host `CLOCK_REALTIME` sent to the guest.
    pub host_sent_nanos: u64,
    /// Guest clock just before it stepped.
    pub guest_before_nanos: u64,
    /// Guest clock just after it stepped.
    pub guest_after_nanos: u64,
    pub round_trip: Duration,
}

impl ClockSyncReport {
    /// How far the guest was behind the host before the step (positive = guest late).
    pub fn skew_before_secs(&self) -> f64 {
        (self.host_sent_nanos as f64 - self.guest_before_nanos as f64) / 1e9
    }

    /// Remaining difference right after the step.
    pub fn skew_after_secs(&self) -> f64 {
        (self.host_sent_nanos as f64 - self.guest_after_nanos as f64) / 1e9
    }
}

/// Open control connection to the guest. Dropping it ends the lease.
pub struct GuestClockLease {
    stream: BufReader<UnixStream>,
    pub report: ClockSyncReport,
}

impl GuestClockLease {
    /// Step the guest clock again on the same lease (drift while awake).
    pub async fn resync(&mut self) -> Result<ClockSyncReport> {
        let report = exchange(&mut self.stream).await?;
        self.report = report.clone();
        Ok(report)
    }
}

fn now_nanos() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos() as u64
}

async fn exchange(stream: &mut BufReader<UnixStream>) -> Result<ClockSyncReport> {
    let start = Instant::now();
    let host_sent_nanos = now_nanos();
    let mut cmd = serde_json::to_string(&HostCommand::TimeSync {
        epoch_nanos: host_sent_nanos,
    })?;
    cmd.push('\n');
    stream.get_mut().write_all(cmd.as_bytes()).await?;
    let mut line = String::new();
    if stream.read_line(&mut line).await? == 0 {
        bail!("guest closed the control connection before acking time_sync");
    }
    let GuestReply::TimeSynced {
        guest_before_nanos,
        guest_after_nanos,
    } = serde_json::from_str(line.trim_end()).context("bad time_sync ack")?;
    Ok(ClockSyncReport {
        host_sent_nanos,
        guest_before_nanos,
        guest_after_nanos,
        round_trip: start.elapsed(),
    })
}

async fn try_once(vsock_uds: &Path, port: u32) -> Result<GuestClockLease> {
    let mut stream = BufReader::new(UnixStream::connect(vsock_uds).await?);
    stream
        .get_mut()
        .write_all(format!("CONNECT {}\n", port).as_bytes())
        .await?;
    let mut line = String::new();
    stream.read_line(&mut line).await?;
    if !line.starts_with("OK ") {
        bail!("vsock handshake refused: {:?}", line.trim_end());
    }
    let report = exchange(&mut stream).await?;
    Ok(GuestClockLease { stream, report })
}

/// Connect to the guest control port through the Firecracker vsock UDS and step the guest clock
/// to the host clock. Retries until `timeout` because the UDS and the guest listener can lag the
/// restore by a few milliseconds.
pub async fn sync_guest_clock(
    vsock_uds: &Path,
    port: u32,
    timeout: Duration,
) -> Result<GuestClockLease> {
    let deadline = Instant::now() + timeout;
    let mut last_err = anyhow!("no attempt made");
    while Instant::now() < deadline {
        let left = deadline.saturating_duration_since(Instant::now());
        match tokio::time::timeout(left, try_once(vsock_uds, port)).await {
            Ok(Ok(lease)) => return Ok(lease),
            Ok(Err(e)) => last_err = e,
            Err(_) => break,
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    Err(last_err.context(format!("guest clock sync timed out after {:?}", timeout)))
}
