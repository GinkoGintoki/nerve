//! Sends files out no faster than the server's connection can spare, which
//! at home calls and streams need more.

use std::sync::Arc;
use std::time::Duration;

use axum::body::Body;
use futures_util::stream;
use tokio::fs::File;
use tokio::io::AsyncReadExt;
use tokio::sync::Mutex;
use tokio::time::Instant;

/// Sent at once. Small, so that voice gets in between.
const PIECE: usize = 32 * 1024;

/// So many bytes a second, for everyone together.
pub struct Pace {
    bytes_per_second: f64,
    /// When the next piece may go out.
    next: Mutex<Instant>,
}

impl Pace {
    pub fn new(mbit: u32) -> Self {
        Self {
            bytes_per_second: f64::from(mbit.max(1)) * 1e6 / 8.,
            next: Mutex::new(Instant::now()),
        }
    }

    /// Wait until so many more bytes may go out.
    async fn wait(&self, bytes: usize) {
        let at = {
            let mut next = self.next.lock().await;
            let at = (*next).max(Instant::now());
            *next = at + Duration::from_secs_f64(bytes as f64 / self.bytes_per_second);
            at
        };
        tokio::time::sleep_until(at).await;
    }
}

/// What's in a file, for as long as `holds` at this pace, otherwise at once.
pub fn paced(
    file: File,
    pace: Arc<Pace>,
    holds: impl Fn() -> bool + Send + Sync + 'static,
) -> Body {
    let start = (file, pace, holds);
    Body::from_stream(stream::try_unfold(start, |(mut file, pace, holds)| async {
        let mut piece = Vec::with_capacity(PIECE);
        (&mut file)
            .take(PIECE as u64)
            .read_to_end(&mut piece)
            .await?;
        if piece.is_empty() {
            return Ok::<_, std::io::Error>(None);
        }
        if holds() {
            pace.wait(piece.len()).await;
        }
        Ok(Some((piece, (file, pace, holds))))
    }))
}
