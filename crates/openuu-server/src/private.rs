use std::collections::{HashMap, VecDeque};
use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::extract::{ConnectInfo, DefaultBodyLimit, Request, State};
use axum::http::{HeaderMap, Method, StatusCode, header};
use axum::middleware::{self, Next};
use axum::response::Response;
use axum::routing::{get, post};
use axum::{Json, Router};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use ed25519_dalek::VerifyingKey;
use openuu_core::network::NETWORK_PATH;
use openuu_core::protocol::SignalMessage;
use openuu_core::service::{
    SERVICE_KEY_HEADER, private_host_id, service_key_matches, valid_service_key,
};
use p256::pkcs8::DecodePublicKey as _;
use serde::Deserialize;
use tokio::sync::mpsc;

use crate::account_api::{MaybeClientIp, is_trusted_proxy_peer, now_unix};
use crate::network::{self, NetworkService};
use crate::{AppState, HostEntry, HostPresence, Liveness, PeerRole, WsOut, common_routes};

struct Admission {
    key: String,
    loopback: bool,
    trust_proxy_headers: bool,
}

pub fn build_private_router(mut state: AppState, service_key: String) -> Router {
    assert!(valid_service_key(&service_key), "invalid service key");
    let network = NetworkService::new(service_key.clone(), state.config.stun_urls.clone());
    let admission = Arc::new(Admission {
        key: service_key,
        loopback: state.config.bind_addr.ip().is_loopback(),
        trust_proxy_headers: state.config.trust_proxy_headers,
    });
    let mut routes = common_routes();
    if state.config.allow_legacy_mode {
        state.private = Some(Default::default());
        routes = routes
            .route(
                "/v1/service",
                get(|| async { Json(serde_json::json!({"pairing_version": 1})) }),
            )
            .route(
                "/v1/pair/resolve",
                post(resolve).layer(DefaultBodyLimit::max(1024)),
            )
            .route(
                NETWORK_PATH,
                get(network::connect).with_state(Arc::new(network)),
            );
    }
    routes
        .layer(middleware::from_fn_with_state(admission, admit))
        .with_state(state)
}

fn single_header<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    if headers.get_all(name).iter().nth(1).is_some() {
        return None;
    }
    headers.get(name)?.to_str().ok()
}

async fn admit(
    State(access): State<Arc<Admission>>,
    mut request: Request,
    next: Next,
) -> Result<Response, StatusCode> {
    if request.method() == Method::GET && request.uri().path() == "/healthz" {
        return Ok(next.run(request).await);
    }
    // Axum listens on a plain socket. Outside explicit loopback tests the
    // trusted TLS terminator must overwrite X-Forwarded-Proto on every request.
    let peer = request
        .extensions()
        .get::<ConnectInfo<SocketAddr>>()
        .map(|p| p.0.ip());
    let local = access.loopback
        && peer.is_none_or(|ip| ip.is_loopback())
        && !request.headers().contains_key("x-forwarded-proto");
    let secure_proxy = access.trust_proxy_headers
        && peer.is_some_and(is_trusted_proxy_peer)
        && single_header(request.headers(), "x-forwarded-proto") == Some("https");
    if !(local || secure_proxy)
        || !single_header(request.headers(), SERVICE_KEY_HEADER)
            .is_some_and(|key| service_key_matches(&access.key, key))
    {
        return Err(StatusCode::UNAUTHORIZED);
    }
    request.headers_mut().remove(SERVICE_KEY_HEADER);
    let mut response = next.run(request).await;
    response.headers_mut().insert(
        header::CACHE_CONTROL,
        header::HeaderValue::from_static("no-store"),
    );
    Ok(response)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Resolve {
    code: String,
}

async fn resolve(
    State(state): State<AppState>,
    MaybeClientIp(ip): MaybeClientIp,
    Json(body): Json<Resolve>,
) -> Result<Json<HostPresence>, StatusCode> {
    let mut registry = state
        .private
        .as_ref()
        .ok_or(StatusCode::NOT_FOUND)?
        .lock()
        .await;
    registry
        .attempts
        .admit(ip)
        .map_err(|_| StatusCode::TOO_MANY_REQUESTS)?;
    registry
        .find(&body.code)
        .map(|entry| Json(entry.presence.clone()))
        .ok_or(StatusCode::NOT_FOUND)
}

type Tx = mpsc::Sender<WsOut>;
type SignalResult = Result<(), &'static str>;

#[derive(Default)]
struct Attempts(VecDeque<(Instant, Option<IpAddr>)>);

impl Attempts {
    fn admit(&mut self, ip: Option<IpAddr>) -> SignalResult {
        let now = Instant::now();
        while self
            .0
            .front()
            .is_some_and(|(time, _)| now.duration_since(*time) >= Duration::from_secs(60))
        {
            self.0.pop_front();
        }
        // Also bound work and memory across source rotation and socket reconnects.
        if self.0.len() >= 240 || self.0.iter().filter(|(_, addr)| *addr == ip).count() >= 15 {
            return Err("rate_limited");
        }
        self.0.push_back((now, ip));
        Ok(())
    }
}

struct Publication {
    // Retire a used code until its original deadline, even on a repeated publish.
    host_id: Option<String>,
    expires_at: i64,
}

struct Host {
    entry: HostEntry,
    controllers: HashMap<String, Controller>,
}

const PENDING_CONTROLLER_TTL: Duration = Duration::from_secs(300);

struct Controller {
    tx: Tx,
    phase: Phase,
    pending_until: Instant,
}

impl Host {
    fn prune_expired_pending(&mut self, now: Instant) {
        self.controllers.retain(|_, controller| {
            !matches!(&controller.phase, Phase::Pairing | Phase::Hello)
                || controller.pending_until > now
        });
    }
}

enum Phase {
    Pairing,
    Hello,
    Challenged(String),
    Negotiating,
}

// Admission, lookup, delivery to the bounded queue and single-use consumption
// share one critical section. No socket I/O or other await occurs under it.
#[derive(Default)]
pub(super) struct Registry {
    hosts: HashMap<String, Host>,
    codes: HashMap<String, Publication>,
    attempts: Attempts,
    publications: Attempts,
}

fn enqueue(tx: &Tx, text: String) -> SignalResult {
    tx.try_send(WsOut::Text(text))
        .map_err(|_| "peer_unavailable")
}

fn ed25519_key(bytes: &[u8]) -> Option<[u8; 32]> {
    let key = bytes.try_into().ok()?;
    (!VerifyingKey::from_bytes(&key).ok()?.is_weak()).then_some(key)
}

/// A private host ID is derived from the key the host registers with.
fn names_its_key(host_id: &str, pubkey_b64: &str) -> bool {
    STANDARD
        .decode(pubkey_b64)
        .ok()
        .and_then(|v| ed25519_key(&v))
        .is_some_and(|key| private_host_id(&key) == host_id)
}

fn valid_controller_key(encoded: &str) -> bool {
    encoded.len() <= 256
        && STANDARD.decode(encoded).is_ok_and(|bytes| {
            ed25519_key(&bytes).is_some()
                || p256::ecdsa::VerifyingKey::from_public_key_der(&bytes).is_ok()
        })
}

impl Registry {
    pub(super) fn online(&self, host_id: &str) -> bool {
        self.hosts
            .get(host_id)
            .is_some_and(|host| !host.entry.tx.is_closed())
    }

    /// The socket that has the place this signal asks for, and how long it has
    /// to show that it is still there.
    pub(super) fn holder(
        &self,
        signal: &SignalMessage,
        liveness: &Liveness,
    ) -> Option<(Tx, Duration)> {
        match signal {
            SignalMessage::RegisterHost {
                host_id,
                host_pubkey_b64,
                ..
            } if names_its_key(host_id, host_pubkey_b64) => {
                let host = self.hosts.get(host_id)?;
                Some((host.entry.tx.clone(), liveness.host_probe))
            }
            SignalMessage::PairRequest {
                host_id, device_id, ..
            }
            | SignalMessage::ConnectHello {
                host_id, device_id, ..
            } => {
                let ctrl = self.hosts.get(host_id)?.controllers.get(device_id)?;
                // The reply to a pending request has no request ID, so it must
                // never reach another socket: that place stays taken.
                (!matches!(ctrl.phase, Phase::Pairing | Phase::Hello))
                    .then(|| (ctrl.tx.clone(), liveness.controller_probe))
            }
            _ => None,
        }
    }

    fn find(&self, code: &str) -> Option<&HostEntry> {
        let publication = self.codes.get(code)?;
        let host = self.hosts.get(publication.host_id.as_ref()?)?;
        (publication.expires_at > now_unix() && !host.entry.tx.is_closed()).then_some(&host.entry)
    }

    fn retire(&mut self, host_id: &str, now: i64) {
        self.codes.retain(|_, entry| {
            if entry.host_id.as_deref() == Some(host_id) {
                entry.host_id = None;
            }
            entry.expires_at > now
        });
    }

    fn publish(
        &mut self,
        host_id: &str,
        code: &str,
        expires: i64,
        ip: Option<IpAddr>,
    ) -> SignalResult {
        let now = now_unix();
        if code.is_empty() && expires == 0 {
            self.retire(host_id, now);
            return Ok(());
        }
        if code.len() != 8
            || !code.bytes().all(|b| b.is_ascii_digit())
            || expires <= now
            || expires > now + 300
        {
            return Err("invalid_pairing");
        }
        if let Some(entry) = self.codes.get(code)
            && entry.host_id.as_deref() == Some(host_id)
            && entry.expires_at == expires
        {
            return Ok(());
        }
        self.publications.admit(ip)?;
        if self
            .codes
            .get(code)
            .is_some_and(|entry| entry.expires_at > now)
        {
            return Err("pairing_conflict");
        }
        self.retire(host_id, now);
        self.codes.insert(
            code.to_owned(),
            Publication {
                host_id: Some(host_id.to_owned()),
                expires_at: expires,
            },
        );
        Ok(())
    }

    pub(super) fn route(
        &mut self,
        role: &mut PeerRole,
        tx: &Tx,
        ip: Option<IpAddr>,
        signal: &SignalMessage,
        text: String,
    ) -> SignalResult {
        use SignalMessage::*;
        match signal {
            RegisterHost {
                host_id,
                host_name,
                host_pubkey_b64,
            } => {
                if *role != PeerRole::Unbound {
                    return Err("unauthorized");
                }
                if !names_its_key(host_id, host_pubkey_b64) {
                    return Err("invalid_host");
                }
                if self.hosts.contains_key(host_id) {
                    return Err("host_conflict");
                }
                enqueue(tx, text)?;
                let presence = HostPresence {
                    host_id: host_id.clone(),
                    host_name: host_name.clone(),
                    host_pubkey_b64: host_pubkey_b64.clone(),
                };
                self.hosts.insert(
                    host_id.clone(),
                    Host {
                        entry: HostEntry {
                            presence,
                            tx: tx.clone(),
                        },
                        controllers: HashMap::new(),
                    },
                );
                *role = PeerRole::LegacyHost(host_id.clone());
                Ok(())
            }
            PublishPairing {
                host_id,
                code,
                expires_at_unix,
            } => {
                self.owned_host(host_id, tx)?;
                self.publish(host_id, code, *expires_at_unix, ip)?;
                enqueue(tx, text)
            }
            PairRequest {
                host_id, device_id, ..
            }
            | ConnectHello {
                host_id, device_id, ..
            } => {
                let permitted = match &*role {
                    PeerRole::Unbound => true,
                    PeerRole::LegacyController {
                        host_id: h,
                        device_id: d,
                    } => h == host_id && d == device_id,
                    _ => false,
                };
                if !permitted
                    || device_id.trim().is_empty()
                    || device_id.len() > 128
                    || device_id.starts_with("private:")
                    || device_id.chars().any(char::is_control)
                {
                    return Err("unauthorized");
                }
                let phase = if let PairRequest {
                    code_6digit,
                    device_pubkey_b64,
                    ..
                } = signal
                {
                    self.attempts.admit(ip)?;
                    if self
                        .find(code_6digit)
                        .is_none_or(|h| h.presence.host_id != *host_id)
                        || !valid_controller_key(device_pubkey_b64)
                    {
                        return Err("invalid_pairing");
                    }
                    Phase::Pairing
                } else {
                    Phase::Hello
                };
                let host = self.hosts.get_mut(host_id).ok_or("host_offline")?;
                let now = Instant::now();
                host.prune_expired_pending(now);
                if host.controllers.contains_key(device_id) {
                    return Err("controller_conflict");
                }
                if host.controllers.len() >= 128 {
                    return Err("peer_unavailable");
                }
                enqueue(&host.entry.tx, text)?;
                host.controllers.insert(
                    device_id.clone(),
                    Controller {
                        tx: tx.clone(),
                        phase,
                        pending_until: now + PENDING_CONTROLLER_TTL,
                    },
                );
                if let PairRequest { code_6digit, .. } = signal
                    && let Some(entry) = self.codes.get_mut(code_6digit)
                {
                    entry.host_id = None;
                }
                *role = PeerRole::LegacyController {
                    host_id: host_id.clone(),
                    device_id: device_id.clone(),
                };
                Ok(())
            }
            ConnectResponse {
                host_id, device_id, ..
            }
            | Offer {
                host_id, device_id, ..
            }
            | IceCandidate {
                host_id, device_id, ..
            } if matches!(&*role, PeerRole::LegacyController { host_id: h, device_id: d } if h == host_id && d == device_id) =>
            {
                let host = self.hosts.get_mut(host_id).ok_or("host_offline")?;
                let ctrl = host
                    .controllers
                    .get_mut(device_id)
                    .filter(|ctrl| ctrl.tx.same_channel(tx))
                    .ok_or("unauthorized")?;
                match (&ctrl.phase, signal) {
                    (Phase::Challenged(nonce), ConnectResponse { nonce_b64, .. })
                        if nonce == nonce_b64 =>
                    {
                        enqueue(&host.entry.tx, text)?;
                        ctrl.phase = Phase::Negotiating;
                        Ok(())
                    }
                    (Phase::Negotiating, Offer { .. } | IceCandidate { .. }) => {
                        enqueue(&host.entry.tx, text)
                    }
                    _ => Err("unauthorized"),
                }
            }
            PairApprove {
                host_id, device_id, ..
            }
            | ConnectChallenge {
                host_id, device_id, ..
            }
            | Answer {
                host_id, device_id, ..
            }
            | IceCandidate {
                host_id, device_id, ..
            }
            | TakeoverNotice {
                host_id,
                new_device_id: device_id,
                ..
            }
            | Error {
                host_id: Some(host_id),
                device_id: Some(device_id),
                ..
            } => {
                let host = self.owned_host(host_id, tx)?;
                let target = match signal {
                    TakeoverNotice {
                        target_device_id: Some(id),
                        ..
                    } => id,
                    _ => device_id,
                };
                let ctrl = host
                    .controllers
                    .get_mut(target)
                    .ok_or("controller_offline")?;
                let registered_pubkey = &host.entry.presence.host_pubkey_b64;
                match (&ctrl.phase, signal) {
                    (
                        Phase::Pairing,
                        PairApprove {
                            host_pubkey_b64, ..
                        },
                    ) if host_pubkey_b64 == registered_pubkey => {
                        let result = enqueue(&ctrl.tx, text);
                        host.controllers.remove(target);
                        result
                    }
                    (
                        Phase::Hello,
                        ConnectChallenge {
                            nonce_b64,
                            host_pubkey_b64,
                            ..
                        },
                    ) if host_pubkey_b64 == registered_pubkey => {
                        if let Err(code) = enqueue(&ctrl.tx, text) {
                            host.controllers.remove(target);
                            return Err(code);
                        }
                        ctrl.phase = Phase::Challenged(nonce_b64.clone());
                        Ok(())
                    }
                    (
                        Phase::Negotiating,
                        Answer { .. } | IceCandidate { .. } | TakeoverNotice { .. },
                    ) => enqueue(&ctrl.tx, text),
                    (_, Error { .. }) => {
                        let result = enqueue(&ctrl.tx, text);
                        host.controllers.remove(target);
                        result
                    }
                    _ => Err("unauthorized"),
                }
            }
            _ => Err("unauthorized"),
        }
    }

    fn owned_host(&mut self, host_id: &str, tx: &Tx) -> Result<&mut Host, &'static str> {
        self.hosts
            .get_mut(host_id)
            .filter(|h| h.entry.tx.same_channel(tx))
            .ok_or("unauthorized")
    }

    pub(super) fn disconnect(&mut self, role: &PeerRole, tx: &Tx) {
        match role {
            PeerRole::LegacyHost(id)
                if self
                    .hosts
                    .get(id)
                    .is_some_and(|h| h.entry.tx.same_channel(tx)) =>
            {
                self.hosts.remove(id);
                self.retire(id, now_unix());
            }
            PeerRole::LegacyController { host_id, device_id } => {
                // PairApprove and ConnectChallenge have no request ID. Keep a
                // disconnected pending slot briefly so a late reply cannot be
                // delivered to a replacement socket with the same IDs; the
                // bounded reservation is pruned when a new request arrives.
                if let Some(host) = self.hosts.get_mut(host_id)
                    && let Some(ctrl) = host.controllers.get(device_id)
                    && ctrl.tx.same_channel(tx)
                    && !matches!(ctrl.phase, Phase::Pairing | Phase::Hello)
                {
                    host.controllers.remove(device_id);
                }
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn expired_pending_controller_reservation_is_pruned() {
        let (tx, _rx) = mpsc::channel(1);
        let mut host = Host {
            entry: HostEntry {
                presence: crate::HostPresence {
                    host_id: "host".into(),
                    host_name: "Mac".into(),
                    host_pubkey_b64: "key".into(),
                },
                tx: tx.clone(),
            },
            controllers: HashMap::from([(
                "device".into(),
                Controller {
                    tx,
                    phase: Phase::Pairing,
                    pending_until: Instant::now() - Duration::from_secs(1),
                },
            )]),
        };

        host.prune_expired_pending(Instant::now());

        assert!(host.controllers.is_empty());
    }
}
