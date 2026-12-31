//! What an offer waits for before its peer is made: the readiness answer and the ICE servers,
//! fetched together, and a readiness answer taken when the controller's signature was checked.

use std::future::Future;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::anyhow;
use openuu_core::auth::HostIdentity;
use tokio::task::JoinHandle;
use webrtc::ice_transport::ice_server::RTCIceServer;

use super::ice_cache::IceCache;
use super::{
    AccountSessionCtx, HostAuthError, IceFetchError, fetch_ice_servers_with_client, now_unix_secs,
};
use crate::{DaemonError, HostDaemon};

/// A readiness answer is only what the host says about its state for this long after it was taken.
pub(super) const READY_FOR: Duration = Duration::from_secs(2);

/// A readiness check started before the offer it may answer.
pub(super) struct Readiness {
    pub(super) started: Instant,
    pub(super) check: JoinHandle<Result<(), DaemonError>>,
}

impl Readiness {
    pub(super) fn start(daemon: Arc<Mutex<HostDaemon>>) -> Self {
        Self {
            started: Instant::now(),
            check: tokio::spawn(super::check_offer_readiness(daemon)),
        }
    }
}

/// The readiness an offer is answered with: the check started at the signature when it is still
/// fresh, else a check made now.
pub(super) async fn offer_readiness(
    prepared: Option<Readiness>,
    daemon: &Arc<Mutex<HostDaemon>>,
) -> Result<(), DaemonError> {
    if let Some(prepared) = prepared.filter(|p| p.started.elapsed() <= READY_FOR) {
        match prepared.check.await {
            // Another controller's session overtook it, which says nothing about this Mac.
            Ok(Err(DaemonError::Auth(_))) => {}
            Ok(ready) => return ready,
            Err(err) => return Err(DaemonError::Bridge(err.to_string())),
        }
    }
    super::check_offer_readiness(Arc::clone(daemon)).await
}

/// The readiness and the ICE servers of an offer, asked for together.
pub(super) async fn ready_and_ice<T>(
    prepared: Option<Readiness>,
    service: bool,
    daemon: &Arc<Mutex<HostDaemon>>,
    ice: impl Future<Output = T>,
) -> (Result<(), DaemonError>, T) {
    let ready = async {
        if service {
            offer_readiness(prepared, daemon).await
        } else {
            Ok(())
        }
    };
    tokio::join!(ready, ice)
}

/// The time as the ICE cache counts it.
pub(super) fn now_unix() -> u64 {
    now_unix_secs().max(0) as u64
}

/// What an offer gets as its ICE servers. A device revoked while its account token was refreshed
/// is revoked: the caller ends the session.
pub(super) enum IceForOffer {
    Servers(Vec<RTCIceServer>),
    Revoked,
    Failed(anyhow::Error),
}

/// The ICE servers for an offer: kept or fetched. An account host refreshes its token first, and a
/// 401 from the service is answered with a refreshed token, as it always was.
pub(super) async fn ice_for_offer(
    ice: &mut IceCache,
    account: Option<&mut AccountSessionCtx>,
    identity: &HostIdentity,
    client: &reqwest::Client,
    target: (&str, &str),
) -> IceForOffer {
    let (signal_url, host_id) = target;
    let now = now_unix();
    let Some(ctx) = account else {
        let fetched = ice
            .servers(now, || {
                fetch_ice_servers_with_client(client, signal_url, host_id, None)
            })
            .await;
        return match fetched {
            Ok(servers) => IceForOffer::Servers(servers),
            Err(IceFetchError::Unauthorized) => {
                IceForOffer::Failed(anyhow!("ice-config returned 401 unauthorized"))
            }
            Err(IceFetchError::Other(err)) => IceForOffer::Failed(err),
        };
    };
    if let Err(HostAuthError::DeviceRevoked) =
        super::refresh_host_token_if_needed(client, ctx, identity, false).await
    {
        return IceForOffer::Revoked;
    }
    let fetched = ice
        .servers(now, || {
            fetch_ice_servers_with_client(client, signal_url, host_id, Some(&ctx.session_token))
        })
        .await;
    match fetched {
        Ok(servers) => IceForOffer::Servers(servers),
        Err(IceFetchError::Unauthorized) => {
            match super::refresh_host_token_if_needed(client, ctx, identity, true).await {
                Ok(()) => {
                    let fetched = ice
                        .servers(now, || {
                            fetch_ice_servers_with_client(
                                client,
                                signal_url,
                                host_id,
                                Some(&ctx.session_token),
                            )
                        })
                        .await;
                    match fetched {
                        Ok(servers) => IceForOffer::Servers(servers),
                        Err(IceFetchError::Unauthorized) => IceForOffer::Failed(anyhow!(
                            "ice-config returned 401 after token refresh"
                        )),
                        Err(IceFetchError::Other(err)) => IceForOffer::Failed(err),
                    }
                }
                Err(HostAuthError::DeviceRevoked) => IceForOffer::Revoked,
                Err(HostAuthError::Other(err)) => IceForOffer::Failed(err),
            }
        }
        Err(IceFetchError::Other(err)) => IceForOffer::Failed(err),
    }
}

/// Starts fetching the ICE servers in the background, with the token an account host holds.
pub(super) fn prefetch_ice(
    ice: &mut IceCache,
    account: Option<&AccountSessionCtx>,
    client: &reqwest::Client,
    target: (&str, &str),
) {
    let token = account.map(|ctx| ctx.session_token.clone());
    let client = client.clone();
    let (signal_url, host_id) = (target.0.to_owned(), target.1.to_owned());
    ice.prefetch(now_unix(), move || async move {
        fetch_ice_servers_with_client(&client, &signal_url, &host_id, token.as_deref()).await
    });
}
