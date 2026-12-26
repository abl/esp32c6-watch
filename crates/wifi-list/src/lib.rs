//! The WiFi list from `cloud/wifi-list`: its text format, and the record it is kept in.
//!
//! ```text
//! wifi1 <rev>
//! <hex ssid> <hex psk, or - for an open network>
//! ```
//!
//! Hex, because an SSID may hold spaces and any other text. The list is used all or
//! nothing: one bad line makes the whole text invalid, and the old copy stays in use.

#![cfg_attr(not(test), no_std)]

use heapless::String;

/// The Worker allows this many as well (`MAX_NETWORKS`).
pub const MAX_NETWORKS: usize = 12;
/// The longest valid text: the header, and every line full.
pub const MAX_TEXT: usize = 17 + MAX_NETWORKS * (64 + 1 + 126 + 1);
const MAGIC: &[u8; 6] = b"WLIST1";
const HEADER: usize = MAGIC.len() + 2 + 4;
pub const RECORD_LEN: usize = HEADER + MAX_TEXT;

pub struct Network {
    pub ssid: String<32>,
    /// Empty for an open network.
    pub psk: String<64>,
}

/// The revision of a valid text, `None` for anything else.
pub fn check(text: &[u8]) -> Option<u32> {
    let (rev, rest) = head(text)?;
    let mut n = 0;
    for l in lines(rest) {
        line(l)?;
        n += 1;
    }
    let complete = rest.is_empty() || rest.ends_with(b"\n");
    (complete && n <= MAX_NETWORKS && text.len() <= MAX_TEXT).then_some(rev)
}

/// The networks of a text that passed [`check`]; nothing for one that did not.
pub fn networks(text: &[u8]) -> impl Iterator<Item = Network> + '_ {
    let rest = check(text).and_then(|_| head(text)).map_or(&[][..], |(_, r)| r);
    lines(rest).filter_map(line)
}

/// The saved PSK for `ssid` in a valid list text, if present (empty for an open
/// network); `None` if absent or `text` is invalid.
pub fn find_psk(text: &[u8], ssid: &str) -> Option<String<64>> {
    networks(text).find(|n| n.ssid.as_str() == ssid).map(|n| n.psk)
}

/// Writes the flash record for `text`. Returns its length, or `None` if `text` is invalid.
pub fn to_record(text: &[u8], out: &mut [u8; RECORD_LEN]) -> Option<usize> {
    check(text)?;
    out.fill(0xFF);
    out[..6].copy_from_slice(MAGIC);
    out[6..8].copy_from_slice(&(text.len() as u16).to_le_bytes());
    out[8..12].copy_from_slice(&crc32(text).to_le_bytes());
    out[HEADER..HEADER + text.len()].copy_from_slice(text);
    Some(HEADER + text.len())
}

/// The text of a record, if it is whole and valid.
pub fn from_record(rec: &[u8]) -> Option<&[u8]> {
    if rec.get(..6)? != MAGIC {
        return None;
    }
    let len = u16::from_le_bytes(rec.get(6..8)?.try_into().ok()?) as usize;
    let crc = u32::from_le_bytes(rec.get(8..12)?.try_into().ok()?);
    let text = rec.get(HEADER..HEADER.checked_add(len)?)?;
    (crc32(text) == crc && check(text).is_some()).then_some(text)
}

fn head(text: &[u8]) -> Option<(u32, &[u8])> {
    let rest = text.strip_prefix(b"wifi1 ")?;
    let end = rest.iter().position(|&b| b == b'\n')?;
    let digits = &rest[..end];
    if digits.is_empty() || !digits.iter().all(u8::is_ascii_digit) {
        return None;
    }
    Some((core::str::from_utf8(digits).ok()?.parse().ok()?, &rest[end + 1..]))
}

fn lines(rest: &[u8]) -> impl Iterator<Item = &[u8]> {
    rest.strip_suffix(b"\n").into_iter().flat_map(|r| r.split(|&b| b == b'\n'))
}

fn line(l: &[u8]) -> Option<Network> {
    let sp = l.iter().position(|&b| b == b' ')?;
    let ssid: String<32> = unhex(&l[..sp])?;
    let psk: String<64> = if &l[sp + 1..] == b"-" { String::new() } else { unhex(&l[sp + 1..])? };
    let psk_ok = psk.is_empty() || (8..=63).contains(&psk.len());
    (!ssid.is_empty() && psk_ok && !(l[sp + 1..].is_empty())).then_some(Network { ssid, psk })
}

fn unhex<const N: usize>(h: &[u8]) -> Option<String<N>> {
    let mut raw = heapless::Vec::<u8, N>::new();
    if h.len() % 2 != 0 {
        return None;
    }
    for p in h.chunks_exact(2) {
        let d = |c: u8| (c as char).to_digit(16);
        raw.push((d(p[0])? * 16 + d(p[1])?) as u8).ok()?;
    }
    String::from_utf8(raw).ok()
}

fn crc32(data: &[u8]) -> u32 {
    !data.iter().fold(!0u32, |c, &b| (0..8).fold(c ^ b as u32, |c, _| (c >> 1) ^ (0xEDB8_8320 & (c & 1).wrapping_neg())))
}

#[cfg(test)]
mod tests {
    use super::*;
    /// The same text as the Worker's own "device format" test, with real password lengths.
    const TEXT: &[u8] = b"wifi1 4\n4120 7061737377307264\nc3a9 -\n";

    #[test]
    fn reads_the_workers_format() {
        assert_eq!(check(TEXT), Some(4));
        let n: std::vec::Vec<_> = networks(TEXT).map(|n| (n.ssid.to_string(), n.psk.to_string())).collect();
        assert_eq!(n, [("A ".into(), "passw0rd".into()), ("é".to_string(), std::string::String::new())]);
        assert_eq!(check(b"wifi1 0\n"), Some(0));
        assert_eq!(networks(b"wifi1 0\n").count(), 0);
    }
    #[test]
    fn refuses_anything_else() {
        for t in [&b""[..], b"wifi1 4", b"wifi2 4\n", b"wifi1 \n", b"wifi1 +4\n", b"wifi1 4294967296\n", b"wifi1 4\n\n", b"wifi1 4\n41\n", b"wifi1 4\n41 \n",
            b"wifi1 4\n -\n", b"wifi1 4\n4 -\n", b"wifi1 4\nzz -\n", b"wifi1 4\nff -\n", b"wifi1 4\n41 7070\n", b"wifi1 4\n41 -", b"wifi1 4\n41 -\r\n", b"<html>"] {
            assert_eq!(check(t), None, "{:?}", core::str::from_utf8(t));
            assert_eq!(networks(t).count(), 0);
        }
        // Every truncation inside a line is refused.
        for cut in 0..TEXT.len() {
            let whole = TEXT[..cut].ends_with(b"\n");
            assert_eq!(check(&TEXT[..cut]).is_some(), whole, "cut {cut}");
        }
    }
    #[test]
    fn full_list_fits_and_one_more_does_not() {
        let mut t = b"wifi1 4294967295\n".to_vec();
        let l = [&b"61".repeat(32)[..], b" ", &b"62".repeat(63)[..], b"\n"].concat();
        for _ in 0..MAX_NETWORKS {
            t.extend(&l);
        }
        assert_eq!(t.len(), MAX_TEXT);
        assert_eq!(networks(&t).count(), MAX_NETWORKS);
        let mut rec = [0; RECORD_LEN];
        assert_eq!(to_record(&t, &mut rec), Some(RECORD_LEN));
        assert_eq!(from_record(&rec), Some(&t[..]));
        t.extend(&l);
        assert_eq!(check(&t), None);
    }
    #[test]
    fn record_survives_only_intact() {
        let mut rec = [0; RECORD_LEN];
        let n = to_record(TEXT, &mut rec).unwrap();
        assert_eq!(from_record(&rec), Some(TEXT));
        for i in 0..n {
            let mut bad = rec;
            bad[i] ^= 0x01;
            assert_eq!(from_record(&bad), None, "byte {i}");
        }
        assert_eq!(from_record(&[0xFF; RECORD_LEN]), None);
        assert_eq!(from_record(&[]), None);
        assert_eq!(to_record(b"nope", &mut rec), None);
        assert_eq!(crc32(b"123456789"), 0xCBF4_3926);
    }
    #[test]
    fn finds_psk_by_ssid() {
        assert_eq!(find_psk(TEXT, "A ").as_deref(), Some("passw0rd"));
        assert_eq!(find_psk(TEXT, "é").as_deref(), Some(""));
        assert_eq!(find_psk(TEXT, "A"), None);
        assert_eq!(find_psk(TEXT, "missing"), None);
        assert_eq!(find_psk(b"wifi1 0\n", "A "), None);
        assert_eq!(find_psk(b"not a valid list", "A "), None);
    }
}
