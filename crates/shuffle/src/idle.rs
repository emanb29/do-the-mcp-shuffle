//! Idle exit for auto-spawned daemons: exit after a period with no Clients.

use std::time::Duration;

use tokio::sync::watch;

/// Counts live Client connections.
#[derive(Debug, Clone)]
pub struct Connections {
    count: watch::Sender<usize>,
}

/// Held for the life of one connection.
#[derive(Debug)]
pub struct ConnectionGuard {
    count: watch::Sender<usize>,
}

impl Drop for ConnectionGuard {
    fn drop(&mut self) {
        self.count.send_modify(|n| *n = n.saturating_sub(1));
    }
}

impl Default for Connections {
    fn default() -> Self {
        Self {
            count: watch::channel(0).0,
        }
    }
}

impl Connections {
    pub fn open(&self) -> ConnectionGuard {
        self.count.send_modify(|n| *n += 1);
        ConnectionGuard {
            count: self.count.clone(),
        }
    }

    #[cfg(test)]
    pub fn active(&self) -> usize {
        *self.count.borrow()
    }

    /// Resolves once there have been no connections for `idle` without a break.
    pub async fn idle_for(&self, idle: Duration) {
        let mut rx = self.count.subscribe();
        loop {
            while *rx.borrow_and_update() > 0 {
                if rx.changed().await.is_err() {
                    return;
                }
            }
            tokio::select! {
                () = tokio::time::sleep(idle) => return,
                r = rx.changed() => if r.is_err() { return },
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn idle_timer_restarts_when_a_client_comes_and_goes() {
        let c = Connections::default();
        let start = tokio::time::Instant::now();
        let waiter = tokio::spawn({
            let c = c.clone();
            async move { c.idle_for(Duration::from_secs(60)).await }
        });

        tokio::time::sleep(Duration::from_secs(30)).await;
        let guard = c.open();
        assert_eq!(c.active(), 1);
        tokio::time::sleep(Duration::from_secs(100)).await;
        assert!(!waiter.is_finished(), "a live client keeps the daemon up");
        drop(guard);

        waiter.await.unwrap();
        assert_eq!(start.elapsed(), Duration::from_secs(190));
    }
}
