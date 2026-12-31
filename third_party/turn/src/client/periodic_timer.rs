#[cfg(test)]
mod periodic_timer_test;

use std::sync::Arc;

use async_trait::async_trait;
use tokio::sync::{mpsc, Mutex};
use tokio::time::Duration;

#[derive(Default, Debug, Copy, Clone, PartialEq, Eq)]
pub enum TimerIdRefresh {
    #[default]
    Alloc,
    Perms,
}

/// `PeriodicTimerTimeoutHandler` is a handler called on timeout. The timer does not lock it, so it
/// keeps its own state behind locks, which it holds only briefly. It returns when it is to be called
/// next, or None for the usual interval.
#[async_trait]
pub trait PeriodicTimerTimeoutHandler {
    async fn on_timeout(&self, id: TimerIdRefresh) -> Option<Duration>;
}

/// `PeriodicTimer` is a periodic timer.
#[derive(Default)]
pub struct PeriodicTimer {
    id: TimerIdRefresh,
    interval: Duration,
    close_tx: Mutex<Option<mpsc::Sender<()>>>,
}

impl PeriodicTimer {
    /// create a new [`PeriodicTimer`].
    pub fn new(id: TimerIdRefresh, interval: Duration) -> Self {
        PeriodicTimer {
            id,
            interval,
            close_tx: Mutex::new(None),
        }
    }

    /// Starts the timer.
    pub async fn start<T: 'static + PeriodicTimerTimeoutHandler + Send + Sync>(
        &self,
        timeout_handler: Arc<T>,
    ) -> bool {
        // this is a noop if the timer is always running
        {
            let close_tx = self.close_tx.lock().await;
            if close_tx.is_some() {
                return false;
            }
        }

        let (close_tx, mut close_rx) = mpsc::channel(1);
        let interval = self.interval;
        let id = self.id;

        tokio::spawn(async move {
            let mut wait = interval;
            loop {
                let timer = tokio::time::sleep(wait);
                tokio::pin!(timer);

                tokio::select! {
                    _ = timer.as_mut() => {
                        wait = timeout_handler.on_timeout(id).await.unwrap_or(interval);
                    }
                    _ = close_rx.recv() => break,
                }
            }
        });

        {
            let mut close = self.close_tx.lock().await;
            *close = Some(close_tx);
        }

        true
    }

    /// Stops the timer.
    pub async fn stop(&self) {
        let mut close_tx = self.close_tx.lock().await;
        close_tx.take();
    }

    /// Tests if the timer is running.
    /// Debug purpose only.
    pub async fn is_running(&self) -> bool {
        let close_tx = self.close_tx.lock().await;
        close_tx.is_some()
    }
}
