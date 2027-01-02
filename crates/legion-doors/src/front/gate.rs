//! The gate before a forwarded port. Any page can make a browser send requests to a port of this
//! machine, so it reads the head of every request and lets none pass that another site caused. What
//! is not HTTP goes through as it is.
//!
//! Only the seam.

use std::sync::Arc;

use legion_core::proto::ErrorBody;
use legion_wire::{BoxRead, BoxWrite, not_yet};

/// Carries one connection between a program of this machine and a service, until both have ended.
/// `ours` says whether a host is one that requests may come from. Nothing is carried yet.
pub async fn gate(
    client: (BoxRead, BoxWrite),
    service: (BoxRead, BoxWrite),
    ours: Arc<dyn Fn(&str) -> bool + Send + Sync>,
) -> Result<(), ErrorBody> {
    let _ = (client, service, ours);
    Err(not_yet("check requests to a forwarded port"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_gate_that_cannot_look_carries_nothing() {
        let ((client, near), (service, far)) = (tokio::io::duplex(64), tokio::io::duplex(64));
        let split = |io| -> (BoxRead, BoxWrite) {
            let (read, write) = tokio::io::split(io);
            (Box::new(read), Box::new(write))
        };
        let (mut read, mut write) = tokio::io::split(near);
        tokio::io::AsyncWriteExt::write_all(&mut write, b"GET / HTTP/1.1\r\n\r\n")
            .await
            .unwrap();
        assert!(
            gate(split(client), split(service), Arc::new(|_| true))
                .await
                .is_err()
        );
        for end in [&mut read as &mut (dyn tokio::io::AsyncRead + Unpin), &mut {
            far
        }] {
            let mut came = Vec::new();
            tokio::io::AsyncReadExt::read_to_end(end, &mut came)
                .await
                .unwrap();
            assert!(came.is_empty());
        }
    }
}
