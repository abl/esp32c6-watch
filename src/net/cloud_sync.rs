//! Unified HTTPS fleet sync (`POST /device/sync` on the `cloud/wifi-list` Worker).
//!
//! Runs inside the watch's existing WiFi sync bursts (right after NTP +
//! [`super::wifi_list::update`], reusing its TLS session) so the watch can:
//! - report battery/uptime/build telemetry to the `/admin` fleet view,
//! - pick up unseen notifications pushed from `/admin` into [`crate::notify`],
//! - pick up pending OTA builds and trigger zero-touch HTTPS OTA via
//!   [`super::ota_http::queue_cloud_announce`].
//!
//! No MQTT broker or JSON parser required: request is a tiny fixed-buffer JSON
//! object; response is line-oriented plain text (`sync1`).

use alloc::vec::Vec;
use core::fmt::Write as _;
use core::sync::atomic::{AtomicU32, Ordering};

use embassy_net::Stack;
use embassy_time::{with_timeout, Duration, Instant};
use esp_println::println;

use super::https::{self, HttpsError};
use super::ota_http;
use super::tls::{Host, TlsConn, TlsError};
use super::wifi_list::{fleet_host, fleet_token};

const TIMEOUT: Duration = Duration::from_secs(15);
const MAX_RESPONSE: usize = 1024;

/// Highest notification id seen since boot, sent back as `last_nid` so the
/// server only delivers newer notifications.
static LAST_NOTIF_ID: AtomicU32 = AtomicU32::new(0);

fn buffer(len: usize) -> Option<Vec<u8>> {
    let mut v = Vec::new();
    v.try_reserve_exact(len).ok()?;
    v.resize(len, 0);
    Some(v)
}

/// Check in with the Cloudflare Worker. Logs outcome; never prints secrets.
pub async fn sync(stack: Stack<'static>, batt_pct: u8) {
    let (Some(host), token) = (fleet_host(), fleet_token()) else {
        return;
    };
    if token.is_empty() {
        return;
    }
    let work = https::try_pin(do_sync(stack, host, token, batt_pct));
    let result = match work {
        Some(f) => with_timeout(TIMEOUT, f)
            .await
            .unwrap_or(Err(HttpsError::Tls(TlsError::Timeout))),
        None => Err(HttpsError::Tls(TlsError::NoMemory)),
    };
    if let Err(e) = result {
        println!("[SYNC] failed: {e:?}");
    }
}

/// Like [`sync`], reusing an already-open keep-alive [`TlsConn`] so a boot/sync
/// burst pays only one TCP+TLS handshake for both WiFi list and telemetry sync.
pub async fn sync_on(conn: &mut TlsConn<'_>, host: Host, batt_pct: u8) -> bool {
    let token = fleet_token();
    if token.is_empty() {
        return true;
    }
    let result = with_timeout(TIMEOUT, do_sync_on(conn, host, token, batt_pct))
        .await
        .unwrap_or(Err(HttpsError::Tls(TlsError::Timeout)));
    match result {
        Ok(()) => true,
        Err(e) => {
            println!("[SYNC] failed: {e:?}");
            false
        }
    }
}

async fn do_sync(
    stack: Stack<'static>,
    host: Host,
    token: &str,
    batt_pct: u8,
) -> Result<(), HttpsError> {
    let mut conn = super::tls::connect(stack, host).await?;
    let res = do_sync_on(&mut conn, host, token, batt_pct).await;
    conn.close().await;
    res
}

async fn do_sync_on(
    conn: &mut TlsConn<'_>,
    host: Host,
    token: &str,
    batt_pct: u8,
) -> Result<(), HttpsError> {
    let short = || HttpsError::Tls(TlsError::NoMemory);
    let mut auth = heapless::String::<160>::new();
    if auth.push_str("Bearer ").is_err() || auth.push_str(token).is_err() {
        println!("[SYNC] token is too long");
        return Ok(());
    }

    let sigil = crate::net::sigil::get().sigil.as_str();
    let uptime = Instant::now().as_secs();
    let last_nid = LAST_NOTIF_ID.load(Ordering::Relaxed);
    let mut body = heapless::String::<256>::new();
    let _ = write!(
        body,
        "{{\"sigil\":\"{sigil}\",\"build\":{},\"fw\":\"{}\",\"batt\":{batt_pct},\"mv\":0,\"chg\":0,\"steps\":0,\"uptime\":{uptime},\"last_nid\":{last_nid}}}",
        ota_http::BUILD_EPOCH,
        env!("CARGO_PKG_VERSION"),
    );

    let headers = [
        ("Authorization", auth.as_str()),
        ("Content-Type", "application/json"),
        ("User-Agent", "watch"),
    ];
    let req = https::Request {
        host,
        method: "POST",
        path: "/device/sync",
        headers: &headers,
        body: Some(body.as_bytes()),
        max_body: MAX_RESPONSE,
    };
    let mut resp = buffer(MAX_RESPONSE).ok_or_else(short)?;
    let mut len = 0usize;
    let (r, _) = https::request_on(conn, &req, false, |_, part| {
        resp[len..len + part.len()].copy_from_slice(part);
        len += part.len();
    })
    .await?;

    if r.status != 200 {
        println!("[SYNC] status {}", r.status);
        return Ok(());
    }
    let Ok(text) = core::str::from_utf8(&resp[..len]) else {
        println!("[SYNC] non-utf8 response");
        return Ok(());
    };
    let mut lines = text.lines();
    if lines.next().map(str::trim) != Some("sync1") {
        println!("[SYNC] unexpected response header");
        return Ok(());
    }
    let mut n_notifs = 0u8;
    let mut ota_seen: Option<u64> = None;
    for line in lines {
        if let Some(rest) = line.strip_prefix("ota ") {
            if let Ok(build) = rest.trim().parse::<u64>() {
                ota_seen = Some(build);
                ota_http::queue_cloud_announce(build);
            }
        } else if let Some(rest) = line.strip_prefix("notify ") {
            let mut parts = rest.splitn(3, '|');
            if let (Some(id_s), Some(title)) = (parts.next(), parts.next()) {
                if let Ok(id) = id_s.parse::<u32>() {
                    let prev = LAST_NOTIF_ID.load(Ordering::Relaxed);
                    if id > prev {
                        LAST_NOTIF_ID.store(id, Ordering::Relaxed);
                        let msg = parts.next().unwrap_or("");
                        crate::notify::push(crate::notify::Source::Ha, title, msg);
                        n_notifs = n_notifs.saturating_add(1);
                    }
                }
            }
        }
    }
    println!(
        "[SYNC] ok ({}ms, notifs={n_notifs}, ota={:?})",
        r.first_byte_ms, ota_seen
    );
    Ok(())
}
