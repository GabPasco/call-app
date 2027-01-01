//! Token bucket that holds attachment traffic to a rate which can change, or drop to
//! zero (pause), while transfers are running.

use std::sync::{Mutex, MutexGuard};
use std::time::Duration;

use tokio::sync::watch;
use tokio::time::Instant;

use crate::rate_cap::kbps_to_bytes_per_sec;

/// Transfers move data in pieces worth this long at the current limit, so traffic stays
/// smooth and voice packets never wait behind a burst.
const PIECE: Duration = Duration::from_millis(50);
/// Bounds for a piece: not all header, and a fixed buffer when there is no limit.
const MIN_PIECE: usize = 512;
pub(crate) const MAX_PIECE: usize = 16 * 1024;

/// One direction's limit, shared by every transfer going that way.
///
/// Transfers reserve their place under a short lock and wait outside it, so one that is
/// stuck elsewhere (on a peer that doesn't read, say) never holds up the others.
pub(crate) struct Limiter {
    /// kbps; `None` is unlimited, `Some(0)` paused. Changed only with `bucket` locked.
    limit: watch::Sender<Option<u32>>,
    bucket: Mutex<Bucket>,
}

/// Running totals in bytes. A reservation may go once `earned` reaches what had been
/// reserved before it: first come, first served.
struct Bucket {
    reserved: f64,
    earned: f64,
    /// When `earned` was last brought up to date.
    settled: Instant,
}

impl Bucket {
    /// Credit the time since the last call at `limit`, which was in force all along.
    fn settle(&mut self, limit: Option<u32>) {
        let now = Instant::now();
        let elapsed = (now - self.settled).as_secs_f64();
        self.settled = now;
        self.earned = match limit {
            // Everyone goes at once; nothing stays owed.
            None => self.reserved,
            Some(0) => self.earned,
            Some(kbps) => {
                let rate = kbps_to_bytes_per_sec(kbps) as f64;
                // An idle bucket saves up one piece at most.
                (self.earned + rate * elapsed).min(self.reserved + rate * PIECE.as_secs_f64())
            }
        };
    }
}

/// A place in the queue, given back if the wait is abandoned.
struct Reservation<'a> {
    limiter: &'a Limiter,
    bytes: f64,
    used: bool,
}

impl Drop for Reservation<'_> {
    fn drop(&mut self) {
        if !self.used {
            self.limiter.bucket().earned += self.bytes;
        }
    }
}

impl Default for Limiter {
    fn default() -> Self {
        Self {
            limit: watch::Sender::new(None),
            bucket: Mutex::new(Bucket { reserved: 0.0, earned: 0.0, settled: Instant::now() }),
        }
    }
}

impl Limiter {
    /// Takes effect on transfers already waiting.
    pub(crate) fn set(&self, kbps: Option<u32>) {
        let mut bucket = self.bucket();
        bucket.settle(*self.limit.borrow());
        self.limit.send_replace(kbps);
    }

    fn bucket(&self) -> MutexGuard<'_, Bucket> {
        self.bucket.lock().expect("poisoned")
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
        let bytes = bytes as f64;
        let turn = {
            let mut bucket = self.bucket();
            bucket.settle(*limit.borrow_and_update());
            let turn = bucket.reserved;
            bucket.reserved += bytes;
            turn
        };
        let mut reservation = Reservation { limiter: self, bytes, used: false };
        loop {
            let wait = {
                let mut bucket = self.bucket();
                let now = *limit.borrow_and_update();
                bucket.settle(now);
                match now {
                    None => break,
                    Some(0) => None, // paused, even with credit left
                    _ if bucket.earned >= turn => break,
                    Some(kbps) => {
                        let rate = kbps_to_bytes_per_sec(kbps) as f64;
                        Some(Duration::from_secs_f64((turn - bucket.earned) / rate))
                    }
                }
            };
            let waited = async {
                match wait {
                    Some(wait) => tokio::time::sleep(wait).await,
                    None => std::future::pending().await,
                }
            };
            tokio::select! {
                _ = waited => {}
                _ = limit.changed() => {}
            }
        }
        reservation.used = true;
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

    /// A transfer that is not being polled, or gives up, doesn't cost the others more
    /// than its own piece.
    #[tokio::test(start_paused = true)]
    async fn a_stuck_or_cancelled_transfer_does_not_block_others() {
        for resume in [Some(8), None] {
            let limiter = Limiter::default();
            limiter.set(Some(0));
            let mut stuck = Box::pin(async {
                limiter.acquire(1_000).await;
                limiter.acquire(1_000).await;
            });
            let mut cancelled = Box::pin(async {
                limiter.acquire(1).await;
                limiter.acquire(1_000_000).await;
            });
            assert!(!poll_once(stuck.as_mut()).await && !poll_once(cancelled.as_mut()).await);
            limiter.set(Some(8)); // 1 KB/s
            tokio::time::sleep(SECOND * 2).await;
            assert!(!poll_once(cancelled.as_mut()).await, "a megabyte went at once");
            drop(cancelled);
            limiter.set(Some(0));
            limiter.set(resume);
            tokio::time::timeout(SECOND * 5, async {
                limiter.acquire(1_000).await;
                limiter.acquire(1_000).await;
            })
            .await
            .expect("blocked by a transfer that isn't moving");
            drop(stuck);
        }
    }

    /// Poll a future once; whether it finished.
    async fn poll_once(mut fut: std::pin::Pin<&mut impl Future<Output = ()>>) -> bool {
        std::future::poll_fn(|cx| std::task::Poll::Ready(fut.as_mut().poll(cx).is_ready())).await
    }

    /// Time spent paused isn't credited to the transfers that waited through it.
    #[tokio::test(start_paused = true)]
    async fn a_long_pause_leaves_no_burst() {
        let limiter = Limiter::default();
        limiter.set(Some(8)); // 1 KB/s
        limiter.acquire(1_000).await;
        limiter.set(Some(0));
        tokio::time::sleep(SECOND * 3600).await;
        limiter.set(Some(8));
        let start = Instant::now();
        for _ in 0..3 {
            limiter.acquire(1_000).await;
        }
        assert!(start.elapsed() > SECOND * 28 / 10, "{:?}", start.elapsed());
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
