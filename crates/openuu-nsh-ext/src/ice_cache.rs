//! The ICE answer of the service, kept for as long as its TURN credentials last, and the HTTP client
//! that fetches it. One client serves the whole process, so connections are reused.

use std::collections::BTreeMap;
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use openuu_core::service::{SERVICE_KEY_HEADER, ServiceSettings};
use serde::Deserialize;
use webrtc::ice_transport::ice_server::RTCIceServer;

use crate::awake;
use crate::client::ws_to_http_url;

/// A credential is not handed out in its last minute: a connect that reaches for the relay after
/// its first try must still find it valid.
const RELAY_MARGIN: Duration = Duration::from_secs(60);
/// An answer without TURN credentials is kept this long.
const WITHOUT_CREDENTIALS: Duration = Duration::from_secs(300);

#[derive(Debug, Clone)]
pub(crate) struct IceBundle {
    pub all_servers: Vec<RTCIceServer>,
    pub relay_servers: Vec<RTCIceServer>,
}

#[derive(Debug, Deserialize)]
pub(crate) struct IceConfigPayload {
    stun: Vec<String>,
    turn: Vec<TurnServerPayload>,
}

#[derive(Debug, Deserialize)]
struct TurnServerPayload {
    urls: Vec<String>,
    username: String,
    credential: String,
}

impl IceConfigPayload {
    pub(crate) fn into_bundle(self) -> IceBundle {
        let mut all_servers = Vec::new();
        let mut relay_servers = Vec::new();
        if !self.stun.is_empty() {
            all_servers.push(RTCIceServer {
                urls: self.stun,
                ..Default::default()
            });
        }
        for t in self.turn {
            let entry = RTCIceServer {
                urls: t.urls,
                username: t.username,
                credential: t.credential,
            };
            all_servers.push(entry.clone());
            relay_servers.push(entry);
        }
        IceBundle {
            all_servers,
            relay_servers,
        }
    }
}

/// The one HTTP client of the process. Redirects are not followed, as the ICE answer never redirects.
pub(crate) fn client() -> &'static reqwest::Client {
    static CLIENT: std::sync::OnceLock<reqwest::Client> = std::sync::OnceLock::new();
    CLIENT.get_or_init(|| {
        reqwest::Client::builder()
            .timeout(Duration::from_secs(10))
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .expect("openuu HTTP client")
    })
}

/// The ICE answer for a connect: the kept one while it is usable, else a new one from the service,
/// which is kept. The flag says which of the two it was.
pub(crate) async fn resolve(
    key: &Key,
    signal_url: &str,
    bearer_token: Option<&str>,
    service: Option<&ServiceSettings>,
) -> anyhow::Result<(IceBundle, bool)> {
    if let Some(bundle) = kept(key) {
        return Ok((bundle, true));
    }
    let bundle = fetch(
        signal_url,
        &key.host_id,
        &key.device_id,
        bearer_token,
        service,
    )
    .await?;
    keep(key.clone(), &bundle);
    Ok((bundle, false))
}

/// Asks the service for its ICE answer for `host_id`, as `device_id`.
async fn fetch(
    signal_url: &str,
    host_id: &str,
    device_id: &str,
    bearer_token: Option<&str>,
    service: Option<&ServiceSettings>,
) -> anyhow::Result<IceBundle> {
    let query: Vec<(&str, &str)> = if bearer_token.is_some() {
        vec![("user", device_id)]
    } else {
        vec![("user", device_id), ("host_id", host_id)]
    };
    let url =
        ws_to_http_url(signal_url, "/v1/ice-config", &query).map_err(|e| anyhow::anyhow!(e))?;
    let admission = service.map(crate::service::admission_header).transpose()?;
    let send = || {
        let mut req = client().get(url.clone()).timeout(Duration::from_secs(5));
        if let Some(value) = &admission {
            req = req.header(SERVICE_KEY_HEADER, value.clone());
        }
        if let Some(token) = bearer_token {
            req = req.bearer_auth(token);
        }
        req.send()
    };
    // A pooled connection the network has dropped fails its first try and nothing else: a new one
    // costs what it would have, and says nothing of the old.
    let response = match send().await {
        Err(err) if err.status().is_none() => send().await,
        result => result,
    }?;
    let payload: IceConfigPayload = response.error_for_status()?.json().await?;
    Ok(payload.into_bundle())
}

/// How long `bundle` may be used, judged by the expiry at the start of its TURN usernames.
pub(crate) fn keep_for(bundle: &IceBundle, now_unix: u64) -> Duration {
    if bundle.relay_servers.is_empty() {
        return WITHOUT_CREDENTIALS;
    }
    let mut earliest = u64::MAX;
    for server in &bundle.relay_servers {
        let expiry = server
            .username
            .split(':')
            .next()
            .and_then(|expiry| expiry.parse::<u64>().ok());
        let Some(expiry) = expiry else {
            return WITHOUT_CREDENTIALS;
        };
        earliest = earliest.min(expiry);
    }
    let usable_until = earliest.saturating_sub(RELAY_MARGIN.as_secs());
    Duration::from_secs(usable_until.saturating_sub(now_unix))
}

/// Which answer is meant: the service, the host and the device it was asked for.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct Key {
    pub signal_url: String,
    pub service_key: String,
    pub host_id: String,
    pub device_id: String,
}

struct Kept {
    /// When it was kept, and how long it may be used, on the clock that goes on while this Mac sleeps.
    since: Duration,
    lasts: Duration,
    bundle: IceBundle,
}

static KEPT: Mutex<BTreeMap<Key, Kept>> = Mutex::new(BTreeMap::new());

fn kept_map() -> std::sync::MutexGuard<'static, BTreeMap<Key, Kept>> {
    KEPT.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The kept answer for `key`, if it is still usable.
pub(crate) fn kept(key: &Key) -> Option<IceBundle> {
    kept_at(key, awake::now())
}

/// The kept answer for `key` at `now`, on the clock that goes on while this Mac sleeps. A reading before the
/// answer was kept has not passed anything: the answer is dropped.
fn kept_at(key: &Key, now: Duration) -> Option<IceBundle> {
    let mut map = kept_map();
    match map.get(key) {
        Some(entry) if awake::fresh(entry.since, now, entry.lasts) => Some(entry.bundle.clone()),
        Some(_) => {
            map.remove(key);
            None
        }
        None => None,
    }
}

/// Keeps `bundle` for `key` as long as it is usable. An answer that is already spent is not kept.
pub(crate) fn keep(key: Key, bundle: &IceBundle) {
    let lasts = keep_for(bundle, now_unix());
    let mut map = kept_map();
    if lasts.is_zero() {
        map.remove(&key);
    } else {
        map.insert(
            key,
            Kept {
                since: awake::now(),
                lasts,
                bundle: bundle.clone(),
            },
        );
    }
}

/// Drops the kept answer for `key`, so that the next connect asks the service again.
pub(crate) fn forget(key: &Key) {
    kept_map().remove(key);
}

fn now_unix() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bundle_with_username(username: &str) -> IceBundle {
        let turn = RTCIceServer {
            urls: vec!["turn:relay.example:3478".into()],
            username: username.into(),
            credential: "c".into(),
        };
        IceBundle {
            all_servers: vec![turn.clone()],
            relay_servers: vec![turn],
        }
    }

    #[test]
    fn a_turn_answer_is_kept_until_a_minute_before_its_expiry() {
        let bundle = bundle_with_username("1600:device");
        assert_eq!(keep_for(&bundle, 1000), Duration::from_secs(540));
        assert_eq!(keep_for(&bundle, 1000 + 540), Duration::ZERO);
        assert_eq!(keep_for(&bundle, 2000), Duration::ZERO);
    }

    #[test]
    fn the_earliest_of_several_credentials_decides() {
        let mut bundle = bundle_with_username("1900:device");
        bundle.relay_servers.push(RTCIceServer {
            urls: vec!["turn:other.example:3478".into()],
            username: "1700:device".into(),
            credential: "c".into(),
        });
        assert_eq!(keep_for(&bundle, 1000), Duration::from_secs(640));
    }

    #[test]
    fn an_answer_without_credentials_or_expiry_is_kept_five_minutes() {
        let stun_only = IceBundle {
            all_servers: vec![],
            relay_servers: vec![],
        };
        assert_eq!(keep_for(&stun_only, 1000), WITHOUT_CREDENTIALS);
        let unreadable = bundle_with_username("device-without-expiry");
        assert_eq!(keep_for(&unreadable, 1000), WITHOUT_CREDENTIALS);
    }

    fn key_of(host_id: &str) -> Key {
        Key {
            signal_url: "wss://service.example/ws".into(),
            service_key: "k".into(),
            host_id: host_id.into(),
            device_id: "device".into(),
        }
    }

    /// The service tells the expiry by the clock. The answer is kept on the clock that goes on while this Mac
    /// sleeps, for as long as its credentials last.
    #[test]
    fn a_kept_answer_is_kept_for_as_long_as_its_credentials_last() {
        let key = key_of("kept");
        let before = awake::now();
        keep(
            key.clone(),
            &bundle_with_username(&format!("{}:device", now_unix() + 3600)),
        );
        let after = awake::now();
        let map = kept_map();
        let entry = &map[&key];
        assert!(entry.since >= before && entry.since <= after);
        assert!(
            entry.lasts > Duration::from_secs(3500) && entry.lasts <= Duration::from_secs(3540)
        );
    }

    #[test]
    fn a_kept_answer_is_spent_when_its_lasting_has_gone_by_on_the_clock() {
        let key = key_of("spent");
        let (since, lasts) = (Duration::from_secs(1000), Duration::from_secs(3540));
        let bundle = bundle_with_username("1600:device");
        kept_map().insert(
            key.clone(),
            Kept {
                since,
                lasts,
                bundle,
            },
        );
        assert!(kept_at(&key, since + lasts - Duration::from_secs(1)).is_some());
        assert!(kept_at(&key, since + lasts).is_none());
        assert!(!kept_map().contains_key(&key));
    }

    /// A clock that reads earlier than the keeping has not passed anything: the answer is not trusted.
    #[test]
    fn a_kept_answer_read_before_it_was_kept_is_dropped() {
        let key = key_of("backward");
        let since = Duration::from_secs(1000);
        let bundle = bundle_with_username("1600:device");
        kept_map().insert(
            key.clone(),
            Kept {
                since,
                lasts: Duration::from_secs(3540),
                bundle,
            },
        );
        assert!(kept_at(&key, since - Duration::from_secs(5)).is_none());
        assert!(!kept_map().contains_key(&key));
    }

    #[test]
    fn a_kept_answer_is_used_for_its_own_key_only_and_can_be_forgotten() {
        let key = key_of("host");
        let other = Key {
            device_id: "other".into(),
            ..key.clone()
        };
        let far = format!("{}:device", now_unix() + 3600);
        keep(key.clone(), &bundle_with_username(&far));
        assert!(kept(&key).is_some());
        assert!(kept(&other).is_none());
        forget(&key);
        assert!(kept(&key).is_none());
    }
}
