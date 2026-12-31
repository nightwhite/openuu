//! The ICE servers a host gets from the service, kept for as long as their TURN credentials last.
//! Times are seconds of the wall clock, as the expiry of the credentials is: an `Instant` stands still
//! while the Mac sleeps.

use std::future::Future;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::task::JoinHandle;
use tokio::time::Instant;
use webrtc::ice_transport::ice_server::RTCIceServer;

use super::IceFetchError;

/// How long an answer without TURN credentials that expire is kept.
pub(super) const WITHOUT_EXPIRY: Duration = Duration::from_secs(5 * 60);
/// Credentials that run out sooner than this are not used: a session's start can take as long.
pub(super) const MARGIN: Duration = Duration::from_secs(120);
/// The answer is fetched again this long before it runs out.
pub(super) const REFRESH_LEAD: Duration = Duration::from_secs(30);
/// A fetch that failed is tried again no sooner than this.
pub(super) const RETRY_EVERY: Duration = Duration::from_secs(10);
/// After a background fetch fails, no other starts for this long. A hello that finds no answer starts one, and any
/// device can send a hello, so a service that keeps failing is asked at most this often.
pub(super) const FETCH_EVERY: Duration = Duration::from_secs(1);

/// How long an answer given at `now_unix` is kept: the TURN credentials last until the expiry at
/// the start of their username, less the margin.
pub(super) fn kept_for(servers: &[RTCIceServer], now_unix: u64) -> Duration {
    servers
        .iter()
        .filter(|server| server.urls.iter().any(|url| url.starts_with("turn")))
        .map(|server| match expiry_of(&server.username) {
            Some(expiry) => Duration::from_secs(expiry.saturating_sub(now_unix)),
            None => WITHOUT_EXPIRY,
        })
        .min()
        .unwrap_or(WITHOUT_EXPIRY)
        .saturating_sub(MARGIN)
}

/// The expiry, in unix seconds, that starts the username of TURN credentials.
fn expiry_of(username: &str) -> Option<u64> {
    username.split(':').next()?.parse().ok()
}

fn keep(slot: &Mutex<Option<Kept>>, servers: &[RTCIceServer], now: u64) {
    *slot.lock().unwrap() = Some(Kept {
        servers: servers.to_vec(),
        until: now + kept_for(servers, now).as_secs(),
    });
}

#[derive(Default)]
pub(super) struct IceCache {
    kept: Arc<Mutex<Option<Kept>>>,
    fetching: Option<JoinHandle<Result<Vec<RTCIceServer>, IceFetchError>>>,
    attempted: Option<u64>,
    /// When a background fetch last failed.
    failed: Arc<Mutex<Option<Instant>>>,
}

struct Kept {
    servers: Vec<RTCIceServer>,
    until: u64,
}

impl IceCache {
    fn fresh(&self, now: u64) -> Option<Vec<RTCIceServer>> {
        let kept = self.kept.lock().unwrap();
        kept.as_ref()
            .filter(|kept| now < kept.until)
            .map(|kept| kept.servers.clone())
    }

    pub(super) fn has_fresh(&self, now: u64) -> bool {
        self.kept
            .lock()
            .unwrap()
            .as_ref()
            .is_some_and(|kept| now < kept.until)
    }

    fn fetch_in_flight(&self) -> bool {
        self.fetching
            .as_ref()
            .is_some_and(|handle| !handle.is_finished())
    }

    /// The ICE servers for an offer at `now`: the kept answer while it lasts, else the answer of a
    /// fetch in flight, else a fetch made now. An answer that comes is kept.
    pub(super) async fn servers<F, Fut>(
        &mut self,
        now: u64,
        fetch: F,
    ) -> Result<Vec<RTCIceServer>, IceFetchError>
    where
        F: FnOnce() -> Fut,
        Fut: Future<Output = Result<Vec<RTCIceServer>, IceFetchError>>,
    {
        if let Some(servers) = self.fresh(now) {
            return Ok(servers);
        }
        self.attempted = Some(now);
        // A fetch that has ended says nothing about now: it failed, or its answer has run out.
        let in_flight = self.fetching.take().filter(|fetch| !fetch.is_finished());
        match in_flight {
            Some(handle) => handle
                .await
                .unwrap_or_else(|err| Err(IceFetchError::Other(err.into()))),
            None => {
                let result = fetch().await;
                if let Ok(servers) = &result {
                    keep(&self.kept, servers, now);
                }
                result
            }
        }
    }

    /// Fetches in the background, unless a fetch is already in flight or one failed within `FETCH_EVERY`. The answer
    /// is kept.
    pub(super) fn prefetch<F, Fut>(&mut self, now: u64, fetch: F)
    where
        F: FnOnce() -> Fut + Send + 'static,
        Fut: Future<Output = Result<Vec<RTCIceServer>, IceFetchError>> + Send + 'static,
    {
        let recently_failed = self
            .failed
            .lock()
            .unwrap()
            .is_some_and(|at| at.elapsed() < FETCH_EVERY);
        if self.fetch_in_flight() || recently_failed {
            return;
        }
        self.attempted = Some(now);
        let kept = Arc::clone(&self.kept);
        let failed = Arc::clone(&self.failed);
        self.fetching = Some(tokio::spawn(async move {
            let result = fetch().await;
            match &result {
                Ok(servers) => keep(&kept, servers, now),
                Err(err) => {
                    *failed.lock().unwrap() = Some(Instant::now());
                    eprintln!("[openuu-hostd] ice-config fetch failed: {err:?}");
                }
            }
            result
        }));
    }

    /// Whether the kept answer is to be fetched again now, in the background: shortly before it runs
    /// out, and after an attempt that failed no sooner than `RETRY_EVERY`.
    pub(super) fn is_due(&self, now: u64) -> bool {
        if self.fetch_in_flight() {
            return false;
        }
        let runs_out = match self.kept.lock().unwrap().as_ref() {
            Some(kept) => now + REFRESH_LEAD.as_secs() >= kept.until,
            None => return false,
        };
        runs_out
            && self
                .attempted
                .is_none_or(|attempted| now >= attempted + RETRY_EVERY.as_secs())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn turn(username: &str) -> RTCIceServer {
        RTCIceServer {
            urls: vec!["turn:turn.example:3478?transport=udp".into()],
            username: username.into(),
            credential: "c".into(),
        }
    }

    #[test]
    fn the_credentials_last_until_the_expiry_at_the_start_of_the_username() {
        let servers = [turn("1700003600:host-1")];
        assert_eq!(
            kept_for(&servers, 1_700_000_000),
            Duration::from_secs(3_600 - 120)
        );
    }

    #[tokio::test]
    async fn the_answer_is_asked_for_again_shortly_before_it_runs_out() {
        const NOW: u64 = 1_700_000_000;
        let mut cache = IceCache::default();
        assert!(!cache.is_due(NOW), "nothing is kept yet");
        let answer = || async { Ok(vec![turn("1700003600:host-1")]) };
        cache.servers(NOW, answer).await.unwrap();
        // It is kept until 120 s before the credentials expire, and is due 30 s before that.
        assert!(!cache.is_due(NOW + 3_449));
        assert!(cache.is_due(NOW + 3_450));
        cache.prefetch(NOW + 3_450, || async {
            Err(IceFetchError::Other(anyhow::anyhow!("no network")))
        });
        while cache.fetch_in_flight() {
            tokio::task::yield_now().await;
        }
        assert!(
            !cache.is_due(NOW + 3_459),
            "a failed attempt is not repeated at once"
        );
        assert!(cache.is_due(NOW + 3_460));
    }

    #[test]
    fn without_an_expiry_the_answer_is_kept_five_minutes_less_the_margin() {
        assert_eq!(
            kept_for(&[turn("host-1")], 1_700_000_000),
            WITHOUT_EXPIRY - MARGIN
        );
        let stun_only = [RTCIceServer {
            urls: vec!["stun:stun.example:3478".into()],
            ..Default::default()
        }];
        assert_eq!(kept_for(&stun_only, 1_700_000_000), WITHOUT_EXPIRY - MARGIN);
    }

    #[test]
    fn credentials_that_run_out_within_the_margin_are_not_kept() {
        assert_eq!(
            kept_for(&[turn("1700000100:host-1")], 1_700_000_000),
            Duration::ZERO
        );
    }
}

#[cfg(test)]
mod service_tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::{SystemTime, UNIX_EPOCH};

    use serde_json::json;

    use super::super::fetch_ice_servers_with_client;
    use super::*;

    /// A service that counts the ice-config requests it gets, and gives TURN credentials that last an hour.
    async fn counting_service() -> (String, Arc<AtomicUsize>) {
        let asked = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&asked);
        let app = axum::Router::new().route(
            "/v1/ice-config",
            axum::routing::get(move || {
                counter.fetch_add(1, Ordering::SeqCst);
                async move {
                    let now = SystemTime::now()
                        .duration_since(UNIX_EPOCH)
                        .unwrap()
                        .as_secs();
                    axum::Json(json!({
                        "stun": [],
                        "turn": [{
                            "urls": ["turn:turn.example:3478?transport=udp"],
                            "username": format!("{}:host-1", now + 3600),
                            "credential": "c",
                            "ttl_secs": 3600
                        }]
                    }))
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        (format!("ws://{addr}/ws"), asked)
    }

    fn now_unix() -> u64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs()
    }

    #[tokio::test]
    async fn an_answer_is_fetched_once_while_its_credentials_last() {
        let (signal_url, asked) = counting_service().await;
        let client = reqwest::Client::new();
        let mut cache = IceCache::default();
        let now = now_unix();
        for _ in 0..3 {
            let servers = cache
                .servers(now, || {
                    fetch_ice_servers_with_client(&client, &signal_url, "host-1", None)
                })
                .await
                .unwrap();
            assert_eq!(servers.len(), 1);
        }
        assert_eq!(asked.load(Ordering::SeqCst), 1);
        // Once the credentials are due, the next offer asks again.
        let later = now + 3_500;
        cache
            .servers(later, || {
                fetch_ice_servers_with_client(&client, &signal_url, "host-1", None)
            })
            .await
            .unwrap();
        assert_eq!(asked.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn an_offer_takes_the_answer_of_a_fetch_in_flight_instead_of_asking_again() {
        let (signal_url, asked) = counting_service().await;
        let client = reqwest::Client::new();
        let mut cache = IceCache::default();
        let now = now_unix();
        cache.prefetch(now, move || async move {
            fetch_ice_servers_with_client(&client, &signal_url, "host-1", None).await
        });
        let servers = cache
            .servers(now, || async {
                Err(IceFetchError::Other(anyhow::anyhow!("asked again")))
            })
            .await
            .unwrap();
        assert_eq!(servers.len(), 1);
        assert_eq!(asked.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn an_offer_after_a_fetch_that_failed_asks_again() {
        let (signal_url, asked) = counting_service().await;
        let client = reqwest::Client::new();
        let mut cache = IceCache::default();
        cache.prefetch(now_unix(), || async {
            Err(IceFetchError::Other(anyhow::anyhow!("no network")))
        });
        while cache.fetch_in_flight() {
            tokio::task::yield_now().await;
        }
        let servers = cache
            .servers(now_unix(), || {
                fetch_ice_servers_with_client(&client, &signal_url, "host-1", None)
            })
            .await
            .unwrap();
        assert_eq!(servers.len(), 1);
        assert_eq!(asked.load(Ordering::SeqCst), 1);
    }

    /// Hellos that find no answer ask in the background, one after another as each fails: the service is asked
    /// once, and again only a second later.
    #[tokio::test(start_paused = true)]
    async fn hellos_ask_a_failing_service_at_most_once_a_second() {
        let asked = Arc::new(AtomicUsize::new(0));
        let mut cache = IceCache::default();
        let hello = |cache: &mut IceCache| {
            let asked = Arc::clone(&asked);
            cache.prefetch(now_unix(), move || async move {
                asked.fetch_add(1, Ordering::SeqCst);
                Err(IceFetchError::Other(anyhow::anyhow!("the service is down")))
            });
        };
        for _ in 0..5 {
            hello(&mut cache);
            while cache.fetch_in_flight() {
                tokio::task::yield_now().await;
            }
        }
        assert_eq!(asked.load(Ordering::SeqCst), 1);
        tokio::time::sleep(Duration::from_secs(1)).await;
        hello(&mut cache);
        while cache.fetch_in_flight() {
            tokio::task::yield_now().await;
        }
        assert_eq!(asked.load(Ordering::SeqCst), 2);
    }
}
