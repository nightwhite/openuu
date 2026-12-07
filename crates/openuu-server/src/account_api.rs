use std::convert::Infallible;
use std::net::{IpAddr, SocketAddr};
use std::time::{SystemTime, UNIX_EPOCH};

use axum::Json;
use axum::extract::{ConnectInfo, FromRequestParts, Path, Query, State};
use axum::http::request::Parts;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use base64::Engine as _;
use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};
use ed25519_dalek::{Signature as EdSignature, Verifier as _, VerifyingKey as EdVerifyingKey};
use openuu_core::account::{
    DeviceCertificate, EncryptedMasterVault, OwnerId, RevocationEvent, verify_passkey_admin,
    verify_passkey_bind, webauthn_prf_eval_first,
};
use openuu_core::auth::{DeviceSubkeyVerifyingKey, MasterIdentity};
use openuu_core::protocol::{DeviceActor, DirectoryDeviceSummary, SignalMessage};
use p256::ecdsa::{Signature as P256Signature, VerifyingKey as P256VerifyingKey};
use p256::pkcs8::DecodePublicKey as _;
use rand::RngCore as _;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::storage::{DeviceRecord, PasskeyRecord};
use crate::webauthn::{AssertionVerifyInput, decode_b64_flexible};
use crate::{AppState, PendingChallenge, QrSlotEntry, SessionInfo, StoredChallenge};

const CHALLENGE_TTL_SECS: i64 = 120;
const SESSION_TTL_SECS: i64 = 86_400;
const QR_SLOT_TTL_SECS: i64 = 120;
const MAX_QR_SLOTS: usize = 1024;
const MAX_QR_SLOTS_PER_OWNER: usize = 8;
const MAX_QR_SLOTS_PER_IP: usize = 16;
const MAX_CHALLENGES_PER_FLOW: usize = 1024;
const MAX_CHALLENGES_PER_SCOPE: usize = 8;
const MAX_CHALLENGES_PER_SCOPE_TOTAL: usize = 32;
const MAX_CHALLENGES_PER_IP: usize = 32;
const MAX_SESSIONS_PER_DEVICE_ACTOR: usize = 2;
const MAX_BOOTSTRAP_SESSIONS_PER_OWNER: usize = 4;
const MAX_SESSIONS_PER_OWNER: usize = 64;
const MAX_TOTAL_SESSIONS: usize = 16_384;
const MAX_DEVICE_ID_LEN: usize = 128;
const MAX_QR_ENVELOPE_BYTES: usize = 16 * 1024;

fn is_trusted_proxy_peer(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            let [a, b, ..] = v4.octets();
            v4.is_loopback()
                || v4.is_private()
                || v4.is_link_local()
                || (a == 100 && (64..=127).contains(&b))
        }
        IpAddr::V6(v6) => {
            if let Some(v4) = v6.to_ipv4_mapped() {
                return is_trusted_proxy_peer(IpAddr::V4(v4));
            }
            let seg0 = v6.segments()[0];
            v6.is_loopback() || (seg0 & 0xfe00) == 0xfc00 || (seg0 & 0xffc0) == 0xfe80
        }
    }
}

fn extract_client_ip(
    headers: &HeaderMap,
    peer_ip: Option<IpAddr>,
    trust_proxy_headers: bool,
) -> Option<IpAddr> {
    if trust_proxy_headers && peer_ip.is_none_or(is_trusted_proxy_peer) {
        if let Some(xff) = headers.get("x-forwarded-for").and_then(|v| v.to_str().ok()) {
            let parsed: Vec<IpAddr> = xff
                .split(',')
                .filter_map(|part| part.trim().parse::<IpAddr>().ok())
                .collect();
            if let Some(ip) = parsed
                .iter()
                .rev()
                .copied()
                .find(|ip| !is_trusted_proxy_peer(*ip))
                .or_else(|| parsed.first().copied())
            {
                return Some(ip);
            }
        }
        if let Some(ip) = headers
            .get("x-real-ip")
            .and_then(|v| v.to_str().ok())
            .and_then(|s| s.trim().parse::<IpAddr>().ok())
        {
            return Some(ip);
        }
    }
    peer_ip
}

#[derive(Debug, Clone, Copy)]
pub struct MaybeClientIp(pub Option<IpAddr>);

impl FromRequestParts<AppState> for MaybeClientIp {
    type Rejection = Infallible;

    async fn from_request_parts(
        parts: &mut Parts,
        state: &AppState,
    ) -> Result<Self, Self::Rejection> {
        let peer_ip = parts
            .extensions
            .get::<ConnectInfo<SocketAddr>>()
            .map(|ci| ci.0.ip());
        let ip = extract_client_ip(&parts.headers, peer_ip, state.config.trust_proxy_headers);
        Ok(Self(ip))
    }
}

async fn insert_auth_challenge(
    state: &AppState,
    challenge_id: String,
    entry: PendingChallenge,
    scope_key: Option<String>,
    client_ip: Option<IpAddr>,
    now: i64,
) -> Result<(), Response> {
    let flow = entry.flow();
    let issued_seq = state.alloc_item_seq();
    let mut ch_map = state.auth_challenges.write().await;
    ch_map.retain(|_, c| c.challenge.expires_at() >= now);

    // Rate-cap per client IP so one unauthenticated source can never exhaust shared capacity
    // or evict challenges belonging to other clients.
    if let Some(ip) = client_ip {
        let ip_count = ch_map.values().filter(|c| c.client_ip == Some(ip)).count();
        if ip_count >= MAX_CHALLENGES_PER_IP {
            return Err(json_err(
                StatusCode::TOO_MANY_REQUESTS,
                "too_many_challenges",
                "too many pending authentication challenges from this client",
            ));
        }
    }

    // Only evict oldest entries within the SAME client_ip and SAME target scope so a single
    // client retrying its own flow never wipes another user's pending challenge.
    if let Some(ref scope) = scope_key {
        while ch_map
            .values()
            .filter(|c| {
                c.challenge.flow() == flow
                    && c.scope_key.as_deref() == Some(scope.as_str())
                    && c.client_ip == client_ip
            })
            .count()
            >= MAX_CHALLENGES_PER_SCOPE
        {
            if let Some(oldest_key) = ch_map
                .iter()
                .filter(|(_, c)| {
                    c.challenge.flow() == flow
                        && c.scope_key.as_deref() == Some(scope.as_str())
                        && c.client_ip == client_ip
                })
                .min_by_key(|(_, c)| c.issued_seq)
                .map(|(k, _)| k.clone())
            {
                ch_map.remove(&oldest_key);
            } else {
                break;
            }
        }
        let scope_total = ch_map
            .values()
            .filter(|c| {
                c.challenge.flow() == flow && c.scope_key.as_deref() == Some(scope.as_str())
            })
            .count();
        if scope_total >= MAX_CHALLENGES_PER_SCOPE_TOTAL {
            return Err(json_err(
                StatusCode::TOO_MANY_REQUESTS,
                "too_many_challenges",
                "too many pending authentication challenges for this target",
            ));
        }
    }

    // Partition capacity per flow and reject excess with 429 instead of silently deleting
    // other users' live in-flight challenges.
    let flow_count = ch_map
        .values()
        .filter(|c| c.challenge.flow() == flow)
        .count();
    if flow_count >= MAX_CHALLENGES_PER_FLOW {
        return Err(json_err(
            StatusCode::TOO_MANY_REQUESTS,
            "too_many_challenges",
            "too many pending authentication challenges; please retry shortly",
        ));
    }

    ch_map.insert(
        challenge_id,
        StoredChallenge {
            challenge: entry,
            scope_key,
            client_ip,
            issued_seq,
        },
    );
    Ok(())
}

pub fn now_unix() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64
}

fn json_err(status: StatusCode, code: &str, message: impl Into<String>) -> Response {
    (
        status,
        Json(json!({
            "error": code,
            "message": message.into(),
        })),
    )
        .into_response()
}

pub fn extract_bearer_token(headers: &HeaderMap) -> Option<String> {
    let raw = headers
        .get(axum::http::header::AUTHORIZATION)?
        .to_str()
        .ok()?;
    let trimmed = raw.trim();
    trimmed
        .strip_prefix("Bearer ")
        .or_else(|| trimmed.strip_prefix("bearer "))
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

pub async fn authenticate_bearer(
    state: &AppState,
    headers: &HeaderMap,
) -> Result<SessionInfo, Response> {
    let token = extract_bearer_token(headers).ok_or_else(|| {
        json_err(
            StatusCode::UNAUTHORIZED,
            "unauthorized",
            "missing bearer token",
        )
    })?;
    let now = now_unix();
    let sessions = state.sessions.read().await;
    let session = sessions.get(&token).cloned().ok_or_else(|| {
        json_err(
            StatusCode::UNAUTHORIZED,
            "unauthorized",
            "invalid or expired session token",
        )
    })?;
    drop(sessions);
    if session.expires_at < now {
        state.sessions.write().await.remove(&token);
        return Err(json_err(
            StatusCode::UNAUTHORIZED,
            "session_expired",
            "session token expired",
        ));
    }
    if let Some(ref dev_id) = session.device_id {
        match state.storage.get_device(dev_id).await {
            Ok(Some(dev)) if dev.owner_id == session.owner_id.as_str() && !dev.revoked => {}
            Ok(Some(dev)) if dev.revoked => {
                state.sessions.write().await.remove(&token);
                return Err(json_err(
                    StatusCode::FORBIDDEN,
                    "device_revoked",
                    "device has been revoked",
                ));
            }
            Ok(_) => {
                state.sessions.write().await.remove(&token);
                return Err(json_err(
                    StatusCode::UNAUTHORIZED,
                    "unauthorized",
                    "device not found in account",
                ));
            }
            Err(_) => {
                return Err(json_err(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "storage_error",
                    "device status is unavailable",
                ));
            }
        }
    }
    Ok(session)
}

fn evict_oldest_session_matching<F>(
    sessions: &mut std::collections::HashMap<String, SessionInfo>,
    limit: usize,
    predicate: F,
) where
    F: Fn(&SessionInfo) -> bool,
{
    while sessions.values().filter(|s| predicate(s)).count() >= limit {
        if let Some(oldest_key) = sessions
            .iter()
            .filter(|(_, s)| predicate(s))
            .min_by_key(|(_, s)| s.issued_seq)
            .map(|(k, _)| k.clone())
        {
            sessions.remove(&oldest_key);
        } else {
            break;
        }
    }
}

async fn issue_session(
    state: &AppState,
    owner_id: OwnerId,
    device_id: Option<String>,
    actor: Option<DeviceActor>,
    master_verified: bool,
    client_ip: Option<IpAddr>,
) -> (String, i64) {
    let mut raw = [0u8; 32];
    rand::rngs::OsRng.fill_bytes(&mut raw);
    let token = format!("rsd_{}", URL_SAFE_NO_PAD.encode(raw));
    let now = now_unix();
    let expires_at = now + SESSION_TTL_SECS;
    let issued_seq = state.alloc_item_seq();
    let info = SessionInfo {
        owner_id: owner_id.clone(),
        device_id: device_id.clone(),
        actor,
        master_verified,
        expires_at,
        client_ip,
        issued_seq,
    };
    let mut sessions = state.sessions.write().await;
    sessions.retain(|_, s| s.expires_at >= now);

    // Enforce bounded per-device, per-owner, and global session limits with deterministic
    // oldest-first eviction without evicting unrelated owners sharing a NAT or reverse proxy.
    if device_id.is_some() {
        evict_oldest_session_matching(&mut sessions, MAX_SESSIONS_PER_DEVICE_ACTOR, |s| {
            s.owner_id == owner_id && s.device_id == device_id && s.actor == actor
        });
    } else {
        evict_oldest_session_matching(&mut sessions, MAX_BOOTSTRAP_SESSIONS_PER_OWNER, |s| {
            s.owner_id == owner_id && s.device_id.is_none()
        });
    }
    evict_oldest_session_matching(&mut sessions, MAX_SESSIONS_PER_OWNER, |s| {
        s.owner_id == owner_id
    });
    evict_oldest_session_matching(&mut sessions, MAX_TOTAL_SESSIONS, |_| true);

    sessions.insert(token.clone(), info);
    (token, expires_at)
}

pub fn device_record_to_summary(rec: &DeviceRecord, online: bool) -> DirectoryDeviceSummary {
    DirectoryDeviceSummary {
        device_id: rec.device_id.clone(),
        display_name: rec.display_name.clone(),
        platform: rec.platform,
        can_be_controlled: rec.can_be_controlled,
        can_control: rec.can_control,
        sharing_enabled: rec.sharing_enabled,
        host_pubkey_b64: rec.host_pubkey_b64.clone(),
        cert_version: rec.cert_version,
        device_cert_json: rec.device_cert_json.clone(),
        online,
        last_seen_at: rec.last_seen_at,
    }
}

pub async fn well_known_aasa(State(state): State<AppState>) -> Json<Value> {
    Json(state.webauthn.build_aasa_json())
}

pub async fn well_known_assetlinks(State(state): State<AppState>) -> Json<Value> {
    Json(state.webauthn.build_assetlinks_json())
}

pub async fn server_info(State(state): State<AppState>) -> Json<Value> {
    Json(json!({
        "protocol_version": 2,
        "passkey_enabled": state.webauthn.is_enabled(),
        "rp_id": state.webauthn.config().rp_id,
        "prf_eval_first_b64": STANDARD.encode(webauthn_prf_eval_first()),
        "allow_legacy_mode": state.config.allow_legacy_mode,
    }))
}

#[derive(Debug, Deserialize)]
pub struct RecoveryChallengeReq {
    pub owner_pubkey_b64: String,
}

pub async fn recovery_challenge(
    State(state): State<AppState>,
    MaybeClientIp(client_ip): MaybeClientIp,
    Json(req): Json<RecoveryChallengeReq>,
) -> Response {
    let raw = match decode_b64_flexible(&req.owner_pubkey_b64) {
        Ok(b) => b,
        Err(_) => {
            return json_err(
                StatusCode::BAD_REQUEST,
                "invalid_pubkey",
                "invalid owner_pubkey_b64",
            );
        }
    };
    let owner_pubkey: [u8; 32] = match raw.try_into() {
        Ok(arr) => arr,
        Err(_) => {
            return json_err(
                StatusCode::BAD_REQUEST,
                "invalid_pubkey",
                "owner_pubkey_b64 must be 32 bytes",
            );
        }
    };

    let mut challenge = [0u8; 32];
    rand::rngs::OsRng.fill_bytes(&mut challenge);
    let challenge_id = Uuid::new_v4().to_string();
    let now = now_unix();
    let expires_at = now + CHALLENGE_TTL_SECS;

    if let Err(resp) = insert_auth_challenge(
        &state,
        challenge_id.clone(),
        PendingChallenge::Recovery {
            owner_pubkey,
            challenge,
            expires_at,
        },
        Some(format!("rec:{}", STANDARD.encode(owner_pubkey))),
        client_ip,
        now,
    )
    .await
    {
        return resp;
    }

    Json(json!({
        "challenge_id": challenge_id,
        "challenge_b64": STANDARD.encode(challenge),
        "expires_at": expires_at,
    }))
    .into_response()
}

#[derive(Debug, Deserialize)]
pub struct RecoveryVerifyReq {
    pub challenge_id: String,
    pub owner_pubkey_b64: String,
    pub signature_b64: String,
    #[serde(default)]
    pub create_if_missing: bool,
    pub display_name: Option<String>,
}

pub async fn recovery_verify(
    State(state): State<AppState>,
    MaybeClientIp(client_ip): MaybeClientIp,
    Json(req): Json<RecoveryVerifyReq>,
) -> Response {
    let pending = state
        .auth_challenges
        .write()
        .await
        .remove(&req.challenge_id)
        .map(|s| s.challenge);
    let Some(PendingChallenge::Recovery {
        owner_pubkey,
        challenge,
        expires_at,
    }) = pending
    else {
        return json_err(
            StatusCode::UNAUTHORIZED,
            "invalid_challenge",
            "unknown or expired challenge",
        );
    };
    let now = now_unix();
    if expires_at < now {
        return json_err(
            StatusCode::UNAUTHORIZED,
            "challenge_expired",
            "challenge expired",
        );
    }

    let req_pk: [u8; 32] = match decode_b64_flexible(&req.owner_pubkey_b64)
        .ok()
        .and_then(|v| v.try_into().ok())
    {
        Some(arr) => arr,
        None => {
            return json_err(
                StatusCode::BAD_REQUEST,
                "invalid_pubkey",
                "invalid owner_pubkey_b64",
            );
        }
    };
    if req_pk != owner_pubkey {
        return json_err(
            StatusCode::UNAUTHORIZED,
            "owner_key_mismatch",
            "owner public key does not match challenge",
        );
    }

    let sig = match decode_b64_flexible(&req.signature_b64) {
        Ok(s) => s,
        Err(_) => {
            return json_err(
                StatusCode::BAD_REQUEST,
                "invalid_signature",
                "malformed signature_b64",
            );
        }
    };
    if MasterIdentity::verify_with_pubkey(&owner_pubkey, &challenge, &sig).is_err() {
        return json_err(
            StatusCode::UNAUTHORIZED,
            "invalid_signature",
            "recovery signature verification failed",
        );
    }

    let owner_id = OwnerId::from_owner_pubkey(&owner_pubkey);
    // The owner id is derived from a frozen domain, so this is the id every
    // pre-rename account has; the renamed derivation is only needed for an
    // account created by a build that ran between the rename and the freeze.
    let lookup = match state.storage.get_account(&owner_id).await {
        Ok(Some(acc)) => Ok(Some((acc, owner_id.clone()))),
        Ok(None) => {
            let renamed_owner_id = OwnerId::renamed_from_owner_pubkey(&owner_pubkey);
            match state.storage.get_account(&renamed_owner_id).await {
                Ok(Some(acc)) => Ok(Some((acc, renamed_owner_id.clone()))),
                other => other.map(|o| o.map(|a| (a, owner_id.clone()))),
            }
        }
        Err(e) => Err(e),
    };
    let (account, owner_id) = match lookup {
        Ok(Some(pair)) => pair,
        Ok(None) if req.create_if_missing => {
            let name = req
                .display_name
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or("我的账户");
            match state
                .storage
                .upsert_account(&owner_id, &owner_pubkey, name, now)
                .await
            {
                Ok(acc) => (acc, owner_id.clone()),
                Err(e) => {
                    return json_err(
                        StatusCode::INTERNAL_SERVER_ERROR,
                        "storage_error",
                        e.to_string(),
                    );
                }
            }
        }
        Ok(None) => {
            return json_err(
                StatusCode::NOT_FOUND,
                "account_not_found",
                "account does not exist for this recovery key",
            );
        }
        Err(e) => {
            return json_err(
                StatusCode::INTERNAL_SERVER_ERROR,
                "storage_error",
                e.to_string(),
            );
        }
    };

    let (session_token, session_exp) =
        issue_session(&state, owner_id.clone(), None, None, true, client_ip).await;
    Json(json!({
        "session_token": session_token,
        "owner_id": account.owner_id,
        "owner_short_id": owner_id.short_display(),
        "owner_pubkey_b64": account.owner_pubkey_b64,
        "display_name": account.display_name,
        "expires_at": session_exp,
    }))
    .into_response()
}

#[derive(Debug, Deserialize)]
pub struct PasskeyRegisterStartReq {
    pub owner_pubkey_b64: Option<String>,
    pub label: Option<String>,
}

pub async fn passkey_register_start(
    State(state): State<AppState>,
    MaybeClientIp(client_ip): MaybeClientIp,
    headers: HeaderMap,
    Json(req): Json<PasskeyRegisterStartReq>,
) -> Response {
    let rp_id = match state.webauthn.rp_id() {
        Ok(id) => id.to_string(),
        Err(_) => {
            return json_err(
                StatusCode::SERVICE_UNAVAILABLE,
                "passkey_not_configured",
                "server has not configured OPENUU_RP_ID for Passkey",
            );
        }
    };

    let session_opt = if extract_bearer_token(&headers).is_some() {
        match authenticate_bearer(&state, &headers).await {
            Ok(s) => Some(s),
            Err(resp) => return resp,
        }
    } else {
        None
    };

    let owner_pubkey: Option<[u8; 32]> = if let Some(ref pk_b64) = req.owner_pubkey_b64 {
        match decode_b64_flexible(pk_b64)
            .ok()
            .and_then(|v| v.try_into().ok())
        {
            Some(arr) => Some(arr),
            None => {
                return json_err(
                    StatusCode::BAD_REQUEST,
                    "invalid_pubkey",
                    "owner_pubkey_b64 must be 32 bytes",
                );
            }
        }
    } else if let Some(ref s) = session_opt {
        match state.storage.get_account(&s.owner_id).await {
            Ok(Some(acc)) => match acc.owner_pubkey_bytes() {
                Ok(arr) => Some(arr),
                Err(e) => {
                    return json_err(
                        StatusCode::INTERNAL_SERVER_ERROR,
                        "storage_error",
                        e.to_string(),
                    );
                }
            },
            _ => {
                return json_err(
                    StatusCode::NOT_FOUND,
                    "account_not_found",
                    "account not found",
                );
            }
        }
    } else {
        None
    };

    let (user_id_b64url, user_name) = if let Some(pk) = owner_pubkey {
        let owner_id = OwnerId::from_owner_pubkey(&pk);
        // An account created by a build between the rename and the wire-format
        // freeze is keyed by the renamed owner id, and its session carries that
        // id: accept it, and keep using it as the WebAuthn user handle so the
        // credential lands on the existing row.
        let renamed_owner_id = OwnerId::renamed_from_owner_pubkey(&pk);
        let session_owner_id = session_opt.as_ref().map(|s| &s.owner_id);
        if let Some(sid) = session_owner_id
            && sid != &owner_id
            && sid != &renamed_owner_id
        {
            return json_err(
                StatusCode::FORBIDDEN,
                "owner_mismatch",
                "owner_pubkey_b64 does not match authenticated account",
            );
        }
        let effective_owner_id = session_owner_id
            .filter(|sid| *sid == &owner_id || *sid == &renamed_owner_id)
            .cloned()
            .unwrap_or_else(|| owner_id.clone());
        (
            URL_SAFE_NO_PAD.encode(effective_owner_id.as_str().as_bytes()),
            effective_owner_id.short_display(),
        )
    } else {
        let mut handle = [0u8; 16];
        rand::rngs::OsRng.fill_bytes(&mut handle);
        (URL_SAFE_NO_PAD.encode(handle), "openuu 账户".to_string())
    };

    let mut challenge = [0u8; 32];
    rand::rngs::OsRng.fill_bytes(&mut challenge);
    let challenge_b64url = URL_SAFE_NO_PAD.encode(challenge);
    let challenge_id = Uuid::new_v4().to_string();
    let now = now_unix();
    let expires_at = now + CHALLENGE_TTL_SECS;

    let authed_owner_id = session_opt
        .filter(|s| s.master_verified)
        .map(|s| s.owner_id);
    let scope_key = match (&authed_owner_id, owner_pubkey) {
        (Some(oid), _) => Some(format!("pkreg:{}", oid.as_str())),
        (None, Some(pk)) => Some(format!("pkreg:pk:{}", STANDARD.encode(pk))),
        (None, None) => None,
    };

    if let Err(resp) = insert_auth_challenge(
        &state,
        challenge_id.clone(),
        PendingChallenge::PasskeyRegister {
            owner_pubkey,
            challenge_b64url: challenge_b64url.clone(),
            authed_owner_id,
            expires_at,
        },
        scope_key,
        client_ip,
        now,
    )
    .await
    {
        return resp;
    }

    Json(json!({
        "challenge_id": challenge_id,
        "challenge_b64url": challenge_b64url,
        "rp_id": rp_id,
        "rp_name": "openuu",
        "user_id_b64url": user_id_b64url,
        "user_name": user_name,
        "label": req.label.unwrap_or_else(|| "openuu 通行密钥".into()),
        "prf_eval_first_b64": STANDARD.encode(webauthn_prf_eval_first()),
        "expires_at": expires_at,
    }))
    .into_response()
}

#[derive(Debug, Deserialize)]
pub struct PasskeyRegisterFinishReq {
    pub challenge_id: String,
    pub owner_pubkey_b64: Option<String>,
    #[serde(default)]
    pub owner_sig_b64: Option<String>,
    pub display_name: Option<String>,
    pub label: Option<String>,
    pub client_data_json_b64: String,
    pub attestation_object_b64: String,
    #[serde(default)]
    pub supports_prf: bool,
    #[serde(default)]
    pub vault_wrap: Option<EncryptedMasterVault>,
}

pub async fn passkey_register_finish(
    State(state): State<AppState>,
    MaybeClientIp(client_ip): MaybeClientIp,
    headers: HeaderMap,
    Json(req): Json<PasskeyRegisterFinishReq>,
) -> Response {
    if !state.webauthn.is_enabled() {
        return json_err(
            StatusCode::SERVICE_UNAVAILABLE,
            "passkey_not_configured",
            "server has not configured OPENUU_RP_ID for Passkey",
        );
    }

    let pending = state
        .auth_challenges
        .write()
        .await
        .remove(&req.challenge_id)
        .map(|s| s.challenge);
    let Some(PendingChallenge::PasskeyRegister {
        owner_pubkey: challenge_owner_pubkey,
        challenge_b64url,
        authed_owner_id,
        expires_at,
    }) = pending
    else {
        return json_err(
            StatusCode::UNAUTHORIZED,
            "invalid_challenge",
            "unknown or expired registration challenge",
        );
    };
    let now = now_unix();
    if expires_at < now {
        return json_err(
            StatusCode::UNAUTHORIZED,
            "challenge_expired",
            "registration challenge expired",
        );
    }

    let req_owner_pubkey: Option<[u8; 32]> = match req.owner_pubkey_b64 {
        Some(ref pk_b64) => match decode_b64_flexible(pk_b64)
            .ok()
            .and_then(|v| v.try_into().ok())
        {
            Some(arr) => Some(arr),
            None => {
                return json_err(
                    StatusCode::BAD_REQUEST,
                    "invalid_pubkey",
                    "owner_pubkey_b64 must be 32 bytes",
                );
            }
        },
        None => None,
    };

    let owner_pubkey: [u8; 32] = match (challenge_owner_pubkey, req_owner_pubkey) {
        (Some(ch_pk), Some(req_pk)) if ch_pk != req_pk => {
            return json_err(
                StatusCode::BAD_REQUEST,
                "owner_key_mismatch",
                "owner_pubkey_b64 does not match challenge",
            );
        }
        (Some(ch_pk), _) => ch_pk,
        (None, Some(req_pk)) => req_pk,
        (None, None) => {
            return json_err(
                StatusCode::BAD_REQUEST,
                "missing_owner_pubkey",
                "owner_pubkey_b64 is required to bind a Passkey",
            );
        }
    };

    let owner_id = OwnerId::from_owner_pubkey(&owner_pubkey);
    // An account created by a build between the rename and the wire-format
    // freeze has a session carrying the renamed owner id, so accept either
    // derivation of the same public key.
    let renamed_owner_id = OwnerId::renamed_from_owner_pubkey(&owner_pubkey);
    let session_matches_owner = |sid: &OwnerId| sid == &owner_id || sid == &renamed_owner_id;
    let header_authed = if extract_bearer_token(&headers).is_some() {
        match authenticate_bearer(&state, &headers).await {
            Ok(s) if s.master_verified && session_matches_owner(&s.owner_id) => true,
            Ok(_) => false,
            Err(resp) => return resp,
        }
    } else {
        false
    };

    let cdj = match decode_b64_flexible(&req.client_data_json_b64) {
        Ok(b) => b,
        Err(_) => {
            return json_err(
                StatusCode::BAD_REQUEST,
                "invalid_client_data",
                "malformed client_data_json_b64",
            );
        }
    };
    let att = match decode_b64_flexible(&req.attestation_object_b64) {
        Ok(b) => b,
        Err(_) => {
            return json_err(
                StatusCode::BAD_REQUEST,
                "invalid_attestation",
                "malformed attestation_object_b64",
            );
        }
    };

    let verified = match state
        .webauthn
        .verify_registration(&challenge_b64url, &cdj, &att)
    {
        Ok(v) => v,
        Err(e) => {
            return json_err(
                StatusCode::UNAUTHORIZED,
                "webauthn_verification_failed",
                e.to_string(),
            );
        }
    };
    let cred_id_b64 = URL_SAFE_NO_PAD.encode(&verified.cred_id);

    let sig_verified = req
        .owner_sig_b64
        .as_deref()
        .and_then(|s| decode_b64_flexible(s).ok())
        .is_some_and(|sig| {
            verify_passkey_bind(&owner_pubkey, &req.challenge_id, &cred_id_b64, &sig).is_ok()
        });
    let master_proven = header_authed
        || authed_owner_id.as_ref().is_some_and(session_matches_owner)
        || sig_verified;
    if !master_proven {
        return json_err(
            StatusCode::UNAUTHORIZED,
            "master_proof_required",
            "binding a Passkey requires a master-verified session or valid owner_sig_b64",
        );
    }

    // An account created by a build between the rename and the wire-format
    // freeze is keyed by the renamed owner id. Look those up under that id as
    // well and keep using it for the passkey/vault rows: inserting them under
    // the current id would collide with the existing row's unique owner public
    // key.
    let existing_account = match state.storage.get_account(&owner_id).await {
        Ok(acc) => acc,
        Err(e) => {
            return json_err(
                StatusCode::INTERNAL_SERVER_ERROR,
                "storage_error",
                e.to_string(),
            );
        }
    };
    let (account, owner_id) = match existing_account {
        Some(acc) => (acc, owner_id.clone()),
        None => {
            let renamed_owner_id = OwnerId::renamed_from_owner_pubkey(&owner_pubkey);
            match state.storage.get_account(&renamed_owner_id).await {
                Ok(Some(acc)) => (acc, renamed_owner_id.clone()),
                Ok(None) => {
                    let name = req
                        .display_name
                        .as_deref()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .unwrap_or("我的账户");
                    match state
                        .storage
                        .upsert_account(&owner_id, &owner_pubkey, name, now)
                        .await
                    {
                        Ok(acc) => (acc, owner_id.clone()),
                        Err(e) => {
                            return json_err(
                                StatusCode::INTERNAL_SERVER_ERROR,
                                "storage_error",
                                e.to_string(),
                            );
                        }
                    }
                }
                Err(e) => {
                    return json_err(
                        StatusCode::INTERNAL_SERVER_ERROR,
                        "storage_error",
                        e.to_string(),
                    );
                }
            }
        }
    };

    let label = req
        .label
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("通行密钥")
        .to_string();
    let rec = PasskeyRecord {
        cred_id_b64: cred_id_b64.clone(),
        owner_id: owner_id.as_str().to_string(),
        label,
        public_key_cose: verified.public_key_cose,
        sign_count: verified.sign_count,
        supports_prf: req.supports_prf || req.vault_wrap.is_some(),
        created_at: now,
        last_used_at: now,
    };
    if let Err(e) = state.storage.insert_passkey(&rec).await {
        return json_err(StatusCode::CONFLICT, "passkey_insert_failed", e.to_string());
    }
    let has_vault_wrap = if let Some(ref vault) = req.vault_wrap {
        if let Err(e) = state
            .storage
            .upsert_vault_wrap(&owner_id, &cred_id_b64, vault, now)
            .await
        {
            return json_err(
                StatusCode::INTERNAL_SERVER_ERROR,
                "vault_store_failed",
                e.to_string(),
            );
        }
        true
    } else {
        false
    };

    let (session_token, session_exp) =
        issue_session(&state, owner_id.clone(), None, None, true, client_ip).await;
    Json(json!({
        "session_token": session_token,
        "owner_id": account.owner_id,
        "owner_short_id": owner_id.short_display(),
        "owner_pubkey_b64": account.owner_pubkey_b64,
        "display_name": account.display_name,
        "cred_id_b64": cred_id_b64,
        "supports_prf": rec.supports_prf,
        "has_vault_wrap": has_vault_wrap,
        "expires_at": session_exp,
    }))
    .into_response()
}

#[derive(Debug, Deserialize)]
pub struct PasskeyVaultUpsertReq {
    pub cred_id_b64: String,
    pub vault_wrap: EncryptedMasterVault,
}

pub async fn passkey_vault_upsert(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(req): Json<PasskeyVaultUpsertReq>,
) -> Response {
    let session = match authenticate_bearer(&state, &headers).await {
        Ok(s) => s,
        Err(resp) => return resp,
    };
    if !session.master_verified {
        return json_err(
            StatusCode::FORBIDDEN,
            "master_auth_required",
            "uploading vault wrap requires master-verified session",
        );
    }
    let canonical_cred = match decode_b64_flexible(&req.cred_id_b64) {
        Ok(bytes) => URL_SAFE_NO_PAD.encode(bytes),
        Err(_) => req.cred_id_b64.clone(),
    };
    let passkey = match state.storage.get_passkey(&canonical_cred).await {
        Ok(Some(pk)) if pk.owner_id == session.owner_id.as_str() => pk,
        Ok(_) => {
            return json_err(
                StatusCode::NOT_FOUND,
                "passkey_not_found",
                "passkey not found",
            );
        }
        Err(e) => {
            return json_err(
                StatusCode::INTERNAL_SERVER_ERROR,
                "storage_error",
                e.to_string(),
            );
        }
    };
    let now = now_unix();
    if let Err(e) = state
        .storage
        .upsert_vault_wrap(
            &session.owner_id,
            &passkey.cred_id_b64,
            &req.vault_wrap,
            now,
        )
        .await
    {
        return json_err(
            StatusCode::INTERNAL_SERVER_ERROR,
            "vault_store_failed",
            e.to_string(),
        );
    }
    Json(json!({
        "ok": true,
        "cred_id_b64": passkey.cred_id_b64,
    }))
    .into_response()
}

pub async fn passkey_login_start(
    State(state): State<AppState>,
    MaybeClientIp(client_ip): MaybeClientIp,
) -> Response {
    let rp_id = match state.webauthn.rp_id() {
        Ok(id) => id.to_string(),
        Err(_) => {
            return json_err(
                StatusCode::SERVICE_UNAVAILABLE,
                "passkey_not_configured",
                "server has not configured OPENUU_RP_ID for Passkey",
            );
        }
    };

    let mut challenge = [0u8; 32];
    rand::rngs::OsRng.fill_bytes(&mut challenge);
    let challenge_b64url = URL_SAFE_NO_PAD.encode(challenge);
    let challenge_id = Uuid::new_v4().to_string();
    let now = now_unix();
    let expires_at = now + CHALLENGE_TTL_SECS;

    if let Err(resp) = insert_auth_challenge(
        &state,
        challenge_id.clone(),
        PendingChallenge::PasskeyLogin {
            challenge_b64url: challenge_b64url.clone(),
            expires_at,
        },
        None,
        client_ip,
        now,
    )
    .await
    {
        return resp;
    }

    Json(json!({
        "challenge_id": challenge_id,
        "challenge_b64url": challenge_b64url,
        "rp_id": rp_id,
        "prf_eval_first_b64": STANDARD.encode(webauthn_prf_eval_first()),
        "expires_at": expires_at,
    }))
    .into_response()
}

#[derive(Debug, Deserialize)]
pub struct PasskeyLoginFinishReq {
    pub challenge_id: String,
    pub credential_id_b64: String,
    pub client_data_json_b64: String,
    pub authenticator_data_b64: String,
    pub signature_b64: String,
}

pub async fn passkey_login_finish(
    State(state): State<AppState>,
    MaybeClientIp(client_ip): MaybeClientIp,
    Json(req): Json<PasskeyLoginFinishReq>,
) -> Response {
    if !state.webauthn.is_enabled() {
        return json_err(
            StatusCode::SERVICE_UNAVAILABLE,
            "passkey_not_configured",
            "server has not configured OPENUU_RP_ID for Passkey",
        );
    }

    let pending = state
        .auth_challenges
        .write()
        .await
        .remove(&req.challenge_id)
        .map(|s| s.challenge);
    let Some(PendingChallenge::PasskeyLogin {
        challenge_b64url,
        expires_at,
    }) = pending
    else {
        return json_err(
            StatusCode::UNAUTHORIZED,
            "invalid_challenge",
            "unknown or expired login challenge",
        );
    };
    let now = now_unix();
    if expires_at < now {
        return json_err(
            StatusCode::UNAUTHORIZED,
            "challenge_expired",
            "login challenge expired",
        );
    }

    let cred_id_bytes = match decode_b64_flexible(&req.credential_id_b64) {
        Ok(b) => b,
        Err(_) => {
            return json_err(
                StatusCode::BAD_REQUEST,
                "invalid_credential_id",
                "malformed credential_id_b64",
            );
        }
    };
    let cred_id_b64 = URL_SAFE_NO_PAD.encode(&cred_id_bytes);
    let passkey = match state.storage.get_passkey(&cred_id_b64).await {
        Ok(Some(pk)) => pk,
        Ok(None) => {
            return json_err(
                StatusCode::UNAUTHORIZED,
                "unknown_passkey",
                "passkey credential not registered",
            );
        }
        Err(e) => {
            return json_err(
                StatusCode::INTERNAL_SERVER_ERROR,
                "storage_error",
                e.to_string(),
            );
        }
    };

    let cdj = match decode_b64_flexible(&req.client_data_json_b64) {
        Ok(b) => b,
        Err(_) => {
            return json_err(
                StatusCode::BAD_REQUEST,
                "invalid_client_data",
                "malformed client_data_json_b64",
            );
        }
    };
    let auth_data = match decode_b64_flexible(&req.authenticator_data_b64) {
        Ok(b) => b,
        Err(_) => {
            return json_err(
                StatusCode::BAD_REQUEST,
                "invalid_authenticator_data",
                "malformed authenticator_data_b64",
            );
        }
    };
    let sig = match decode_b64_flexible(&req.signature_b64) {
        Ok(b) => b,
        Err(_) => {
            return json_err(
                StatusCode::BAD_REQUEST,
                "invalid_signature",
                "malformed signature_b64",
            );
        }
    };

    let verified = match state.webauthn.verify_assertion(AssertionVerifyInput {
        expected_challenge_b64url: &challenge_b64url,
        cred_id: &cred_id_bytes,
        stored_cose_pubkey: &passkey.public_key_cose,
        stored_sign_count: passkey.sign_count,
        client_data_json_bytes: &cdj,
        authenticator_data_bytes: &auth_data,
        signature_bytes: &sig,
    }) {
        Ok(v) => v,
        Err(e) => {
            return json_err(
                StatusCode::UNAUTHORIZED,
                "webauthn_assertion_failed",
                e.to_string(),
            );
        }
    };

    match state
        .storage
        .update_passkey_usage(&cred_id_b64, verified.sign_count, now, None)
        .await
    {
        Ok(true) => {}
        Ok(false) => {
            return json_err(
                StatusCode::UNAUTHORIZED,
                "webauthn_assertion_failed",
                "passkey counter is stale or credential was removed",
            );
        }
        Err(_) => {
            return json_err(
                StatusCode::SERVICE_UNAVAILABLE,
                "storage_error",
                "unable to update passkey usage",
            );
        }
    }

    let owner_id = OwnerId::from_trusted_hex(passkey.owner_id.clone());
    let account = match state.storage.get_account(&owner_id).await {
        Ok(Some(acc)) => acc,
        Ok(None) => {
            return json_err(
                StatusCode::NOT_FOUND,
                "account_not_found",
                "account missing",
            );
        }
        Err(e) => {
            return json_err(
                StatusCode::INTERNAL_SERVER_ERROR,
                "storage_error",
                e.to_string(),
            );
        }
    };
    let vault_wrap = state
        .storage
        .get_vault_wrap(&owner_id, &cred_id_b64)
        .await
        .unwrap_or(None);

    let (session_token, session_exp) =
        issue_session(&state, owner_id.clone(), None, None, true, client_ip).await;
    Json(json!({
        "session_token": session_token,
        "owner_id": account.owner_id,
        "owner_short_id": owner_id.short_display(),
        "owner_pubkey_b64": account.owner_pubkey_b64,
        "display_name": account.display_name,
        "cred_id_b64": cred_id_b64,
        "supports_prf": passkey.supports_prf,
        "vault_wrap": vault_wrap,
        "expires_at": session_exp,
    }))
    .into_response()
}

#[derive(Debug, Deserialize)]
pub struct DeviceChallengeReq {
    pub device_id: String,
    pub actor: DeviceActor,
}

pub async fn device_challenge(
    State(state): State<AppState>,
    MaybeClientIp(client_ip): MaybeClientIp,
    Json(req): Json<DeviceChallengeReq>,
) -> Response {
    let device_id = req.device_id.trim();
    if device_id.is_empty() || device_id.len() > MAX_DEVICE_ID_LEN {
        return json_err(
            StatusCode::BAD_REQUEST,
            "invalid_device_id",
            "device_id must be 1..=128 bytes",
        );
    }
    let mut nonce = [0u8; 32];
    rand::rngs::OsRng.fill_bytes(&mut nonce);
    let challenge_id = Uuid::new_v4().to_string();
    let now = now_unix();
    let expires_at = now + CHALLENGE_TTL_SECS;

    if let Err(resp) = insert_auth_challenge(
        &state,
        challenge_id.clone(),
        PendingChallenge::Device {
            device_id: device_id.to_string(),
            actor: req.actor,
            nonce,
            expires_at,
        },
        Some(format!("dev:{device_id}")),
        client_ip,
        now,
    )
    .await
    {
        return resp;
    }

    Json(json!({
        "challenge_id": challenge_id,
        "nonce_b64": STANDARD.encode(nonce),
        "expires_at": expires_at,
    }))
    .into_response()
}

#[derive(Debug, Deserialize)]
pub struct DeviceVerifyReq {
    pub challenge_id: String,
    pub device_id: String,
    pub actor: DeviceActor,
    pub signature_b64: String,
}

fn verify_subkey_raw(
    key: &DeviceSubkeyVerifyingKey,
    msg: &[u8],
    sig_bytes: &[u8],
) -> Result<(), &'static str> {
    match key {
        DeviceSubkeyVerifyingKey::Ed25519(raw) => {
            let vk = EdVerifyingKey::from_bytes(raw).map_err(|_| "invalid_pubkey")?;
            let sig_arr: [u8; 64] = sig_bytes.try_into().map_err(|_| "invalid_signature")?;
            let sig = EdSignature::from_bytes(&sig_arr);
            vk.verify(msg, &sig).map_err(|_| "invalid_signature")
        }
        DeviceSubkeyVerifyingKey::P256SpkiDer(der) => {
            let vk = P256VerifyingKey::from_public_key_der(der).map_err(|_| "invalid_pubkey")?;
            let sig = P256Signature::from_der(sig_bytes)
                .or_else(|_| P256Signature::from_slice(sig_bytes))
                .map_err(|_| "invalid_signature")?;
            vk.verify(msg, &sig).map_err(|_| "invalid_signature")
        }
    }
}

pub async fn device_verify(
    State(state): State<AppState>,
    MaybeClientIp(client_ip): MaybeClientIp,
    Json(req): Json<DeviceVerifyReq>,
) -> Response {
    let pending = state
        .auth_challenges
        .write()
        .await
        .remove(&req.challenge_id)
        .map(|s| s.challenge);
    let Some(PendingChallenge::Device {
        device_id,
        actor,
        nonce,
        expires_at,
    }) = pending
    else {
        return json_err(
            StatusCode::UNAUTHORIZED,
            "invalid_challenge",
            "unknown or expired device challenge",
        );
    };
    let now = now_unix();
    if expires_at < now {
        return json_err(
            StatusCode::UNAUTHORIZED,
            "challenge_expired",
            "device challenge expired",
        );
    }
    if device_id != req.device_id || actor != req.actor {
        return json_err(
            StatusCode::UNAUTHORIZED,
            "challenge_mismatch",
            "device_id or actor mismatch",
        );
    }

    let device = match state.storage.get_device(&req.device_id).await {
        Ok(Some(d)) => d,
        Ok(None) => {
            return json_err(
                StatusCode::NOT_FOUND,
                "device_not_found",
                "device is not enrolled",
            );
        }
        Err(e) => {
            return json_err(
                StatusCode::INTERNAL_SERVER_ERROR,
                "storage_error",
                e.to_string(),
            );
        }
    };
    if device.revoked {
        return json_err(
            StatusCode::FORBIDDEN,
            "device_revoked",
            "device has been revoked",
        );
    }

    let cert: DeviceCertificate = match serde_json::from_str(&device.device_cert_json) {
        Ok(c) => c,
        Err(e) => {
            return json_err(
                StatusCode::INTERNAL_SERVER_ERROR,
                "corrupt_device_cert",
                e.to_string(),
            );
        }
    };
    let sig_bytes = match decode_b64_flexible(&req.signature_b64) {
        Ok(b) => b,
        Err(_) => {
            return json_err(
                StatusCode::BAD_REQUEST,
                "invalid_signature",
                "malformed signature_b64",
            );
        }
    };

    let verify_res = match req.actor {
        DeviceActor::Controller => verify_subkey_raw(&cert.device_pubkey, &nonce, &sig_bytes),
        DeviceActor::Host => {
            let Some(ref host_pk_b64) = cert.host_pubkey_b64 else {
                return json_err(
                    StatusCode::FORBIDDEN,
                    "host_actor_not_enabled",
                    "device certificate does not authorize a host identity",
                );
            };
            let host_pk_arr: [u8; 32] = match decode_b64_flexible(host_pk_b64)
                .ok()
                .and_then(|v| v.try_into().ok())
            {
                Some(arr) => arr,
                None => {
                    return json_err(
                        StatusCode::INTERNAL_SERVER_ERROR,
                        "invalid_host_pubkey",
                        "invalid host_pubkey_b64 in stored certificate",
                    );
                }
            };
            verify_subkey_raw(
                &DeviceSubkeyVerifyingKey::Ed25519(host_pk_arr),
                &nonce,
                &sig_bytes,
            )
        }
    };
    if let Err(code) = verify_res {
        return json_err(
            StatusCode::UNAUTHORIZED,
            code,
            "device challenge signature verification failed",
        );
    }

    let _ = state
        .storage
        .touch_device_seen(&device.device_id, now)
        .await;
    let owner_id = OwnerId::from_trusted_hex(device.owner_id.clone());
    let (session_token, session_exp) = issue_session(
        &state,
        owner_id.clone(),
        Some(device.device_id.clone()),
        Some(req.actor),
        false,
        client_ip,
    )
    .await;

    Json(json!({
        "session_token": session_token,
        "owner_id": owner_id.as_str(),
        "device_id": device.device_id,
        "actor": req.actor,
        "expires_at": session_exp,
    }))
    .into_response()
}

async fn authorize_passkey_admin(
    state: &AppState,
    session: &SessionInfo,
    headers: &HeaderMap,
    action: &str,
    target: &str,
) -> Result<(), Response> {
    if session.actor == Some(DeviceActor::Host) {
        return Err(json_err(
            StatusCode::FORBIDDEN,
            "host_actor_forbidden",
            "host device tokens cannot manage account passkeys",
        ));
    }
    if session.master_verified {
        return Ok(());
    }
    // The header names are wire identifiers: a pre-rename client signs with the
    // pre-rename header names, so both spellings are accepted.
    let ts_raw = headers
        .get("x-openuu-timestamp")
        .or_else(|| headers.get("x-rsdesk-timestamp"))
        .and_then(|v| v.to_str().ok());
    let sig_raw = headers
        .get("x-openuu-owner-sig")
        .or_else(|| headers.get("x-rsdesk-owner-sig"))
        .and_then(|v| v.to_str().ok());
    let (Some(ts_str), Some(sig_b64)) = (ts_raw, sig_raw) else {
        return Err(json_err(
            StatusCode::UNAUTHORIZED,
            "owner_auth_required",
            "passkey management requires a master-verified session or signed owner authorization",
        ));
    };
    let ts: i64 = ts_str.trim().parse().map_err(|_| {
        json_err(
            StatusCode::UNAUTHORIZED,
            "invalid_owner_timestamp",
            "malformed X-openuu-Timestamp / X-rsdesk-Timestamp",
        )
    })?;
    let now = now_unix();
    if (now - ts).abs() > CHALLENGE_TTL_SECS {
        return Err(json_err(
            StatusCode::UNAUTHORIZED,
            "owner_sig_expired",
            "owner authorization timestamp outside allowed window",
        ));
    }
    let sig = decode_b64_flexible(sig_b64).map_err(|_| {
        json_err(
            StatusCode::UNAUTHORIZED,
            "invalid_owner_sig",
            "malformed X-openuu-Owner-Sig / X-rsdesk-Owner-Sig",
        )
    })?;
    let acc = state
        .storage
        .get_account(&session.owner_id)
        .await
        .map_err(|e| {
            json_err(
                StatusCode::INTERNAL_SERVER_ERROR,
                "storage_error",
                e.to_string(),
            )
        })?
        .ok_or_else(|| {
            json_err(
                StatusCode::NOT_FOUND,
                "account_not_found",
                "account not found",
            )
        })?;
    let owner_pk = acc.owner_pubkey_bytes().map_err(|e| {
        json_err(
            StatusCode::INTERNAL_SERVER_ERROR,
            "storage_error",
            e.to_string(),
        )
    })?;
    verify_passkey_admin(&owner_pk, action, target, ts, &sig).map_err(|_| {
        json_err(
            StatusCode::UNAUTHORIZED,
            "invalid_owner_sig",
            "owner signature verification failed",
        )
    })
}

pub async fn list_passkeys(State(state): State<AppState>, headers: HeaderMap) -> Response {
    let session = match authenticate_bearer(&state, &headers).await {
        Ok(s) => s,
        Err(resp) => return resp,
    };
    if let Err(resp) = authorize_passkey_admin(&state, &session, &headers, "list", "").await {
        return resp;
    }
    let list = match state.storage.list_passkeys(&session.owner_id).await {
        Ok(l) => l,
        Err(e) => {
            return json_err(
                StatusCode::INTERNAL_SERVER_ERROR,
                "storage_error",
                e.to_string(),
            );
        }
    };
    let mut items = Vec::with_capacity(list.len());
    for pk in list {
        let has_vault = state
            .storage
            .get_vault_wrap(&session.owner_id, &pk.cred_id_b64)
            .await
            .ok()
            .flatten()
            .is_some();
        items.push(json!({
            "cred_id_b64": pk.cred_id_b64,
            "label": pk.label,
            "supports_prf": pk.supports_prf,
            "has_vault_wrap": has_vault,
            "created_at": pk.created_at,
            "last_used_at": pk.last_used_at,
        }));
    }
    Json(json!({ "passkeys": items })).into_response()
}

pub async fn delete_passkey(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(cred_id): Path<String>,
) -> Response {
    let session = match authenticate_bearer(&state, &headers).await {
        Ok(s) => s,
        Err(resp) => return resp,
    };
    if let Err(resp) = authorize_passkey_admin(&state, &session, &headers, "delete", &cred_id).await
    {
        return resp;
    }
    match state
        .storage
        .delete_passkey(&session.owner_id, &cred_id)
        .await
    {
        Ok(true) => Json(json!({ "deleted": true })).into_response(),
        Ok(false) => json_err(
            StatusCode::NOT_FOUND,
            "passkey_not_found",
            "passkey not found",
        ),
        Err(e) => json_err(
            StatusCode::INTERNAL_SERVER_ERROR,
            "storage_error",
            e.to_string(),
        ),
    }
}

#[derive(Debug, Deserialize)]
pub struct RevocationsQuery {
    #[serde(default)]
    pub since_seq: u64,
}

pub async fn list_revocations(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<RevocationsQuery>,
) -> Response {
    let session = match authenticate_bearer(&state, &headers).await {
        Ok(s) => s,
        Err(resp) => return resp,
    };
    let snapshot = match state
        .storage
        .start_revocation(&session.owner_id, query.since_seq)
        .await
    {
        Ok(snapshot) => snapshot,
        Err(e) => {
            return json_err(
                StatusCode::INTERNAL_SERVER_ERROR,
                "storage_error",
                e.to_string(),
            );
        }
    };
    Json(json!({
        "owner_id": session.owner_id.as_str(),
        "revocations": snapshot.missing_events,
        "max_revocation_seq": snapshot.next_seq - 1,
    }))
    .into_response()
}

pub async fn list_devices(State(state): State<AppState>, headers: HeaderMap) -> Response {
    let session = match authenticate_bearer(&state, &headers).await {
        Ok(s) => s,
        Err(resp) => return resp,
    };
    let devices = match state.build_directory_summaries(&session.owner_id).await {
        Ok(d) => d,
        Err(e) => {
            return json_err(
                StatusCode::INTERNAL_SERVER_ERROR,
                "storage_error",
                e.to_string(),
            );
        }
    };
    let snapshot = match state.storage.start_revocation(&session.owner_id, 0).await {
        Ok(snapshot) => snapshot,
        Err(e) => {
            return json_err(
                StatusCode::INTERNAL_SERVER_ERROR,
                "storage_error",
                e.to_string(),
            );
        }
    };
    Json(json!({
        "owner_id": session.owner_id.as_str(),
        "devices": devices,
        "revocations": snapshot.missing_events,
        "max_revocation_seq": snapshot.next_seq - 1,
    }))
    .into_response()
}

#[derive(Debug, Deserialize)]
pub struct EnrollDeviceReq {
    pub display_name: String,
    pub device_cert: DeviceCertificate,
}

pub async fn enroll_device(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(req): Json<EnrollDeviceReq>,
) -> Response {
    let session = match authenticate_bearer(&state, &headers).await {
        Ok(s) => s,
        Err(resp) => return resp,
    };
    let now = now_unix();
    let rec = match state
        .storage
        .enroll_device(&session.owner_id, &req.display_name, &req.device_cert, now)
        .await
    {
        Ok(r) => r,
        Err(e) => {
            let msg = e.to_string();
            let status = if msg.contains("device_revoked") {
                StatusCode::FORBIDDEN
            } else {
                StatusCode::BAD_REQUEST
            };
            return json_err(status, "enroll_failed", msg);
        }
    };
    let online = state
        .is_device_online_for_owner(&session.owner_id, &rec)
        .await;
    state.broadcast_directory_snapshot(&session.owner_id).await;
    Json(device_record_to_summary(&rec, online)).into_response()
}

#[derive(Debug, Deserialize)]
pub struct PatchDeviceReq {
    pub display_name: Option<String>,
    pub sharing_enabled: Option<bool>,
}

pub async fn patch_device(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(device_id): Path<String>,
    Json(req): Json<PatchDeviceReq>,
) -> Response {
    let session = match authenticate_bearer(&state, &headers).await {
        Ok(s) => s,
        Err(resp) => return resp,
    };
    if req.sharing_enabled.is_some() && session.device_id.as_deref() != Some(device_id.as_str()) {
        return json_err(
            StatusCode::FORBIDDEN,
            "forbidden_sharing_toggle",
            "only the device itself may update sharing_enabled",
        );
    }
    let updated = match state
        .storage
        .update_device_meta(
            &session.owner_id,
            &device_id,
            req.display_name.as_deref(),
            req.sharing_enabled,
        )
        .await
    {
        Ok(Some(rec)) => rec,
        Ok(None) => {
            return json_err(
                StatusCode::NOT_FOUND,
                "device_not_found",
                "device not found or revoked",
            );
        }
        Err(e) => {
            return json_err(
                StatusCode::BAD_REQUEST,
                "invalid_device_update",
                e.to_string(),
            );
        }
    };

    if req.display_name.is_some() {
        state
            .broadcast_owner_message(
                &session.owner_id,
                None,
                &SignalMessage::DeviceRenamed {
                    device_id: updated.device_id.clone(),
                    display_name: updated.display_name.clone(),
                },
            )
            .await;
    }

    let online = state
        .is_device_online_for_owner(&session.owner_id, &updated)
        .await;

    if req.sharing_enabled.is_some() {
        state
            .broadcast_owner_message(
                &session.owner_id,
                None,
                &SignalMessage::DevicePresenceChanged {
                    device_id: updated.device_id.clone(),
                    online,
                    last_seen_at: updated.last_seen_at,
                    sharing_enabled: updated.sharing_enabled,
                },
            )
            .await;
    }

    Json(device_record_to_summary(&updated, online)).into_response()
}

#[derive(Debug, Deserialize, Default)]
pub struct RevokeStartReq {
    #[serde(default)]
    pub known_seq: u64,
}

pub async fn revoke_start(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(_device_id): Path<String>,
    body: Option<Json<RevokeStartReq>>,
) -> Response {
    let session = match authenticate_bearer(&state, &headers).await {
        Ok(s) => s,
        Err(resp) => return resp,
    };
    let known_seq = body.map(|b| b.0.known_seq).unwrap_or(0);
    match state
        .storage
        .start_revocation(&session.owner_id, known_seq)
        .await
    {
        Ok(info) => Json(info).into_response(),
        Err(e) => json_err(
            StatusCode::INTERNAL_SERVER_ERROR,
            "storage_error",
            e.to_string(),
        ),
    }
}

#[derive(Debug, Deserialize)]
pub struct RevokeFinishReq {
    pub event: RevocationEvent,
}

pub async fn revoke_finish(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(device_id): Path<String>,
    Json(req): Json<RevokeFinishReq>,
) -> Response {
    let session = match authenticate_bearer(&state, &headers).await {
        Ok(s) => s,
        Err(resp) => return resp,
    };
    if req.event.revoked_device_id != device_id {
        return json_err(
            StatusCode::BAD_REQUEST,
            "device_id_mismatch",
            "path device_id does not match signed revocation event",
        );
    }

    match state
        .storage
        .finish_revocation(&session.owner_id, &req.event)
        .await
    {
        Ok(()) => {
            // Invalidate active bearer tokens for the revoked device.
            state.sessions.write().await.retain(|_, s| {
                !(s.owner_id == session.owner_id
                    && s.device_id.as_deref() == Some(device_id.as_str()))
            });
            // Kick the revoked device's WS connections and push RevocationSync to all other devices.
            state
                .kick_and_broadcast_revocation(&session.owner_id, &req.event)
                .await;
            Json(json!({
                "ok": true,
                "seq": req.event.seq,
                "revoked_device_id": req.event.revoked_device_id,
            }))
            .into_response()
        }
        Err(conflict) => {
            if conflict.message.contains("sequence conflict") {
                (
                    StatusCode::CONFLICT,
                    Json(json!({
                        "error": "revocation_seq_conflict",
                        "next_seq": conflict.next_seq,
                        "missing_events": conflict.missing_events,
                        "message": conflict.message,
                    })),
                )
                    .into_response()
            } else {
                json_err(
                    StatusCode::BAD_REQUEST,
                    "invalid_revocation",
                    conflict.message,
                )
            }
        }
    }
}

#[derive(Debug, Deserialize)]
pub struct QrSlotPostReq {
    pub slot_id: Option<String>,
    pub envelope: Value,
}

#[derive(Debug, Serialize)]
struct QrSlotPostResp {
    slot_id: String,
    expires_at: i64,
}

pub async fn qr_slot_put(
    State(state): State<AppState>,
    MaybeClientIp(client_ip): MaybeClientIp,
    headers: HeaderMap,
    Json(req): Json<QrSlotPostReq>,
) -> Response {
    let session = match authenticate_bearer(&state, &headers).await {
        Ok(s) => s,
        Err(resp) => return resp,
    };
    if req.slot_id.is_some() {
        return json_err(
            StatusCode::BAD_REQUEST,
            "slot_id_not_allowed",
            "slot_id is server-assigned and cannot be supplied by client",
        );
    }
    let slot_id = Uuid::new_v4().to_string();
    let env_bytes = serde_json::to_vec(&req.envelope)
        .map(|v| v.len())
        .unwrap_or(usize::MAX);
    if env_bytes > MAX_QR_ENVELOPE_BYTES {
        return json_err(
            StatusCode::PAYLOAD_TOO_LARGE,
            "envelope_too_large",
            "QR enrollment envelope exceeds 16 KiB limit",
        );
    }
    let now = now_unix();
    let expires_at = now + QR_SLOT_TTL_SECS;
    let issued_seq = state.alloc_item_seq();
    let mut slots = state.qr_slots.write().await;
    slots.retain(|_, v| v.expires_at >= now);
    let owner_count = slots
        .values()
        .filter(|v| v.owner_id == session.owner_id)
        .count();
    if owner_count >= MAX_QR_SLOTS_PER_OWNER {
        return json_err(
            StatusCode::TOO_MANY_REQUESTS,
            "qr_slots_owner_limit",
            "too many active QR enrollment slots for this account",
        );
    }
    if let Some(ip) = client_ip {
        let ip_count = slots.values().filter(|v| v.client_ip == Some(ip)).count();
        if ip_count >= MAX_QR_SLOTS_PER_IP {
            return json_err(
                StatusCode::TOO_MANY_REQUESTS,
                "qr_slots_ip_limit",
                "too many active QR enrollment slots from this client",
            );
        }
    }
    if slots.len() >= MAX_QR_SLOTS {
        return json_err(
            StatusCode::TOO_MANY_REQUESTS,
            "qr_slots_full",
            "too many active QR enrollment slots",
        );
    }
    slots.insert(
        slot_id.clone(),
        QrSlotEntry {
            owner_id: session.owner_id,
            envelope: req.envelope,
            expires_at,
            client_ip,
            issued_seq,
        },
    );
    Json(QrSlotPostResp {
        slot_id,
        expires_at,
    })
    .into_response()
}

pub async fn qr_slot_take(State(state): State<AppState>, Path(slot_id): Path<String>) -> Response {
    let now = now_unix();
    let mut slots = state.qr_slots.write().await;
    slots.retain(|_, v| v.expires_at >= now);
    match slots.remove(&slot_id) {
        Some(entry) if entry.expires_at >= now => Json(json!({
            "slot_id": slot_id,
            "envelope": entry.envelope,
        }))
        .into_response(),
        _ => json_err(
            StatusCode::NOT_FOUND,
            "slot_not_found",
            "QR enrollment slot is empty or expired",
        ),
    }
}
