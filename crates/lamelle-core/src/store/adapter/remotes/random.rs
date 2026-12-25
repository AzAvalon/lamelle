//! The random generator of the clients' TLS library, started ahead of the first connection.

use crate::core::log;

/// Whether the clients of `scheme` connect with TLS. An `s3://` endpoint of the environment may
/// be plain HTTP: the generator is then started for nothing.
pub(super) fn uses_tls(scheme: &str) -> bool {
    scheme != "http"
}

/// Makes the TLS library gather the entropy of its random generator. The first use in a process
/// takes about 30 ms of one core, which the first handshake would wait for; the others find it
/// done, and a handshake that comes meanwhile waits for the rest only. The library's sources of
/// entropy stay as they are.
pub(super) fn gather_entropy() {
    // the byte is not used: a failure shows again in the handshake, which reports it
    if aws_lc_rs::rand::fill(&mut [0]).is_err() {
        log::debug!("the TLS library's random generator did not start");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plain_http_gathers_nothing() {
        assert!(!uses_tls("http"));
        for scheme in ["https", "s3", "s3a", "gs", "az", "abfs", "abfss"] {
            assert!(uses_tls(scheme), "{scheme}");
        }
    }
}
