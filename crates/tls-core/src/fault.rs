//! What a failed TLS call really means.

/// Why mbedTLS gave up.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Fault {
    /// An allocation was refused. The certificate may well be fine.
    NoMemory,
    /// The server's certificate was refused; mbedTLS's `MBEDTLS_X509_BADCERT_*`.
    Certificate(u32),
    /// The server sent a record that is larger than the receive buffer.
    RecordTooLarge,
    /// Anything else; mbedTLS's error code.
    Protocol(i32),
}

/// `MBEDTLS_ERR_X509_CERT_VERIFY_FAILED`
const CERT_VERIFY_FAILED: i32 = -0x2700;
/// `MBEDTLS_ERR_SSL_BAD_CERTIFICATE`: refused for its kind of key.
const BAD_CERTIFICATE: i32 = -0x7A00;

/// The most an encrypted record can be longer than its content with the ciphers
/// in use: 8 bytes of nonce and a 16-byte tag (AES-GCM).
const RECORD_OVERHEAD: usize = 24;

/// What a connection looked like when mbedTLS returned an error.
#[derive(Debug, Clone, Copy)]
pub struct Evidence {
    /// The error; negative.
    pub code: i32,
    /// mbedTLS's verification flags.
    pub verify_flags: u32,
    /// Allocations refused since the connection began.
    pub refused: u32,
    /// The largest record length the server announced.
    pub largest_record: usize,
    /// The size of the receive buffer, without overhead.
    pub record_limit: usize,
}

impl Evidence {
    /// The cause, most telling evidence first.
    pub fn fault(&self) -> Fault {
        // mbedTLS reports a refused allocation as whatever it was doing, and
        // while it checks a chain that is "not signed by a trusted CA". Taken at
        // its word, that sends you looking for a wrong root certificate.
        if self.refused > 0 {
            Fault::NoMemory
        } else if self.largest_record > self.record_limit.saturating_add(RECORD_OVERHEAD) {
            Fault::RecordTooLarge
        } else if matches!(self.code, CERT_VERIFY_FAILED | BAD_CERTIFICATE) {
            Fault::Certificate(self.verify_flags)
        } else {
            Fault::Protocol(self.code)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const FINE: Evidence = Evidence {
        code: -0x7780,
        verify_flags: 0,
        refused: 0,
        largest_record: 4654,
        record_limit: 8192,
    };

    #[test]
    fn a_refused_allocation_beats_everything_else() {
        // What the watch saw with a full heap: identical to a wrong root.
        let wrong_root = Evidence {
            code: CERT_VERIFY_FAILED,
            verify_flags: 8,
            ..FINE
        };
        assert_eq!(wrong_root.fault(), Fault::Certificate(8));
        assert_eq!(
            Evidence {
                refused: 1,
                ..wrong_root
            }
            .fault(),
            Fault::NoMemory
        );
        assert_eq!(
            Evidence {
                refused: 1,
                largest_record: 16_000,
                ..FINE
            }
            .fault(),
            Fault::NoMemory
        );
    }

    #[test]
    fn an_oversized_record_is_named_whatever_the_code() {
        for (largest_record, fault) in [
            (8192 + 24, Fault::Protocol(-0x7100)),
            (8192 + 25, Fault::RecordTooLarge),
            (16_408, Fault::RecordTooLarge),
        ] {
            let seen = Evidence {
                code: -0x7100,
                largest_record,
                ..FINE
            };
            assert_eq!(seen.fault(), fault);
        }
    }

    #[test]
    fn certificates_keep_their_flags_and_the_rest_its_code() {
        let bad_key = Evidence {
            code: BAD_CERTIFICATE,
            verify_flags: 0x1_0000,
            ..FINE
        };
        assert_eq!(bad_key.fault(), Fault::Certificate(0x1_0000));
        assert_eq!(FINE.fault(), Fault::Protocol(-0x7780));
    }
}
