//! The watch's list of WiFi networks, edited on a web page and kept in the cloud
//! (`cloud/wifi-list`). Fetched over HTTPS at every time sync and saved to flash, so
//! it is there when the current network is not. Format: `crates/wifi-list`.
//!
//! The network saved in Settings is always tried first. The list is used when that
//! fails, and never changes what Settings has saved.

use alloc::vec::Vec;

use embassy_net::Stack;
use embassy_time::{with_timeout, Duration};
use embedded_storage::{ReadStorage, Storage};
use esp_println::println;
use esp_radio::wifi::WifiController;

use super::https::{self, HttpsError};
use super::net_task::{PassBuf, SsidBuf};
use super::tls::{Host, TlsConn, TlsError};
use crate::FlashMutex;
use ::wifi_list::{check, from_record, networks, to_record, MAX_TEXT, RECORD_LEN};

/// In the config partition, after the two copies of the settings (config.rs).
const RECORD_AT: u32 = 0x2000;
const TIMEOUT: Duration = Duration::from_secs(20);

pub(crate) const TOKEN: &str = match option_env!("WIFI_LIST_TOKEN") {
    Some(t) => t,
    None => "",
};

/// Host serving `/device/{networks,sync,ota/*}`: explicit `WIFI_LIST_HOST` if
/// configured, otherwise the consolidated `LLM_HOST` (`cloud/watch-agent`).
pub(crate) fn fleet_host() -> Option<Host> {
    if Host::WifiList.name().is_some() {
        Some(Host::WifiList)
    } else if Host::LlmGateway.name().is_some() {
        Some(Host::LlmGateway)
    } else {
        None
    }
}

/// Bearer token for `/device/*`: explicit `WIFI_LIST_TOKEN` if set, otherwise
/// `AGENT_API_KEY` / `BIFROST_API_KEY` for the consolidated host.
pub(crate) fn fleet_token() -> &'static str {
    if !TOKEN.is_empty() {
        TOKEN
    } else {
        https::key()
    }
}

/// Zeroed bytes, or `None`: `vec![]` reboots the watch when memory is short.
fn buffer(len: usize) -> Option<Vec<u8>> {
    let mut v = Vec::new();
    v.try_reserve_exact(len).ok()?;
    v.resize(len, 0);
    Some(v)
}

async fn load(flash: &FlashMutex, config_at: u32) -> Option<Vec<u8>> {
    let mut rec = buffer(RECORD_LEN)?;
    flash.lock().await.read(config_at + RECORD_AT, &mut rec).ok()?;
    Some(rec)
}

/// Fetches the list and saves it if it changed. Logs the outcome, never a password.
pub async fn update(stack: Stack<'static>, flash: &'static FlashMutex, config_at: u32) {
    let (Some(host), token) = (fleet_host(), fleet_token()) else {
        return;
    };
    if token.is_empty() {
        return;
    }
    let work = https::try_pin(fetch(stack, host, token, flash, config_at));
    let result = match work {
        Some(f) => with_timeout(TIMEOUT, f).await.unwrap_or(Err(HttpsError::Tls(TlsError::Timeout))),
        None => Err(HttpsError::Tls(TlsError::NoMemory)),
    };
    if let Err(e) = result {
        println!("[WLIST] not updated: {e:?}");
    }
}

/// Like [`update`], reusing an already-open keep-alive [`TlsConn`]. Returns
/// `true` if `conn` is still cleanly reusable for a follow-up request.
pub async fn update_on(
    conn: &mut TlsConn<'_>,
    host: Host,
    flash: &'static FlashMutex,
    config_at: u32,
) -> bool {
    let token = fleet_token();
    if token.is_empty() {
        return true;
    }
    let result = with_timeout(TIMEOUT, fetch_on(conn, host, token, flash, config_at))
        .await
        .unwrap_or(Err(HttpsError::Tls(TlsError::Timeout)));
    match result {
        Ok(reusable) => reusable,
        Err(e) => {
            println!("[WLIST] not updated: {e:?}");
            false
        }
    }
}

async fn fetch(
    stack: Stack<'static>,
    host: Host,
    token: &str,
    flash: &'static FlashMutex,
    config_at: u32,
) -> Result<(), HttpsError> {
    let mut conn = super::tls::connect(stack, host).await?;
    let res = fetch_on(&mut conn, host, token, flash, config_at).await.map(|_| ());
    conn.close().await;
    res
}

async fn fetch_on(
    conn: &mut TlsConn<'_>,
    host: Host,
    token: &str,
    flash: &'static FlashMutex,
    config_at: u32,
) -> Result<bool, HttpsError> {
    let short = || HttpsError::Tls(TlsError::NoMemory);
    let mut rec = load(flash, config_at).await.ok_or_else(short)?;
    let have = from_record(&rec).and_then(check);

    let mut auth = heapless::String::<160>::new();
    let mut tag = heapless::String::<16>::new();
    let fits = auth.push_str("Bearer ").is_ok()
        && auth.push_str(token).is_ok()
        && core::fmt::Write::write_fmt(&mut tag, format_args!("\"{}\"", have.unwrap_or(0))).is_ok();
    if !fits {
        println!("[WLIST] token is too long");
        return Ok(true);
    }
    let headers = [("Authorization", auth.as_str()), ("User-Agent", "watch"), ("If-None-Match", tag.as_str())];
    let req = https::Request {
        host,
        method: "GET",
        path: "/device/networks",
        // Without a saved list there is nothing to compare with.
        headers: if have.is_some() { &headers } else { &headers[..2] },
        body: None,
        max_body: MAX_TEXT,
    };
    let mut text = buffer(MAX_TEXT).ok_or_else(short)?;
    let mut len = 0;
    let (r, reusable) = https::request_on(conn, &req, true, |_, part| {
        // `max_body` keeps this inside the buffer.
        text[len..len + part.len()].copy_from_slice(part);
        len += part.len();
    })
    .await?;
    let text = &text[..len];
    match (r.status, check(text)) {
        (304, _) => println!("[WLIST] unchanged (rev {})", have.unwrap_or(0)),
        (200, Some(rev)) => {
            let out = rec.as_mut_slice().try_into().ok().and_then(|o| to_record(text, o));
            let saved = out.is_some() && flash.lock().await.write(config_at + RECORD_AT, &rec).is_ok();
            println!(
                "[WLIST] {} networks (rev {rev}){}",
                networks(text).count(),
                if saved { "" } else { " - SAVE FAILED" }
            );
        }
        (200, None) => println!("[WLIST] refused: not a valid list"),
        (s, _) => println!("[WLIST] refused: status {s}"),
    }
    Ok(reusable)
}

/// Saved PSK for `ssid` from the cloud WiFi list in flash, if present (empty
/// for an open network); `None` if the list is absent/invalid or has no match.
pub async fn find_psk(flash: &FlashMutex, config_at: u32, ssid: &str) -> Option<PassBuf> {
    let rec = load(flash, config_at).await?;
    let text = from_record(&rec)?;
    ::wifi_list::find_psk(text, ssid)
}

/// The strongest network in reach that is on the saved list, and its channel.
pub async fn pick(
    controller: &mut WifiController<'static>,
    flash: &FlashMutex,
    config_at: u32,
) -> Option<(SsidBuf, PassBuf, u8)> {
    let rec = load(flash, config_at).await?;
    let text = from_record(&rec)?;
    let aps = controller.scan_async(&Default::default()).await.ok()?;
    let mut best: Option<(i8, SsidBuf, PassBuf, u8)> = None;
    for n in networks(text) {
        for ap in aps.iter().filter(|ap| ap.ssid.as_str() == n.ssid.as_str() && ap.channel <= 14) {
            if best.as_ref().is_none_or(|b| ap.signal_strength > b.0) {
                best = Some((ap.signal_strength, n.ssid.clone(), n.psk.clone(), ap.channel));
            }
        }
    }
    best.map(|(_, ssid, psk, ch)| (ssid, psk, ch))
}
