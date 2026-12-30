use std::collections::VecDeque;

use portable_atomic::{AtomicBool, AtomicU64};

use arc_swap::ArcSwapOption;
use tokio::sync::oneshot;
use util::sync::Mutex as SyncMutex;

use super::agent_selector::ANSWER_WITHIN;
use super::agent_transport::*;
use super::agent_ttl::SocketPath;
use super::*;
use crate::candidate::candidate_base::CandidateBaseConfig;
use crate::candidate::candidate_peer_reflexive::CandidatePeerReflexiveConfig;
use crate::util::*;

/// Packets that arrive before the agent has its remote credentials, kept in arrival order.
const HELD_PACKETS_MAX: usize = 64;
/// First wait before a STUN question is sent again, then twice the previous wait (RFC 5389 7.2.1).
const STUN_RETRANSMIT_FIRST: Duration = Duration::from_millis(500);
/// One failed read is not the end of a socket: on Windows a datagram socket reads the ICMP answers to what it sent as
/// errors, and a check with a low TTL draws one from the router it dies at. This many in a row are.
const READ_FAILURES_MAX: u32 = 10;
const READ_AGAIN_AFTER: Duration = Duration::from_millis(20);

/// Completes when the agent starts, which drops the sender of its start signal.
async fn wait_for_start(started_ch: &mut Option<broadcast::Receiver<()>>) {
    if let Some(rx) = started_ch {
        let _ = rx.recv().await;
    }
}

/// By the wall clock. When that was set back behind `at`, the time counts from now on: a silent path would look alive
/// until the clock has caught up.
fn time_since(at: &SyncMutex<SystemTime>) -> Duration {
    let mut at = at.lock();
    let now = SystemTime::now();
    now.duration_since(*at).unwrap_or_else(|_| {
        *at = now;
        Duration::ZERO
    })
}

/// Whether something that proves the peer's credentials has come from the remote candidate `c`.
fn was_checked(c: &(dyn Candidate + Send + Sync)) -> bool {
    c.last_received() > std::time::UNIX_EPOCH
}

/// Whether a pair in the connecting phase is checked again, given the checks sent so far. The
/// first check goes at once; the gaps are then 50, 100 and 200 ms, and 200 ms after that. Once two
/// seconds passed without an answer they grow to a second.
fn check_due(sent: u16, schedule: &CheckSchedule, now: Instant) -> bool {
    let (Some(last), Some(first)) = (schedule.last, schedule.first) else {
        return true;
    };
    let gap = match sent {
        1 => Duration::from_millis(50),
        2 => Duration::from_millis(100),
        _ if now.duration_since(first) >= Duration::from_secs(2) => Duration::from_secs(1),
        _ => Duration::from_millis(200),
    };
    now.duration_since(last) >= gap
}

pub type ChanCandidateTx =
    Arc<Mutex<Option<mpsc::Sender<Option<Arc<dyn Candidate + Send + Sync>>>>>>;

#[derive(Default)]
pub(crate) struct UfragPwd {
    pub(crate) local_ufrag: String,
    pub(crate) local_pwd: String,
    pub(crate) remote_ufrag: String,
    pub(crate) remote_pwd: String,
}

pub struct AgentInternal {
    // State owned by the taskLoop
    pub(crate) on_connected_tx: Mutex<Option<mpsc::Sender<()>>>,
    pub(crate) on_connected_rx: Mutex<Option<mpsc::Receiver<()>>>,

    // State for closing
    pub(crate) done_tx: Mutex<Option<mpsc::Sender<()>>>,
    // force candidate to be contacted immediately (instead of waiting for task ticker)
    pub(crate) force_candidate_contact_tx: mpsc::Sender<bool>,
    pub(crate) done_and_force_candidate_contact_rx:
        Mutex<Option<(mpsc::Receiver<()>, mpsc::Receiver<bool>)>>,

    pub(crate) chan_candidate_tx: ChanCandidateTx,
    pub(crate) chan_candidate_pair_tx: Mutex<Option<mpsc::Sender<()>>>,
    pub(crate) chan_state_tx: Mutex<Option<mpsc::Sender<ConnectionState>>>,

    pub(crate) on_connection_state_change_hdlr: ArcSwapOption<Mutex<OnConnectionStateChangeHdlrFn>>,
    pub(crate) on_selected_candidate_pair_change_hdlr:
        ArcSwapOption<Mutex<OnSelectedCandidatePairChangeHdlrFn>>,
    pub(crate) on_candidate_hdlr: ArcSwapOption<Mutex<OnCandidateHdlrFn>>,

    pub(crate) tie_breaker: AtomicU64,
    pub(crate) is_controlling: AtomicBool,
    pub(crate) lite: AtomicBool,

    pub(crate) start_time: SyncMutex<Instant>,
    pub(crate) nominated_pair: Mutex<Option<Arc<CandidatePair>>>,
    // When the selected pair was selected; a marked peer switches at most every two seconds
    pub(crate) selected_at: SyncMutex<Instant>,
    // When the peer was last heard on the selected pair, or that pair was selected. By the wall clock, as an Instant
    // stands still while a Mac sleeps, and the peer has given up on us by then.
    pub(crate) heard_at: SyncMutex<SystemTime>,
    // When it last answered a check of the selected pair, or that pair was selected
    answered_at: SyncMutex<SystemTime>,
    // The remote ufrag carries OPENUU_UFRAG_MARK: the peer nominates with every first check
    pub(crate) remote_openuu: AtomicBool,

    pub(crate) connection_state: AtomicU8, //ConnectionState,

    pub(crate) started_ch_tx: Mutex<Option<broadcast::Sender<()>>>,

    pub(crate) ufrag_pwd: Mutex<UfragPwd>,

    pub(crate) local_candidates: Mutex<HashMap<NetworkType, Vec<Arc<dyn Candidate + Send + Sync>>>>,
    pub(crate) mappings: Mutex<Vec<crate::port_map::Mapping>>,
    pub(crate) remote_candidates:
        Mutex<HashMap<NetworkType, Vec<Arc<dyn Candidate + Send + Sync>>>>,

    // LRU of outbound Binding request Transaction IDs
    pub(crate) pending_binding_requests: Mutex<Vec<BindingRequest>>,

    // Server reflexive questions asked from a socket whose reader is running (query_mapped_address)
    pending_stun_queries: Mutex<Vec<(TransactionId, oneshot::Sender<SocketAddr>)>>,

    // What the opening TTL knows about each host socket, and the server reflexive candidates
    // held back until their socket's opening packet has left (agent_ttl.rs).
    pub(crate) socket_paths: SyncMutex<HashMap<SocketAddr, SocketPath>>,
    pub(crate) held_srflx: SyncMutex<Vec<Arc<dyn Candidate + Send + Sync>>>,
    pub(crate) remote_creds_at: SyncMutex<Option<Instant>>,

    pub(crate) agent_conn: Arc<AgentConn>,

    // the following variables won't be changed after init_with_defaults()
    pub(crate) insecure_skip_verify: bool,
    pub(crate) host_acceptance_min_wait: Duration,
    pub(crate) srflx_acceptance_min_wait: Duration,
    pub(crate) prflx_acceptance_min_wait: Duration,
    pub(crate) relay_acceptance_min_wait: Duration,
    // How long connectivity checks can fail before the ICE Agent
    // goes to disconnected
    pub(crate) disconnected_timeout: Duration,
    // How long connectivity checks can fail before the ICE Agent
    // goes to failed
    pub(crate) failed_timeout: Duration,
    // How often should we send keepalive packets?
    // 0 means never
    pub(crate) keepalive_interval: Duration,
    // How often should we run our internal taskLoop to check for state changes when connecting
    pub(crate) check_interval: Duration,
}

impl AgentInternal {
    pub(super) fn new(config: &AgentConfig) -> (Self, ChanReceivers) {
        let (chan_state_tx, chan_state_rx) = mpsc::channel(1);
        let (chan_candidate_tx, chan_candidate_rx) = mpsc::channel(1);
        let (chan_candidate_pair_tx, chan_candidate_pair_rx) = mpsc::channel(1);
        let (on_connected_tx, on_connected_rx) = mpsc::channel(1);
        let (done_tx, done_rx) = mpsc::channel(1);
        let (force_candidate_contact_tx, force_candidate_contact_rx) = mpsc::channel(1);
        let (started_ch_tx, _) = broadcast::channel(1);

        let ai = AgentInternal {
            on_connected_tx: Mutex::new(Some(on_connected_tx)),
            on_connected_rx: Mutex::new(Some(on_connected_rx)),

            done_tx: Mutex::new(Some(done_tx)),
            force_candidate_contact_tx,
            done_and_force_candidate_contact_rx: Mutex::new(Some((
                done_rx,
                force_candidate_contact_rx,
            ))),

            chan_candidate_tx: Arc::new(Mutex::new(Some(chan_candidate_tx))),
            chan_candidate_pair_tx: Mutex::new(Some(chan_candidate_pair_tx)),
            chan_state_tx: Mutex::new(Some(chan_state_tx)),

            on_connection_state_change_hdlr: ArcSwapOption::empty(),
            on_selected_candidate_pair_change_hdlr: ArcSwapOption::empty(),
            on_candidate_hdlr: ArcSwapOption::empty(),

            tie_breaker: AtomicU64::new(rand::random::<u64>()),
            is_controlling: AtomicBool::new(config.is_controlling),
            lite: AtomicBool::new(config.lite),

            start_time: SyncMutex::new(Instant::now()),
            nominated_pair: Mutex::new(None),
            selected_at: SyncMutex::new(Instant::now()),
            heard_at: SyncMutex::new(SystemTime::now()),
            answered_at: SyncMutex::new(SystemTime::now()),
            remote_openuu: AtomicBool::new(false),

            connection_state: AtomicU8::new(ConnectionState::New as u8),

            insecure_skip_verify: config.insecure_skip_verify,

            started_ch_tx: Mutex::new(Some(started_ch_tx)),

            //won't change after init_with_defaults()
            host_acceptance_min_wait: Duration::from_secs(0),
            srflx_acceptance_min_wait: Duration::from_secs(0),
            prflx_acceptance_min_wait: Duration::from_secs(0),
            relay_acceptance_min_wait: Duration::from_secs(0),

            // How long connectivity checks can fail before the ICE Agent
            // goes to disconnected
            disconnected_timeout: Duration::from_secs(0),

            // How long connectivity checks can fail before the ICE Agent
            // goes to failed
            failed_timeout: Duration::from_secs(0),

            // How often should we send keepalive packets?
            // 0 means never
            keepalive_interval: Duration::from_secs(0),

            // How often should we run our internal taskLoop to check for state changes when connecting
            check_interval: Duration::from_secs(0),

            ufrag_pwd: Mutex::new(UfragPwd::default()),

            local_candidates: Mutex::new(HashMap::new()),
            mappings: Mutex::new(vec![]),
            remote_candidates: Mutex::new(HashMap::new()),

            // LRU of outbound Binding request Transaction IDs
            pending_binding_requests: Mutex::new(vec![]),

            pending_stun_queries: Mutex::new(vec![]),

            socket_paths: SyncMutex::new(HashMap::new()),
            held_srflx: SyncMutex::new(vec![]),
            remote_creds_at: SyncMutex::new(None),

            // AgentConn
            agent_conn: Arc::new(AgentConn::new()),
        };

        let chan_receivers = ChanReceivers {
            chan_state_rx,
            chan_candidate_rx,
            chan_candidate_pair_rx,
        };
        (ai, chan_receivers)
    }
    pub(crate) async fn start_connectivity_checks(
        self: &Arc<Self>,
        is_controlling: bool,
        remote_ufrag: String,
        remote_pwd: String,
    ) -> Result<()> {
        {
            let started_ch_tx = self.started_ch_tx.lock().await;
            if started_ch_tx.is_none() {
                return Err(Error::ErrMultipleStart);
            }
        }

        log::debug!(
            "Started agent: isControlling? {is_controlling}, remoteUfrag: {remote_ufrag}, remotePwd: {remote_pwd}"
        );
        self.set_remote_credentials(remote_ufrag, remote_pwd)
            .await?;
        self.is_controlling.store(is_controlling, Ordering::SeqCst);
        self.start().await;
        {
            let mut started_ch_tx = self.started_ch_tx.lock().await;
            started_ch_tx.take();
        }

        self.update_connection_state(ConnectionState::Checking)
            .await;

        self.request_connectivity_check();

        self.connectivity_checks().await;

        Ok(())
    }

    async fn contact(
        &self,
        last_connection_state: &mut ConnectionState,
        checking_duration: &mut Instant,
    ) {
        if self.connection_state.load(Ordering::SeqCst) == ConnectionState::Failed as u8 {
            // The connection is currently failed so don't send any checks
            // In the future it may be restarted though
            *last_connection_state = self.connection_state.load(Ordering::SeqCst).into();
            return;
        }
        if self.connection_state.load(Ordering::SeqCst) == ConnectionState::Checking as u8 {
            // We have just entered checking for the first time so update our checking timer
            if *last_connection_state as u8 != self.connection_state.load(Ordering::SeqCst) {
                *checking_duration = Instant::now();
            }

            // We have been in checking longer then Disconnect+Failed timeout, set the connection to Failed
            if Instant::now()
                .checked_duration_since(*checking_duration)
                .unwrap_or_else(|| Duration::from_secs(0))
                > self.disconnected_timeout + self.failed_timeout
            {
                self.update_connection_state(ConnectionState::Failed).await;
                *last_connection_state = self.connection_state.load(Ordering::SeqCst).into();
                return;
            }
        }

        self.announce_unheld().await;
        self.contact_candidates().await;

        *last_connection_state = self.connection_state.load(Ordering::SeqCst).into();
    }

    async fn connectivity_checks(self: &Arc<Self>) {
        const ZERO_DURATION: Duration = Duration::from_secs(0);
        let mut last_connection_state = ConnectionState::Unspecified;
        let mut checking_duration = Instant::now();
        let (check_interval, keepalive_interval, disconnected_timeout, failed_timeout) = (
            self.check_interval,
            self.keepalive_interval,
            self.disconnected_timeout,
            self.failed_timeout,
        );

        let done_and_force_candidate_contact_rx = {
            let mut done_and_force_candidate_contact_rx =
                self.done_and_force_candidate_contact_rx.lock().await;
            done_and_force_candidate_contact_rx.take()
        };

        if let Some((mut done_rx, mut force_candidate_contact_rx)) =
            done_and_force_candidate_contact_rx
        {
            let ai = Arc::clone(self);
            tokio::spawn(async move {
                loop {
                    let mut interval = match last_connection_state {
                        ConnectionState::Connected | ConnectionState::Disconnected => {
                            PATH_CHECK_INTERVAL
                        }
                        _ => DEFAULT_CHECK_INTERVAL,
                    };

                    let mut update_interval = |x: Duration| {
                        if x != ZERO_DURATION && (interval == ZERO_DURATION || interval > x) {
                            interval = x;
                        }
                    };

                    match last_connection_state {
                        ConnectionState::New | ConnectionState::Checking => {
                            // While connecting, check candidates more frequently
                            update_interval(check_interval);
                        }
                        ConnectionState::Connected | ConnectionState::Disconnected => {
                            update_interval(keepalive_interval);
                        }
                        _ => {}
                    };
                    // Ensure we run our task loop as quickly as the minimum of our various configured timeouts
                    update_interval(disconnected_timeout);
                    update_interval(failed_timeout);

                    let t = tokio::time::sleep(interval);
                    tokio::pin!(t);

                    tokio::select! {
                        _ = t.as_mut() => {
                            ai.contact(&mut last_connection_state, &mut checking_duration).await;
                        },
                        _ = force_candidate_contact_rx.recv() => {
                            ai.contact(&mut last_connection_state, &mut checking_duration).await;
                        },
                        _ = done_rx.recv() => {
                            return;
                        }
                    }
                }
            });
        }
    }

    pub(crate) async fn update_connection_state(&self, new_state: ConnectionState) {
        if self.connection_state.load(Ordering::SeqCst) != new_state as u8 {
            // Connection has gone to failed, release all gathered candidates
            if new_state == ConnectionState::Failed {
                self.delete_all_candidates().await;
            }

            log::info!(
                "[{}]: Setting new connection state: {}",
                self.get_name(),
                new_state
            );
            self.connection_state
                .store(new_state as u8, Ordering::SeqCst);

            // Call handler after finishing current task since we may be holding the agent lock
            // and the handler may also require it
            {
                let chan_state_tx = self.chan_state_tx.lock().await;
                if let Some(tx) = &*chan_state_tx {
                    let _ = tx.send(new_state).await;
                }
            }
        }
    }

    pub(crate) async fn set_selected_pair(&self, p: Option<Arc<CandidatePair>>) {
        log::trace!(
            "[{}]: Set selected candidate pair: {:?}",
            self.get_name(),
            p
        );

        if let Some(p) = p {
            *self.selected_at.lock() = Instant::now();
            *self.heard_at.lock() = SystemTime::now();
            self.note_answered();
            // What is shown of the way is read from the stats of the nominated pair, which is the one in use.
            if let Some(before) = self.agent_conn.selected_pair.swap(Some(Arc::clone(&p))) {
                before.nominated.store(false, Ordering::SeqCst);
            }
            p.nominated.store(true, Ordering::SeqCst);

            self.update_connection_state(ConnectionState::Connected)
                .await;

            // Notify when the selected pair changes
            {
                let chan_candidate_pair_tx = self.chan_candidate_pair_tx.lock().await;
                if let Some(tx) = &*chan_candidate_pair_tx {
                    let _ = tx.send(()).await;
                }
            }

            // Signal connected
            {
                let mut on_connected_tx = self.on_connected_tx.lock().await;
                on_connected_tx.take();
            }
        } else {
            self.agent_conn.selected_pair.store(None);
        }
    }

    /// Selects `p` if nothing is selected yet. Several sockets are read at once, and one of them decides.
    pub(crate) async fn select_first(&self, p: &Arc<CandidatePair>) -> bool {
        let none: Option<Arc<CandidatePair>> = None;
        let before = self
            .agent_conn
            .selected_pair
            .compare_and_swap(&none, Some(Arc::clone(p)));
        if before.is_some() {
            return false;
        }
        self.set_selected_pair(Some(Arc::clone(p))).await;
        true
    }

    /// How long the selected pair has been silent. The peer may be heard on another pair all the while, which says
    /// nothing about this one.
    pub(crate) fn silent_for(&self) -> Duration {
        time_since(&self.heard_at)
    }

    /// How long no check of the selected pair has been answered.
    pub(crate) fn unanswered_for(&self) -> Duration {
        time_since(&self.answered_at)
    }

    pub(crate) fn note_answered(&self) {
        *self.answered_at.lock() = SystemTime::now();
    }

    /// Notes a packet of the peer, which came to `local` from `remote`.
    fn note_heard(
        &self,
        local: &Arc<dyn Candidate + Send + Sync>,
        remote: &Arc<dyn Candidate + Send + Sync>,
    ) {
        remote.seen(false);
        let selected = self.agent_conn.selected_pair.load();
        if selected
            .as_ref()
            .is_some_and(|p| p.local.addr() == local.addr() && p.remote.addr() == remote.addr())
        {
            *self.heard_at.lock() = SystemTime::now();
        }
    }

    pub(crate) async fn ping_all_candidates(&self, nominate: bool) {
        log::trace!("[{}]: pinging all candidates", self.get_name(),);

        let now = Instant::now();
        let mut pairs: Vec<(
            Arc<dyn Candidate + Send + Sync>,
            Arc<dyn Candidate + Send + Sync>,
        )> = vec![];

        {
            let checklist = self.agent_conn.checklist.lock().await;
            if checklist.is_empty() {
                log::warn!(
                    "[{}]: pingAllCandidates called with no candidate pairs. Connection is not possible yet.",
                    self.get_name(),
                );
            }
            for p in &*checklist {
                let p_state = p.state.load(Ordering::SeqCst);
                if p_state == CandidatePairState::Waiting as u8 {
                    p.state
                        .store(CandidatePairState::InProgress as u8, Ordering::SeqCst);
                } else if p_state != CandidatePairState::InProgress as u8 {
                    continue;
                }

                let mut schedule = p.schedule.lock();
                let sent = p.binding_request_count.load(Ordering::SeqCst);
                if !check_due(sent, &schedule, now) {
                    continue;
                }
                p.binding_request_count.fetch_add(1, Ordering::SeqCst);
                schedule.first.get_or_insert(now);
                schedule.last = Some(now);
                pairs.push((p.local.clone(), p.remote.clone()));
            }
        }

        for (local, remote) in pairs {
            if nominate {
                self.send_nomination(&local, &remote, false).await;
            } else {
                self.ping_candidate(&local, &remote).await;
            }
        }
    }

    pub(crate) async fn add_pair(
        &self,
        local: Arc<dyn Candidate + Send + Sync>,
        remote: Arc<dyn Candidate + Send + Sync>,
    ) {
        let p = Arc::new(CandidatePair::new(
            local,
            remote,
            self.is_controlling.load(Ordering::SeqCst),
        ));
        let mut checklist = self.agent_conn.checklist.lock().await;
        checklist.push(p);
    }

    pub(crate) async fn find_pair(
        &self,
        local: &Arc<dyn Candidate + Send + Sync>,
        remote: &Arc<dyn Candidate + Send + Sync>,
    ) -> Option<Arc<CandidatePair>> {
        let checklist = self.agent_conn.checklist.lock().await;
        for p in &*checklist {
            if p.local.equal(&**local) && p.remote.equal(&**remote) {
                return Some(p.clone());
            }
        }
        None
    }

    /// Checks if the selected pair is (still) valid.
    /// Note: the caller should hold the agent lock.
    pub(crate) async fn validate_selected_pair(&self) -> bool {
        let valid = self.agent_conn.get_selected_pair().is_some();
        let disconnected_time = self.silent_for();

        if valid {
            // Only allow transitions to failed if a.failedTimeout is non-zero
            let mut total_time_to_failure = self.failed_timeout;
            if total_time_to_failure != Duration::from_secs(0) {
                total_time_to_failure += self.disconnected_timeout;
            }

            if total_time_to_failure != Duration::from_secs(0)
                && disconnected_time > total_time_to_failure
            {
                self.update_connection_state(ConnectionState::Failed).await;
            } else if self.disconnected_timeout != Duration::from_secs(0)
                && disconnected_time > self.disconnected_timeout
            {
                self.update_connection_state(ConnectionState::Disconnected)
                    .await;
            } else {
                self.update_connection_state(ConnectionState::Connected)
                    .await;
            }
        }

        valid
    }

    /// Sends STUN Binding Indications to the selected pair.
    /// if no packet has been sent on that pair in the last keepaliveInterval.
    /// Note: the caller should hold the agent lock.
    pub(crate) async fn check_keepalive(&self) {
        let Some(selected) = self.agent_conn.get_selected_pair() else {
            return;
        };
        let quiet = SystemTime::now()
            .duration_since(selected.local.last_sent())
            .map_or(true, |quiet| quiet > self.keepalive_interval);
        if (self.keepalive_interval != Duration::from_secs(0))
            && (quiet || (self.silent_for() > self.keepalive_interval))
        {
            // we use binding request instead of indication to support refresh consent schemas
            // see https://tools.ietf.org/html/rfc7675
            self.probe(&selected).await;
        }
    }

    pub(crate) fn request_connectivity_check(&self) {
        let _ = self.force_candidate_contact_tx.try_send(true);
    }

    /// Assumes you are holding the lock (must be execute using a.run).
    pub(crate) async fn add_remote_candidate(&self, c: &Arc<dyn Candidate + Send + Sync>) {
        let network_type = c.network_type();

        let revealed = {
            let mut remote_candidates = self.remote_candidates.lock().await;
            let cands = remote_candidates.entry(network_type).or_default();
            if cands.iter().any(|cand| cand.equal(&**c)) {
                return;
            }
            let revealed = cands.iter_mut().find(|cand| {
                cand.candidate_type() == CandidateType::PeerReflexive && cand.addr() == c.addr()
            });
            if let Some(revealed) = revealed {
                Some(std::mem::replace(revealed, c.clone()))
            } else {
                cands.push(c.clone());
                None
            }
        };
        if let Some(revealed) = revealed {
            self.replace_remote(&revealed, c).await;
            return;
        }

        let mut local_cands = vec![];
        {
            let local_candidates = self.local_candidates.lock().await;
            if let Some(cands) = local_candidates.get(&network_type) {
                local_cands.clone_from(cands);
            }
        }

        for cand in local_cands {
            if cand.get_conn().is_some() && crate::util::may_pair(&*cand, &**c) {
                self.add_pair(cand, c.clone()).await;
            }
        }

        let hosts: Vec<_> = {
            let local_candidates = self.local_candidates.lock().await;
            local_candidates
                .values()
                .flatten()
                .filter(|cand| cand.get_conn().is_some())
                .cloned()
                .collect()
        };
        for host in &hosts {
            self.open_toward(host, c.addr()).await;
        }
        self.announce_unheld().await;

        self.request_connectivity_check();
    }

    /// Puts a remote candidate the peer told us of in the place of the one that a check from the same address had
    /// revealed. Only the told one says whether the pair is relayed.
    async fn replace_remote(
        &self,
        revealed: &Arc<dyn Candidate + Send + Sync>,
        told: &Arc<dyn Candidate + Send + Sync>,
    ) {
        if was_checked(&**revealed) {
            told.seen(false);
        }
        let selected = self.agent_conn.get_selected_pair();
        let mut nominated = self.nominated_pair.lock().await;
        let mut now_selected = None;
        for p in self.agent_conn.checklist.lock().await.iter_mut() {
            if !p.remote.equal(&**revealed) {
                continue;
            }
            let pair = Arc::new(p.with_remote(Arc::clone(told)));
            if selected.as_deref().is_some_and(|s| *s == **p) {
                now_selected = Some(Arc::clone(&pair));
            }
            if nominated.as_deref().is_some_and(|n| *n == **p) {
                *nominated = Some(Arc::clone(&pair));
            }
            *p = pair;
        }
        drop(nominated);
        if now_selected.is_some() {
            self.set_selected_pair(now_selected).await;
        }
    }

    /// Fails once the agent is closed. The candidate is then the caller's to close.
    pub(crate) async fn add_candidate(
        self: &Arc<Self>,
        c: &Arc<dyn Candidate + Send + Sync>,
    ) -> Result<()> {
        let initialized_ch = {
            let started_ch_tx = self.started_ch_tx.lock().await;
            (*started_ch_tx).as_ref().map(|tx| tx.subscribe())
        };

        self.start_candidate(c, initialized_ch).await;
        self.announce_candidate(c).await
    }

    /// Announces a local candidate to the peer. A candidate with a socket of its own forms pairs
    /// with the remote candidates. A server reflexive candidate that shares its base's socket
    /// forms none: the base pairs for it, and its checks arrive on the base's socket.
    pub(crate) async fn announce_candidate(
        &self,
        c: &Arc<dyn Candidate + Send + Sync>,
    ) -> Result<()> {
        {
            // Decided under the lock that lets the held ones go, or this one could come too late for that.
            let mut held = self.held_srflx.lock();
            if self.holds(c) {
                held.push(c.clone());
                return Ok(());
            }
        }
        let result = self.announce_now(c).await;
        self.announce_unheld().await;
        result
    }

    /// Adds a local candidate to the announced ones, pairs it and asks for checks.
    pub(crate) async fn announce_now(&self, c: &Arc<dyn Candidate + Send + Sync>) -> Result<()> {
        let network_type = c.network_type();
        {
            let mut local_candidates = self.local_candidates.lock().await;
            // Under the lock that the close takes to let the candidates go, after it took this.
            if self.done_tx.lock().await.is_none() {
                return Err(Error::ErrClosed);
            }
            for cand in local_candidates.get(&network_type).into_iter().flatten() {
                if cand.equal(&**c) {
                    if let Err(err) = c.close().await {
                        log::warn!(
                            "[{}]: Failed to close duplicate candidate: {}",
                            self.get_name(),
                            err
                        );
                    }
                    //TODO: why return?
                    return Ok(());
                }
            }

            if let Some(cands) = local_candidates.get_mut(&network_type) {
                cands.push(c.clone());
            } else {
                local_candidates.insert(network_type, vec![c.clone()]);
            }
        }
        self.note_announced(c);

        if c.get_conn().is_some() {
            let mut remote_cands = vec![];
            {
                let remote_candidates = self.remote_candidates.lock().await;
                if let Some(cands) = remote_candidates.get(&network_type) {
                    remote_cands.clone_from(cands);
                }
            }

            for cand in &remote_cands {
                self.open_toward(c, cand.addr()).await;
            }
            for cand in remote_cands {
                if crate::util::may_pair(&**c, &*cand) {
                    self.add_pair(c.clone(), cand).await;
                }
            }
        }

        self.request_connectivity_check();
        {
            let chan_candidate_tx = self.chan_candidate_tx.lock().await;
            if let Some(tx) = &*chan_candidate_tx {
                let _ = tx.send(Some(c.clone())).await;
            }
        }

        Ok(())
    }

    pub(crate) async fn close(&self) -> Result<()> {
        {
            let mut done_tx = self.done_tx.lock().await;
            if done_tx.is_none() {
                return Err(Error::ErrClosed);
            }
            done_tx.take();
        };
        self.delete_all_candidates().await;
        // The pairs hold the sockets as well, and the system closes one when nothing holds it any more.
        self.agent_conn.checklist.lock().await.clear();
        self.nominated_pair.lock().await.take();
        self.agent_conn.selected_pair.store(None);
        {
            let mut started_ch_tx = self.started_ch_tx.lock().await;
            started_ch_tx.take();
        }

        self.agent_conn.buffer.close().await;

        self.update_connection_state(ConnectionState::Closed).await;

        {
            let mut chan_candidate_tx = self.chan_candidate_tx.lock().await;
            chan_candidate_tx.take();
        }
        {
            let mut chan_candidate_pair_tx = self.chan_candidate_pair_tx.lock().await;
            chan_candidate_pair_tx.take();
        }
        {
            let mut chan_state_tx = self.chan_state_tx.lock().await;
            chan_state_tx.take();
        }

        self.agent_conn.done.store(true, Ordering::SeqCst);

        Ok(())
    }

    /// Holds a port mapping until the agent closes. One that comes after that ends at once, and the
    /// answer is false.
    pub(crate) async fn keep_mapping(&self, mapping: crate::port_map::Mapping) -> bool {
        let mut mappings = self.mappings.lock().await;
        let open = self.done_tx.lock().await.is_some();
        if open {
            mappings.push(mapping);
        }
        open
    }

    /// Remove all candidates.
    /// This closes any listening sockets and removes both the local and remote candidate lists.
    ///
    /// This is used for restarts, failures and on close.
    pub(crate) async fn delete_all_candidates(&self) {
        {
            let mut local_candidates = self.local_candidates.lock().await;
            for cs in local_candidates.values_mut() {
                for c in cs {
                    if let Err(err) = c.close().await {
                        log::warn!(
                            "[{}]: Failed to close candidate {}: {}",
                            self.get_name(),
                            c,
                            err
                        );
                    }
                }
            }
            local_candidates.clear();
        }

        {
            let mut remote_candidates = self.remote_candidates.lock().await;
            for cs in remote_candidates.values_mut() {
                for c in cs {
                    if let Err(err) = c.close().await {
                        log::warn!(
                            "[{}]: Failed to close candidate {}: {}",
                            self.get_name(),
                            c,
                            err
                        );
                    }
                }
            }
            remote_candidates.clear();
        }
        self.held_srflx.lock().clear();
        self.socket_paths.lock().clear();
        self.mappings.lock().await.clear();
    }

    pub(crate) async fn find_remote_candidate(
        &self,
        network_type: NetworkType,
        addr: SocketAddr,
    ) -> Option<Arc<dyn Candidate + Send + Sync>> {
        let (ip, port) = (addr.ip(), addr.port());

        let remote_candidates = self.remote_candidates.lock().await;
        if let Some(cands) = remote_candidates.get(&network_type) {
            for c in cands {
                if c.address() == ip.to_string() && c.port() == port {
                    return Some(c.clone());
                }
            }
        }
        None
    }

    pub(crate) async fn send_binding_request(
        &self,
        m: &Message,
        local: &Arc<dyn Candidate + Send + Sync>,
        remote: &Arc<dyn Candidate + Send + Sync>,
    ) {
        log::trace!(
            "[{}]: ping STUN from {} to {}",
            self.get_name(),
            local,
            remote
        );

        self.invalidate_pending_binding_requests(Instant::now())
            .await;
        {
            let mut pending_binding_requests = self.pending_binding_requests.lock().await;
            pending_binding_requests.push(BindingRequest {
                timestamp: Instant::now(),
                transaction_id: m.transaction_id,
                destination: remote.addr(),
                is_use_candidate: m.contains(ATTR_USE_CANDIDATE),
            });
        }

        self.send_check(m, local, remote).await;
    }

    pub(crate) async fn send_binding_success(
        &self,
        m: &Message,
        local: &Arc<dyn Candidate + Send + Sync>,
        remote: &Arc<dyn Candidate + Send + Sync>,
    ) {
        let addr = remote.addr();
        let (ip, port) = (addr.ip(), addr.port());
        let local_pwd = {
            let ufrag_pwd = self.ufrag_pwd.lock().await;
            ufrag_pwd.local_pwd.clone()
        };

        let (out, result) = {
            let mut out = Message::new();
            let result = out.build(&[
                Box::new(m.clone()),
                Box::new(BINDING_SUCCESS),
                Box::new(XorMappedAddress { ip, port }),
                Box::new(MessageIntegrity::new_short_term_integrity(local_pwd)),
                Box::new(FINGERPRINT),
            ]);
            (out, result)
        };

        if let Err(err) = result {
            log::warn!(
                "[{}]: Failed to handle inbound ICE from: {} to: {} error: {}",
                self.get_name(),
                local,
                remote,
                err
            );
        } else {
            self.send_stun(&out, local, remote).await;
        }
    }

    /// Removes pending binding requests that are over `maxBindingRequestTimeout` old Let HTO be the
    /// transaction timeout, which SHOULD be 2*RTT if RTT is known or 500 ms otherwise.
    ///
    /// reference: (IETF ref-8445)[https://tools.ietf.org/html/rfc8445#appendix-B.1].
    pub(crate) async fn invalidate_pending_binding_requests(&self, filter_time: Instant) {
        let mut pending_binding_requests = self.pending_binding_requests.lock().await;
        let initial_size = pending_binding_requests.len();

        let mut temp = vec![];
        for binding_request in pending_binding_requests.drain(..) {
            if filter_time
                .checked_duration_since(binding_request.timestamp)
                .map(|duration| duration < MAX_BINDING_REQUEST_TIMEOUT)
                .unwrap_or(true)
            {
                temp.push(binding_request);
            }
        }

        *pending_binding_requests = temp;
        let bind_requests_removed = initial_size - pending_binding_requests.len();
        if bind_requests_removed > 0 {
            log::trace!(
                "[{}]: Discarded {} binding requests because they expired",
                self.get_name(),
                bind_requests_removed
            );
        }
    }

    /// Assert that the passed `TransactionID` is in our `pendingBindingRequests` and returns the
    /// destination, If the bindingRequest was valid remove it from our pending cache.
    pub(crate) async fn handle_inbound_binding_success(
        &self,
        id: TransactionId,
    ) -> Option<BindingRequest> {
        self.invalidate_pending_binding_requests(Instant::now())
            .await;

        let mut pending_binding_requests = self.pending_binding_requests.lock().await;
        for i in 0..pending_binding_requests.len() {
            if pending_binding_requests[i].transaction_id == id {
                let valid_binding_request = pending_binding_requests.remove(i);
                return Some(valid_binding_request);
            }
        }
        None
    }

    /// Processes STUN traffic from a remote candidate.
    pub(crate) async fn handle_inbound(
        &self,
        m: &mut Message,
        local: &Arc<dyn Candidate + Send + Sync>,
        remote: SocketAddr,
    ) {
        if m.typ.method != METHOD_BINDING
            || !(m.typ.class == CLASS_SUCCESS_RESPONSE
                || m.typ.class == CLASS_REQUEST
                || m.typ.class == CLASS_INDICATION)
        {
            log::trace!(
                "[{}]: unhandled STUN from {} to {} class({}) method({})",
                self.get_name(),
                remote,
                local,
                m.typ.class,
                m.typ.method
            );
            return;
        }

        if self.is_controlling.load(Ordering::SeqCst) {
            if m.contains(ATTR_ICE_CONTROLLING) {
                log::debug!(
                    "[{}]: inbound isControlling && a.isControlling == true",
                    self.get_name(),
                );
                return;
            } else if m.contains(ATTR_USE_CANDIDATE) {
                log::debug!(
                    "[{}]: useCandidate && a.isControlling == true",
                    self.get_name(),
                );
                return;
            }
        } else if m.contains(ATTR_ICE_CONTROLLED) {
            log::debug!(
                "[{}]: inbound isControlled && a.isControlling == false",
                self.get_name(),
            );
            return;
        }

        let mut remote_candidate = self
            .find_remote_candidate(local.network_type(), remote)
            .await;
        if m.typ.class == CLASS_SUCCESS_RESPONSE {
            {
                let ufrag_pwd = self.ufrag_pwd.lock().await;
                if let Err(err) =
                    assert_inbound_message_integrity(m, ufrag_pwd.remote_pwd.as_bytes())
                {
                    log::warn!(
                        "[{}]: discard message from ({}), {}",
                        self.get_name(),
                        remote,
                        err
                    );
                    return;
                }
            }

            self.note_arrival(local.addr(), remote);
            if let Some(rc) = &remote_candidate {
                self.handle_success_response(m, local, rc, remote).await;
            } else {
                log::warn!(
                    "[{}]: discard success message from ({}), no such remote",
                    self.get_name(),
                    remote
                );
                return;
            }
        } else if m.typ.class == CLASS_REQUEST {
            {
                let ufrag_pwd = self.ufrag_pwd.lock().await;
                let username =
                    ufrag_pwd.local_ufrag.clone() + ":" + ufrag_pwd.remote_ufrag.as_str();
                if let Err(err) = assert_inbound_username(m, &username) {
                    log::warn!(
                        "[{}]: discard message from ({}), {}",
                        self.get_name(),
                        remote,
                        err
                    );
                    return;
                } else if let Err(err) =
                    assert_inbound_message_integrity(m, ufrag_pwd.local_pwd.as_bytes())
                {
                    log::warn!(
                        "[{}]: discard message from ({}), {}",
                        self.get_name(),
                        remote,
                        err
                    );
                    return;
                }
            }

            // Before the check that answers it, which is to get through.
            self.note_arrival(local.addr(), remote);
            if remote_candidate.is_none() {
                let network_type = if remote.is_ipv6() {
                    NetworkType::Udp6
                } else {
                    NetworkType::Udp4
                };
                let (ip, port) = (remote.ip(), remote.port());

                let prflx_candidate_config = CandidatePeerReflexiveConfig {
                    base_config: CandidateBaseConfig {
                        network: network_type.to_string(),
                        address: ip.to_string(),
                        port,
                        component: local.component(),
                        ..CandidateBaseConfig::default()
                    },
                    rel_addr: "".to_owned(),
                    rel_port: 0,
                };

                match prflx_candidate_config.new_candidate_peer_reflexive() {
                    Ok(prflx_candidate) => remote_candidate = Some(Arc::new(prflx_candidate)),
                    Err(err) => {
                        log::error!(
                            "[{}]: Failed to create new remote prflx candidate ({})",
                            self.get_name(),
                            err
                        );
                        return;
                    }
                };

                log::debug!(
                    "[{}]: adding a new peer-reflexive candidate: {} ",
                    self.get_name(),
                    remote
                );
                if let Some(rc) = &remote_candidate {
                    self.add_remote_candidate(rc).await;
                }
            }

            log::trace!(
                "[{}]: inbound STUN (Request) from {} to {}",
                self.get_name(),
                remote,
                local
            );

            if let Some(rc) = &remote_candidate {
                self.handle_binding_request(m, local, rc).await;
            }
        }

        // An indication carries no proof of who sent it.
        if let Some(rc) = remote_candidate.filter(|_| m.typ.class != CLASS_INDICATION) {
            self.note_heard(local, &rc);
        }
    }

    /// Processes non STUN traffic from a remote candidate, and returns true if it is an actual
    /// remote candidate. The peer uses a path only once it has checked it, so nothing of its own comes from an address
    /// before a check from there did.
    pub(crate) async fn validate_non_stun_traffic(
        &self,
        local: &Arc<dyn Candidate + Send + Sync>,
        remote: SocketAddr,
    ) -> bool {
        // Nearly every packet comes from the candidate in use.
        let in_use = self
            .agent_conn
            .get_selected_pair()
            .filter(|p| p.remote.addr() == remote)
            .map(|p| Arc::clone(&p.remote));
        let known = match in_use {
            Some(c) => Some(c),
            None => {
                self.find_remote_candidate(local.network_type(), remote)
                    .await
            }
        };
        let Some(c) = known.filter(|c| was_checked(&**c)) else {
            return false;
        };
        self.note_heard(local, &c);
        true
    }

    /// Sets the credentials of the remote agent.
    pub(crate) async fn set_remote_credentials(
        &self,
        remote_ufrag: String,
        remote_pwd: String,
    ) -> Result<()> {
        *self.remote_creds_at.lock() = Some(Instant::now());
        if remote_ufrag.is_empty() {
            return Err(Error::ErrRemoteUfragEmpty);
        } else if remote_pwd.is_empty() {
            return Err(Error::ErrRemotePwdEmpty);
        }

        let mut ufrag_pwd = self.ufrag_pwd.lock().await;
        self.remote_openuu
            .store(remote_ufrag.ends_with(OPENUU_UFRAG_MARK), Ordering::SeqCst);
        ufrag_pwd.remote_ufrag = remote_ufrag;
        ufrag_pwd.remote_pwd = remote_pwd;
        Ok(())
    }

    /// The first packet to a peer over a relay waits until the server has let that peer in, which takes a round trip and
    /// far longer when a datagram is lost. It waits in a task of its own, for no longer than an answer to it would count.
    pub(crate) async fn send_stun(
        &self,
        msg: &Message,
        local: &Arc<dyn Candidate + Send + Sync>,
        remote: &Arc<dyn Candidate + Send + Sync>,
    ) {
        let name = self.get_name().to_owned();
        let (raw, relayed) = (
            msg.raw.clone(),
            local.candidate_type() == CandidateType::Relay,
        );
        let (local, remote) = (Arc::clone(local), Arc::clone(remote));
        let sending = async move {
            if let Err(err) = local.write_to(&raw, &*remote).await {
                log::trace!("[{name}]: failed to send STUN message: {err}");
            }
        };
        if relayed {
            tokio::spawn(tokio::time::timeout(MAX_BINDING_REQUEST_TIMEOUT, sending));
        } else {
            sending.await;
        }
    }

    /// Runs the candidate using the provided connection.
    async fn start_candidate(
        self: &Arc<Self>,
        candidate: &Arc<dyn Candidate + Send + Sync>,
        initialized_ch: Option<broadcast::Receiver<()>>,
    ) {
        let (closed_ch_tx, closed_ch_rx) = broadcast::channel(1);
        {
            let closed_ch = candidate.get_closed_ch();
            let mut closed = closed_ch.lock().await;
            *closed = Some(closed_ch_tx);
        }

        let cand = Arc::clone(candidate);
        if let Some(conn) = candidate.get_conn() {
            let conn = Arc::clone(conn);
            let addr = candidate.addr();
            let ai = Arc::clone(self);
            tokio::spawn(async move {
                let reading =
                    ai.recv_loop(Arc::clone(&cand), closed_ch_rx, initialized_ch, conn, addr);
                match reading.await {
                    Error::ErrClosed => {}
                    err => {
                        log::warn!("[{}]: the socket of {cand} is gone: {err}", ai.get_name());
                        ai.give_up_socket(&cand).await;
                    }
                }
            });
        } else {
            log::error!("[{}]: Can't start due to conn is_none", self.get_name(),);
        }
    }

    /// Nothing will come over the pairs of `lost` any more. When the selected one is among them, another takes over, or
    /// the connection has failed: at once when no other is left, and after a while when none of those left answers. Only
    /// a marked peer follows to another pair.
    async fn give_up_socket(&self, lost: &Arc<dyn Candidate + Send + Sync>) {
        for cands in self.local_candidates.lock().await.values_mut() {
            cands.retain(|c| !Arc::ptr_eq(c, lost));
        }
        let another_left = {
            let mut checklist = self.agent_conn.checklist.lock().await;
            checklist.retain(|p| !p.local.equal(&**lost));
            checklist
                .iter()
                .any(|p| p.state.load(Ordering::SeqCst) != CandidatePairState::Failed as u8)
        };
        let selected = self.agent_conn.get_selected_pair();
        let selected = selected.filter(|p| p.local.equal(&**lost));
        if let Some(selected) = &selected {
            if another_left && self.remote_openuu.load(Ordering::SeqCst) {
                selected
                    .state
                    .store(CandidatePairState::Failed as u8, Ordering::SeqCst);
                self.request_connectivity_check();
            } else {
                self.update_connection_state(ConnectionState::Failed).await;
            }
        }
        let _ = lost.close().await;

        let Some(selected) = selected else { return };
        // The side that leads takes two round trips more to notice, and its word takes half a one.
        let round_trip = selected.schedule.lock().rtt.unwrap_or_default();
        tokio::time::sleep(ANSWER_WITHIN + 3 * round_trip).await;
        let still_selected = self.agent_conn.get_selected_pair();
        if still_selected.is_some_and(|p| Arc::ptr_eq(&p, &selected))
            && self.connection_state.load(Ordering::SeqCst) != ConnectionState::Closed as u8
        {
            self.update_connection_state(ConnectionState::Failed).await;
        }
    }

    pub(super) fn start_on_connection_state_change_routine(
        self: &Arc<Self>,
        mut chan_state_rx: mpsc::Receiver<ConnectionState>,
        mut chan_candidate_rx: mpsc::Receiver<Option<Arc<dyn Candidate + Send + Sync>>>,
        mut chan_candidate_pair_rx: mpsc::Receiver<()>,
    ) {
        let ai = Arc::clone(self);
        tokio::spawn(async move {
            // CandidatePair and ConnectionState are usually changed at once.
            // Blocking one by the other one causes deadlock.
            while chan_candidate_pair_rx.recv().await.is_some() {
                if let (Some(cb), Some(p)) = (
                    &*ai.on_selected_candidate_pair_change_hdlr.load(),
                    &*ai.agent_conn.selected_pair.load(),
                ) {
                    let mut f = cb.lock().await;
                    f(&p.local, &p.remote).await;
                }
            }
        });

        let ai = Arc::clone(self);
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    opt_state = chan_state_rx.recv() => {
                        if let Some(s) = opt_state {
                            if let Some(handler) = &*ai.on_connection_state_change_hdlr.load() {
                                let mut f = handler.lock().await;
                                f(s).await;
                            }
                        } else {
                            while let Some(c) = chan_candidate_rx.recv().await {
                                if let Some(handler) = &*ai.on_candidate_hdlr.load() {
                                    let mut f = handler.lock().await;
                                    f(c).await;
                                }
                            }
                            break;
                        }
                    },
                    opt_cand = chan_candidate_rx.recv() => {
                        if let Some(c) = opt_cand {
                            if let Some(handler) = &*ai.on_candidate_hdlr.load() {
                                let mut f = handler.lock().await;
                                f(c).await;
                            }
                        } else {
                            while let Some(s) = chan_state_rx.recv().await {
                                if let Some(handler) = &*ai.on_connection_state_change_hdlr.load() {
                                    let mut f = handler.lock().await;
                                    f(s).await;
                                }
                            }
                            break;
                        }
                    }
                }
            }
        });
    }

    /// Asks `server` for the address it sees `conn` at. The socket's reader gives the answer to
    /// `deliver_stun_answer`, so this works before the agent starts.
    pub(crate) async fn query_mapped_address(
        &self,
        conn: &Arc<dyn util::Conn + Send + Sync>,
        server: SocketAddr,
        deadline: Duration,
    ) -> Result<SocketAddr> {
        let mut request = Message::new();
        request.build(&[Box::new(BINDING_REQUEST), Box::new(TransactionId::new())])?;
        let id = request.transaction_id;

        let (tx, mut rx) = oneshot::channel();
        self.pending_stun_queries.lock().await.push((id, tx));
        let started = Instant::now();
        let mut wait = STUN_RETRANSMIT_FIRST;
        let outcome: std::result::Result<SocketAddr, String> = loop {
            if let Err(err) = crate::util::send_on(conn, &request.raw, server, None).await {
                break Err(err.to_string());
            }
            let left = deadline.saturating_sub(started.elapsed());
            match tokio::time::timeout(wait.min(left), &mut rx).await {
                Ok(Ok(mapped)) => break Ok(mapped),
                Ok(Err(_)) => break Err("query dropped".to_owned()),
                Err(_) if started.elapsed() >= deadline => break Err("timed out".to_owned()),
                Err(_) => wait *= 2,
            }
        };
        self.pending_stun_queries
            .lock()
            .await
            .retain(|(pending, _)| *pending != id);
        outcome.map_err(|err| Error::Other(format!("no mapped address from {server}: {err}")))
    }

    /// Hands a STUN success response to the question it answers. Any other packet is left alone.
    async fn deliver_stun_answer(&self, buf: &[u8]) -> bool {
        if !stun::message::is_message(buf) || self.pending_stun_queries.lock().await.is_empty() {
            return false;
        }
        let mut m = Message {
            raw: buf.to_vec(),
            ..Message::default()
        };
        if m.decode().is_err() || m.typ.class != CLASS_SUCCESS_RESPONSE {
            return false;
        }

        let mut queries = self.pending_stun_queries.lock().await;
        let Some(i) = queries.iter().position(|(id, _)| *id == m.transaction_id) else {
            return false;
        };
        let (_, tx) = queries.swap_remove(i);
        drop(queries);

        let mut mapped = XorMappedAddress::default();
        if mapped.get_from(&m).is_ok() {
            let _ = tx.send(SocketAddr::new(mapped.ip, mapped.port));
        }
        true
    }

    /// Reads the socket of `candidate` until the candidate is closed or the socket is gone, and returns which it was.
    async fn recv_loop(
        self: &Arc<Self>,
        candidate: Arc<dyn Candidate + Send + Sync>,
        mut closed_ch_rx: broadcast::Receiver<()>,
        mut started_ch: Option<broadcast::Receiver<()>>,
        conn: Arc<dyn util::Conn + Send + Sync>,
        addr: SocketAddr,
    ) -> Error {
        // The socket is read from the start, so that its own questions are answered. Other
        // packets wait here, bounded, until the agent has the remote credentials.
        let mut held: VecDeque<(Vec<u8>, SocketAddr)> = VecDeque::new();
        let mut buffer = vec![0_u8; RECEIVE_MTU];
        let mut failures = 0;
        loop {
            let (n, src_addr) = tokio::select! {
                result = conn.recv_from(&mut buffer) => match result {
                    Ok(received) => {
                        failures = 0;
                        received
                    }
                    Err(err) => {
                        failures += 1;
                        if failures == READ_FAILURES_MAX {
                            return Error::Other(err.to_string());
                        }
                        tokio::select! {
                            _ = tokio::time::sleep(READ_AGAIN_AFTER) => continue,
                            _ = closed_ch_rx.recv() => return Error::ErrClosed,
                        }
                    }
                },
                _ = closed_ch_rx.recv() => return Error::ErrClosed,
                _ = wait_for_start(&mut started_ch), if started_ch.is_some() => {
                    started_ch = None;
                    for (buf, src) in held.drain(..) {
                        self.handle_inbound_candidate_msg(&candidate, &buf, src, addr).await;
                    }
                    continue;
                }
            };

            let buf = &buffer[..n];
            if self.deliver_stun_answer(buf).await {
                continue;
            }
            if started_ch.is_some() {
                if held.len() == HELD_PACKETS_MAX {
                    held.pop_front();
                }
                held.push_back((buf.to_vec(), src_addr));
            } else {
                self.handle_inbound_candidate_msg(&candidate, buf, src_addr, addr)
                    .await;
            }
        }
    }

    async fn handle_inbound_candidate_msg(
        self: &Arc<Self>,
        c: &Arc<dyn Candidate + Send + Sync>,
        buf: &[u8],
        src_addr: SocketAddr,
        addr: SocketAddr,
    ) {
        if stun::message::is_message(buf) {
            let mut m = Message {
                raw: vec![],
                ..Message::default()
            };
            // Explicitly copy raw buffer so Message can own the memory.
            m.raw.extend_from_slice(buf);

            if let Err(err) = m.decode() {
                log::warn!(
                    "[{}]: Failed to handle decode ICE from {} to {}: {}",
                    self.get_name(),
                    addr,
                    src_addr,
                    err
                );
            } else {
                self.handle_inbound(&mut m, c, src_addr).await;
            }
        } else if !self.validate_non_stun_traffic(c, src_addr).await {
            log::warn!(
                "[{}]: Discarded message, not a valid remote candidate",
                self.get_name(),
                //c.addr().await //from {}
            );
        } else if let Err(err) = self.agent_conn.buffer.write(buf).await {
            // NOTE This will return packetio.ErrFull if the buffer ever manages to fill up.
            log::warn!("[{}]: failed to write packet: {}", self.get_name(), err);
        }
    }

    pub(crate) fn get_name(&self) -> &str {
        if self.is_controlling.load(Ordering::SeqCst) {
            "controlling"
        } else {
            "controlled"
        }
    }
}
