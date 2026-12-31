//! One idle signaling socket to the service, opened while the app sees a paired Mac online, so that a
//! connect can send its hello at once. It carries nothing until a connect takes it.

use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use futures_util::{SinkExt as _, StreamExt as _};
use openuu_core::service::ServiceSettings;
use tokio::sync::{mpsc, oneshot};
use tokio::time::{interval_at, sleep};
use tokio_tungstenite::tungstenite::Message;

use crate::awake;
use crate::client::{SignalSocket, open_signal, spawn_background};

/// The service closes a socket that is silent for 50 s, so it is pinged well before that.
const PING_EVERY: Duration = Duration::from_secs(15);
/// With no status poll for this long the app is not looking at its Macs, and the socket goes.
const LAPSE_AFTER: Duration = Duration::from_secs(60);
const RETRY_EVERY: Duration = Duration::from_secs(5);

type Order = oneshot::Sender<Option<SignalSocket>>;

struct Slot {
    key: String,
    seen: Arc<Mutex<Instant>>,
    orders: mpsc::UnboundedSender<Order>,
}

static SLOT: Mutex<Option<Slot>> = Mutex::new(None);

fn slot() -> std::sync::MutexGuard<'static, Option<Slot>> {
    SLOT.lock().unwrap_or_else(PoisonError::into_inner)
}

fn key_of(profile: &ServiceSettings) -> String {
    format!("{}\n{}", profile.signal_url, profile.service_key)
}

fn lapsed(seen: &Mutex<Instant>) -> bool {
    seen.lock()
        .unwrap_or_else(PoisonError::into_inner)
        .elapsed()
        > LAPSE_AFTER
}

/// Called on every status poll that finds a paired Mac online. At most one socket exists, and one
/// for the same service is only ever replaced once it has stopped.
pub(crate) fn keep(profile: &ServiceSettings) {
    let key = key_of(profile);
    let mut slot = slot();
    if let Some(current) = slot
        .as_ref()
        .filter(|s| s.key == key && !s.orders.is_closed())
    {
        *current.seen.lock().unwrap_or_else(PoisonError::into_inner) = Instant::now();
        return;
    }
    let seen = Arc::new(Mutex::new(Instant::now()));
    let (orders, taken) = mpsc::unbounded_channel();
    spawn_background(run(profile.clone(), Arc::clone(&seen), taken));
    *slot = Some(Slot { key, seen, orders });
}

/// The idle socket for this service, if one is ready. Otherwise None, and the caller opens its own.
pub(crate) async fn take(profile: &ServiceSettings) -> Option<SignalSocket> {
    let key = key_of(profile);
    let (reply, socket) = oneshot::channel();
    {
        let slot = slot();
        let current = slot.as_ref().filter(|s| s.key == key)?;
        current.orders.send(reply).ok()?;
    }
    socket.await.ok().flatten()
}

async fn run(
    profile: ServiceSettings,
    seen: Arc<Mutex<Instant>>,
    mut orders: mpsc::UnboundedReceiver<Order>,
) {
    loop {
        if lapsed(&seen) {
            return;
        }
        let opened = tokio::select! {
            opened = open_signal(&profile.signal_url, Some(&profile)) => Some(opened),
            order = orders.recv() => match order {
                Some(reply) => {
                    let _ = reply.send(None);
                    None
                }
                None => return,
            },
        };
        let Some(opened) = opened else {
            continue;
        };
        let Ok(socket) = opened else {
            if !pause(&mut orders).await {
                return;
            }
            continue;
        };
        match idle(socket, &seen, &mut orders).await {
            Idle::Stop => return,
            Idle::Taken => {}
            Idle::Dead => {
                if !pause(&mut orders).await {
                    return;
                }
            }
        }
    }
}

enum Idle {
    Stop,
    Taken,
    Dead,
}

/// Keeps `socket` alive until a connect takes it, it dies, or the app stops looking at its Macs.
async fn idle(
    mut socket: SignalSocket,
    seen: &Mutex<Instant>,
    orders: &mut mpsc::UnboundedReceiver<Order>,
) -> Idle {
    let mut ping = interval_at(tokio::time::Instant::now() + PING_EVERY, PING_EVERY);
    let mut awaiting_pong = false;
    let mut heard = awake::now();
    loop {
        tokio::select! {
            order = orders.recv() => {
                return match order {
                    Some(reply) if may_be_open(heard, awake::now()) => {
                        let _ = reply.send(Some(socket));
                        Idle::Taken
                    }
                    Some(reply) => {
                        let _ = reply.send(None);
                        Idle::Dead
                    }
                    None => Idle::Stop,
                };
            }
            frame = socket.next() => {
                heard = awake::now();
                match frame {
                    Some(Ok(Message::Pong(_))) => awaiting_pong = false,
                    Some(Ok(_)) => {}
                    _ => return Idle::Dead,
                }
            }
            _ = ping.tick() => {
                if lapsed(seen) {
                    return Idle::Stop;
                }
                if awaiting_pong || !may_be_open(heard, awake::now()) {
                    return Idle::Dead;
                }
                if socket.send(Message::Ping(Default::default())).await.is_err() {
                    return Idle::Dead;
                }
                awaiting_pong = true;
            }
        }
    }
}

/// Whether a socket that was last heard at `heard` can still be open: every ping is answered. The clock
/// goes on while this Mac sleeps, and the network drops the socket meanwhile.
fn may_be_open(heard: Duration, now: Duration) -> bool {
    awake::fresh(heard, now, 2 * PING_EVERY)
}

/// Waits before the next try, still answering takes with none. False once the slot is gone.
async fn pause(orders: &mut mpsc::UnboundedReceiver<Order>) -> bool {
    let wait = sleep(RETRY_EVERY);
    tokio::pin!(wait);
    loop {
        tokio::select! {
            () = &mut wait => return true,
            order = orders.recv() => match order {
                Some(reply) => {
                    let _ = reply.send(None);
                }
                None => return false,
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The service answers every ping. What was not answered while this Mac slept is only seen by the clock.
    #[test]
    fn a_socket_not_heard_for_two_pings_is_not_given_out() {
        let heard = awake::now();
        let after = |seconds| heard + Duration::from_secs(seconds);
        assert!(may_be_open(heard, heard));
        assert!(may_be_open(heard, after(16)));
        assert!(!may_be_open(heard, after(30)));
        assert!(!may_be_open(heard, after(3600)));
    }

    /// A clock that reads earlier than the last hearing has not passed anything: the socket is not trusted.
    #[test]
    fn a_socket_read_before_it_was_heard_is_not_given_out() {
        let heard = Duration::from_secs(1000);
        assert!(!may_be_open(heard, heard - Duration::from_secs(5)));
    }
}
