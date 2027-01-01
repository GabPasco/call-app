//! Token bucket that holds attachment traffic to a rate which can change, or drop to
//! zero (pause), while transfers are running.

use std::time::Duration;

use tokio::sync::{Mutex, watch};
use tokio::time::Instant;

use crate::rate_cap::kbps_to_bytes_per_sec;

/// Transfers move data in pieces worth this long at the current limit, so traffic stays
/// smooth and voice packets never wait behind a burst.
const PIECE: Duration = Duration::from_millis(50);
/// Bounds for a piece: not all header, and a fixed buffer when there is no limit.
const MIN_PIECE: usize = 512;
pub(crate) const MAX_PIECE: usize = 16 * 1024;

/// One direction's limit, shared by every transfer going that way.
pub(crate) struct Limiter {
    /// kbps; `None` is unlimited, `Some(0)` paused.
    limit: watch::Sender<Option<u32>>,
    /// Locked while waiting for tokens: tokio's mutex is first come, first served, so
    /// transfers take turns.
    bucket: Mutex<Bucket>,
}

struct Bucket {
    /// Bytes that may go now. Negative after a piece: the next one waits until it's repaid.
    tokens: f64,
    refilled: Instant,
}

impl Default for Limiter {
    fn default() -> Self {
        Self {
            limit: watch::Sender::new(None),
            bucket: Mutex::new(Bucket { tokens: 0.0, refilled: Instant::now() }),
        }
    }
}

impl Limiter {
    /// Takes effect on transfers already waiting.
    pub(crate) fn set(&self, kbps: Option<u32>) {
        self.limit.send_replace(kbps);
    }

    /// How many bytes to move at a time under the current limit.
    pub(crate) fn piece_len(&self) -> usize {
        match *self.limit.borrow() {
            None => MAX_PIECE,
            Some(kbps) => {
                let bytes = kbps_to_bytes_per_sec(kbps) as f64 * PIECE.as_secs_f64();
                (bytes as usize).clamp(MIN_PIECE, MAX_PIECE)
            }
        }
    }

    /// Wait while paused.
    pub(crate) async fn resumed(&self) {
        // The sender lives in `self`, so this can't fail.
        let _ = self.limit.subscribe().wait_for(|limit| *limit != Some(0)).await;
    }

    /// Wait until `bytes` may go. Dropping the future takes nothing.
    pub(crate) async fn acquire(&self, bytes: usize) {
        let mut limit = self.limit.subscribe();
        if limit.borrow().is_none() {
            return;
        }
        let mut bucket = self.bucket.lock().await;
        loop {
            let Some(kbps) = *limit.borrow_and_update() else { return };
            if kbps == 0 {
                let _ = limit.changed().await;
                continue;
            }
            let rate = kbps_to_bytes_per_sec(kbps) as f64;
            let now = Instant::now();
            let earned = rate * (now - bucket.refilled).as_secs_f64();
            bucket.tokens = (bucket.tokens + earned).min(rate * PIECE.as_secs_f64());
            bucket.refilled = now;
            if bucket.tokens >= 0.0 {
                bucket.tokens -= bytes as f64;
                return;
            }
            let wait = Duration::from_secs_f64(-bucket.tokens / rate);
            tokio::select! {
                _ = tokio::time::sleep(wait) => {}
                _ = limit.changed() => {}
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;

    const SECOND: Duration = Duration::from_secs(1);

    #[tokio::test(start_paused = true)]
    async fn holds_all_transfers_together_to_the_rate() {
        let limiter = Arc::new(Limiter::default());
        limiter.set(Some(400)); // 50 KB/s
        let start = Instant::now();
        let tasks: Vec<_> = (0..4)
            .map(|_| {
                let limiter = limiter.clone();
                tokio::spawn(async move {
                    for _ in 0..25 {
                        limiter.acquire(1_000).await;
                    }
                    Instant::now()
                })
            })
            .collect();
        let mut ends = Vec::new();
        for t in tasks {
            ends.push(t.await.unwrap() - start);
        }
        // 100 KB in all: 2 s, give or take the burst. Nobody is left behind.
        assert!(ends.iter().all(|e| *e > SECOND * 18 / 10 && *e < SECOND * 22 / 10), "{ends:?}");
    }

    #[tokio::test(start_paused = true)]
    async fn changes_apply_to_waiting_transfers() {
        let limiter = Arc::new(Limiter::default());
        limiter.acquire(usize::MAX).await; // no limit
        limiter.resumed().await;

        limiter.set(Some(0));
        let waiting = tokio::spawn({
            let limiter = limiter.clone();
            async move {
                limiter.resumed().await;
                limiter.acquire(1_000_000).await;
                limiter.acquire(1).await;
            }
        });
        tokio::time::sleep(SECOND * 3600).await;
        assert!(!waiting.is_finished(), "a paused transfer went on");
        // The first piece leaves a debt of 1000 s at this rate...
        limiter.set(Some(8));
        tokio::time::sleep(SECOND * 500).await;
        assert!(!waiting.is_finished());
        // ...which lifting the limit forgives at once.
        limiter.set(None);
        tokio::time::timeout(SECOND, waiting).await.unwrap().unwrap();
    }

    #[test]
    fn pieces_follow_the_limit() {
        let limiter = Limiter::default();
        assert_eq!(limiter.piece_len(), MAX_PIECE);
        for (kbps, piece) in [(0, MIN_PIECE), (1, MIN_PIECE), (400, 2_500), (u32::MAX, MAX_PIECE)] {
            limiter.set(Some(kbps));
            assert_eq!(limiter.piece_len(), piece);
        }
    }
}
