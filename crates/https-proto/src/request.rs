//! Request-head builder.
//!
//! Field values may come from configuration or from the network, so each is
//! checked before anything is written: a value must never be able to end its
//! line and start a header, or a request, of its own.

use core::fmt::{self, Write};

/// A request head. The body, if any, is sent by the caller afterwards.
///
/// Deliberately not `Debug`: `headers` carries the API key, and keys must not
/// reach a log.
#[derive(Clone, Copy)]
pub struct Request<'a> {
    /// `GET`, `POST`, ... See the crate docs for why not `HEAD` or `CONNECT`.
    pub method: &'a str,
    /// Host name, with `:port` if it is not the default one.
    pub host: &'a str,
    /// Path and query, already percent-encoded, starting with `/`.
    pub path: &'a str,
    /// Extra headers. `Host`, `Connection`, `Content-Length` and
    /// `Transfer-Encoding` are not allowed here; [`write_head`] owns them.
    pub headers: &'a [(&'a str, &'a str)],
    /// Size of the body that will follow. `None` sends no `Content-Length`,
    /// which means that there is no body.
    pub body_len: Option<usize>,
}

/// Why no head was written.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HeadError {
    /// The head does not fit the buffer.
    TooLong,
    /// A field is empty, holds a character that is not allowed there, or is a
    /// header that [`write_head`] sets itself.
    BadField,
}

/// Headers that decide framing or routing. A second copy from the caller could
/// contradict the one written here, and two servers may then disagree on where
/// the request ends.
const OWNED: [&str; 4] = ["Host", "Connection", "Content-Length", "Transfer-Encoding"];

/// Writes the head of `req` to the start of `out` and returns its length.
///
/// Adds `Host`, `Connection: close`, and `Content-Length` when `body_len` is
/// `Some`. On any error the **whole** of `out` is zeroed, so neither part of
/// this request nor an earlier one in the same buffer can be sent by mistake.
///
/// Allowed characters, everything else being [`HeadError::BadField`]:
/// - method and header names: RFC 9110 tokens (no space, no `:`);
/// - host and path: visible ASCII;
/// - header values: anything but control characters. That includes tab, which
///   HTTP allows but no header here needs.
pub fn write_head(req: &Request<'_>, out: &mut [u8]) -> Result<usize, HeadError> {
    write_head_with(req, "close", out)
}

/// Like [`write_head`], but writes `Connection: keep-alive` so multiple
/// requests can share one TLS connection.
pub fn write_head_keep_alive(req: &Request<'_>, out: &mut [u8]) -> Result<usize, HeadError> {
    write_head_with(req, "keep-alive", out)
}

fn write_head_with(
    req: &Request<'_>,
    connection: &str,
    out: &mut [u8],
) -> Result<usize, HeadError> {
    let written = if is_valid(req) {
        let mut w = Cursor {
            out: &mut *out,
            len: 0,
        };
        // The only possible error is a full buffer.
        write_fields(req, connection, &mut w)
            .map(|()| w.len)
            .map_err(|_| HeadError::TooLong)
    } else {
        Err(HeadError::BadField)
    };
    if written.is_err() {
        out.fill(0);
    }
    written
}

fn write_fields(req: &Request<'_>, connection: &str, w: &mut Cursor<'_>) -> fmt::Result {
    let Request {
        method,
        host,
        path,
        headers,
        body_len,
    } = req;
    write!(
        w,
        "{method} {path} HTTP/1.1\r\nHost: {host}\r\nConnection: {connection}\r\n"
    )?;
    if let Some(len) = body_len {
        write!(w, "Content-Length: {len}\r\n")?;
    }
    for (name, value) in *headers {
        write!(w, "{name}: {value}\r\n")?;
    }
    w.write_str("\r\n")
}

fn is_valid(req: &Request<'_>) -> bool {
    is_token(req.method)
        && is_visible(req.host)
        && is_visible(req.path)
        && req.path.starts_with('/')
        && req.headers.iter().all(|(name, value)| {
            is_token(name)
                && !OWNED.iter().any(|owned| owned.eq_ignore_ascii_case(name))
                && !value.chars().any(char::is_control)
        })
}

fn is_token(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(is_token_byte)
}

fn is_visible(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| b.is_ascii_graphic())
}

/// `tchar` of RFC 9110 section 5.6.2: what a method or a header name is made of.
pub(crate) const fn is_token_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric()
        || matches!(
            b,
            b'!' | b'#'
                | b'$'
                | b'%'
                | b'&'
                | b'\''
                | b'*'
                | b'+'
                | b'-'
                | b'.'
                | b'^'
                | b'_'
                | b'`'
                | b'|'
                | b'~'
        )
}

/// `fmt::Write` into a slice; an error means that it is full.
struct Cursor<'a> {
    out: &'a mut [u8],
    len: usize,
}

impl Write for Cursor<'_> {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        let end = self.len.checked_add(s.len()).ok_or(fmt::Error)?;
        self.out
            .get_mut(self.len..end)
            .ok_or(fmt::Error)?
            .copy_from_slice(s.as_bytes());
        self.len = end;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const GET: Request<'static> = Request {
        method: "GET",
        host: "llm.example",
        path: "/v1/models",
        headers: &[("Authorization", "Bearer k3y"), ("Accept", "*/*")],
        body_len: None,
    };
    const GET_HEAD: &str = "GET /v1/models HTTP/1.1\r\nHost: llm.example\r\n\
                            Connection: close\r\nAuthorization: Bearer k3y\r\n\
                            Accept: */*\r\n\r\n";

    /// A buffer holding what could be mistaken for a request if left behind.
    fn dirty() -> [u8; 512] {
        [b'G'; 512]
    }

    fn assert_refused(req: &Request<'_>, what: &str) {
        let mut out = dirty();
        assert_eq!(
            write_head(req, &mut out),
            Err(HeadError::BadField),
            "{what}"
        );
        assert!(out.iter().all(|&b| b == 0), "{what}: buffer not cleared");
    }

    /// `base` with `bad` inserted at the start, in the middle and at the end.
    fn poisoned(base: &str, bad: &str) -> Vec<String> {
        [0, base.len() / 2, base.len()]
            .iter()
            .map(|&at| format!("{}{bad}{}", &base[..at], &base[at..]))
            .collect()
    }

    // --- What is written -------------------------------------------------

    #[test]
    fn get_without_body_has_no_content_length() {
        let mut out = dirty();
        let n = write_head(&GET, &mut out).unwrap();
        assert_eq!(core::str::from_utf8(&out[..n]).unwrap(), GET_HEAD);
        assert!(out[n..].iter().all(|&b| b == b'G'), "wrote past the head");
    }

    #[test]
    fn keep_alive_head_sets_keep_alive_connection() {
        let mut out = dirty();
        let n = write_head_keep_alive(&GET, &mut out).unwrap();
        assert_eq!(
            core::str::from_utf8(&out[..n]).unwrap(),
            "GET /v1/models HTTP/1.1\r\nHost: llm.example\r\n\
             Connection: keep-alive\r\nAuthorization: Bearer k3y\r\n\
             Accept: */*\r\n\r\n"
        );
    }

    #[test]
    fn body_len_becomes_content_length_including_zero_and_max() {
        for len in [0, 7, 1234, usize::MAX] {
            let req = Request {
                method: "POST",
                headers: &[],
                body_len: Some(len),
                ..GET
            };
            let mut out = dirty();
            let n = write_head(&req, &mut out).unwrap();
            assert_eq!(
                core::str::from_utf8(&out[..n]).unwrap(),
                format!(
                    "POST /v1/models HTTP/1.1\r\nHost: llm.example\r\n\
                     Connection: close\r\nContent-Length: {len}\r\n\r\n"
                )
            );
        }
    }

    #[test]
    fn ordinary_field_contents_are_accepted_unchanged() {
        let req = Request {
            method: "M-SEARCH",
            host: "[::1]:8443",
            path: "/a%20b?q=1&r=x:y;z",
            headers: &[("X_Odd.Name!", "a b: c, \"d\" caf\u{e9}"), ("X-Empty", "")],
            body_len: None,
        };
        let mut out = dirty();
        let n = write_head(&req, &mut out).unwrap();
        assert_eq!(
            core::str::from_utf8(&out[..n]).unwrap(),
            "M-SEARCH /a%20b?q=1&r=x:y;z HTTP/1.1\r\nHost: [::1]:8443\r\n\
             Connection: close\r\nX_Odd.Name!: a b: c, \"d\" caf\u{e9}\r\n\
             X-Empty: \r\n\r\n"
        );
    }

    // --- Too long --------------------------------------------------------

    #[test]
    fn every_short_buffer_is_too_long_and_left_cleared() {
        let full = GET_HEAD.len();
        for size in 0..full {
            let mut out = dirty();
            assert_eq!(
                write_head(&GET, &mut out[..size]),
                Err(HeadError::TooLong),
                "size {size}"
            );
            assert!(out[..size].iter().all(|&b| b == 0), "size {size}");
            assert!(out[size..].iter().all(|&b| b == b'G'), "size {size}");
        }
        assert_eq!(write_head(&GET, &mut dirty()[..full]), Ok(full));
    }

    #[test]
    fn a_bad_field_wins_over_a_short_buffer() {
        let req = Request { method: "", ..GET };
        assert_eq!(write_head(&req, &mut []), Err(HeadError::BadField));
    }

    // --- Injection -------------------------------------------------------

    #[test]
    fn control_characters_are_refused_in_every_field() {
        let controls = (0u8..0x20).chain([0x7f]).map(char::from);
        // C1 controls are two bytes in UTF-8 but still control characters.
        for c in controls.chain(['\u{80}', '\u{85}', '\u{9f}']) {
            let c = c.to_string();
            for v in poisoned("GET", &c) {
                assert_refused(&Request { method: &v, ..GET }, &format!("method {v:?}"));
            }
            for v in poisoned("llm.example", &c) {
                assert_refused(&Request { host: &v, ..GET }, &format!("host {v:?}"));
            }
            for v in poisoned("/v1/models", &c) {
                assert_refused(&Request { path: &v, ..GET }, &format!("path {v:?}"));
            }
            for v in poisoned("X-Name", &c) {
                let headers = [("Accept", "*/*"), (v.as_str(), "v")];
                assert_refused(
                    &Request {
                        headers: &headers,
                        ..GET
                    },
                    &format!("name {v:?}"),
                );
            }
            for v in poisoned("value", &c) {
                let headers = [("Accept", "*/*"), ("X-Name", v.as_str())];
                assert_refused(
                    &Request {
                        headers: &headers,
                        ..GET
                    },
                    &format!("value {v:?}"),
                );
            }
        }
    }

    #[test]
    fn whole_injected_headers_are_refused_in_every_field() {
        for evil in [
            "\r\nX-Evil: 1",
            "\nX-Evil: 1",
            "\rX-Evil: 1",
            "\r\n\r\nGET / HTTP/1.1",
        ] {
            assert_refused(
                &Request {
                    method: &format!("GET{evil}"),
                    ..GET
                },
                "method",
            );
            assert_refused(
                &Request {
                    host: &format!("h{evil}"),
                    ..GET
                },
                "host",
            );
            assert_refused(
                &Request {
                    path: &format!("/{evil}"),
                    ..GET
                },
                "path",
            );
            let name = format!("X{evil}");
            assert_refused(
                &Request {
                    headers: &[(&name, "v")],
                    ..GET
                },
                "name",
            );
            let value = format!("v{evil}");
            assert_refused(
                &Request {
                    headers: &[("X", &value)],
                    ..GET
                },
                "value",
            );
        }
    }

    #[test]
    fn separators_are_refused_where_they_would_split_a_field() {
        for v in poisoned("GET", " ") {
            assert_refused(&Request { method: &v, ..GET }, "space in method");
        }
        for v in poisoned("llm.example", " ") {
            assert_refused(&Request { host: &v, ..GET }, "space in host");
        }
        for v in poisoned("/v1/models", " ") {
            assert_refused(&Request { path: &v, ..GET }, "space in path");
        }
        for bad in [" ", ":"] {
            for v in poisoned("X-Name", bad) {
                assert_refused(
                    &Request {
                        headers: &[(&v, "v")],
                        ..GET
                    },
                    "name separator",
                );
            }
        }
    }

    #[test]
    fn empty_and_malformed_fields_are_refused() {
        assert_refused(&Request { method: "", ..GET }, "empty method");
        assert_refused(&Request { host: "", ..GET }, "empty host");
        assert_refused(&Request { path: "", ..GET }, "empty path");
        assert_refused(
            &Request {
                path: "v1/models",
                ..GET
            },
            "relative path",
        );
        assert_refused(
            &Request {
                headers: &[("", "v")],
                ..GET
            },
            "empty name",
        );
        // Not percent-encoded / punycoded: no defined meaning on the wire.
        assert_refused(
            &Request {
                path: "/caf\u{e9}",
                ..GET
            },
            "non-ASCII path",
        );
        assert_refused(
            &Request {
                host: "caf\u{e9}.example",
                ..GET
            },
            "non-ASCII host",
        );
        assert_refused(
            &Request {
                method: "G\u{c9}T",
                ..GET
            },
            "non-ASCII method",
        );
        assert_refused(
            &Request {
                headers: &[("X-\u{c9}", "v")],
                ..GET
            },
            "non-ASCII name",
        );
    }

    #[test]
    fn headers_the_builder_owns_are_refused_in_any_case() {
        for name in ["Host", "Content-Length", "Transfer-Encoding", "Connection"] {
            for name in [name.to_string(), name.to_lowercase(), name.to_uppercase()] {
                let headers = [("Accept", "*/*"), (name.as_str(), "1")];
                assert_refused(
                    &Request {
                        headers: &headers,
                        ..GET
                    },
                    &name,
                );
            }
        }
        // Only whole names are owned.
        let headers = [("X-Host", "1"), ("Hosts", "1")];
        assert!(
            write_head(
                &Request {
                    headers: &headers,
                    ..GET
                },
                &mut dirty()
            )
            .is_ok()
        );
    }
}
