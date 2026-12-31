use std::cmp::Reverse;
use std::net::SocketAddr;
use std::sync::atomic::Ordering;
use std::sync::Arc;

use async_trait::async_trait;
use stun::agent::*;
use stun::attributes::*;
use stun::fingerprint::*;
use stun::integrity::*;
use stun::message::*;
use stun::textattrs::*;
use tokio::time::{Duration, Instant};

use crate::agent::agent_internal::*;
use crate::candidate::*;
use crate::control::*;
use crate::priority::*;
use crate::use_candidate::*;

/// A marked peer's selected pair that has been silent this long is given up for the spare. A slow path gets two round
/// trips more than PROBE_AFTER if that is longer.
const SILENT_AFTER: Duration = Duration::from_secs(1);
/// So is one that answered no check for this long. The peer can be heard all the while when the way there is the one
/// that is cut: the picture then goes on, and no click arrives.
pub(crate) const ANSWER_WITHIN: Duration = Duration::from_secs(3);
/// The selected pair is probed once it has been silent for PROBE_AFTER, or its last answer is CONSENT_EVERY old, and
/// then every PROBE_EVERY.
const PROBE_AFTER: Duration = Duration::from_millis(500);
const CONSENT_EVERY: Duration = Duration::from_secs(1);
const PROBE_EVERY: Duration = Duration::from_millis(250);
/// A nomination that is not answered is sent again after this long.
const NOMINATE_EVERY: Duration = Duration::from_millis(500);
/// A marked peer moves to another pair at most this often.
const SWITCH_EVERY: Duration = Duration::from_secs(2);
/// The other pairs are checked this often for FAST_AFTER_SELECTION after a selection, then every
/// KEEP_WARM_EVERY for WARM_AFTER_SELECTION, then every KEEP_EVERY. While the selected pair is lost, they are checked
/// often again.
const FAST_CHECK_EVERY: Duration = Duration::from_millis(200);
const FAST_AFTER_SELECTION: Duration = Duration::from_secs(3);
const KEEP_WARM_EVERY: Duration = Duration::from_secs(3);
const WARM_AFTER_SELECTION: Duration = Duration::from_secs(60);
const KEEP_EVERY: Duration = Duration::from_secs(15);
/// At most this many pairs are due at a time after FAST_AFTER_SELECTION, those that waited longest first. A peer whose
/// NAT gives it a new address now and then leaves a pair behind each time.
const KEEP_WARM_PAIRS: usize = 16;
/// Answers in a row that must find a direct pair clearly faster than the selected direct pair.
const FASTER_ROUNDS: u8 = 2;

#[async_trait]
trait ControllingSelector {
    async fn start(&self);
    async fn contact_candidates(&self);
    async fn ping_candidate(
        &self,
        local: &Arc<dyn Candidate + Send + Sync>,
        remote: &Arc<dyn Candidate + Send + Sync>,
    );
    async fn handle_success_response(
        &self,
        m: &Message,
        local: &Arc<dyn Candidate + Send + Sync>,
        remote: &Arc<dyn Candidate + Send + Sync>,
        remote_addr: SocketAddr,
    );
    async fn handle_binding_request(
        &self,
        m: &Message,
        local: &Arc<dyn Candidate + Send + Sync>,
        remote: &Arc<dyn Candidate + Send + Sync>,
    );
}

#[async_trait]
trait ControlledSelector {
    async fn start(&self);
    async fn contact_candidates(&self);
    async fn ping_candidate(
        &self,
        local: &Arc<dyn Candidate + Send + Sync>,
        remote: &Arc<dyn Candidate + Send + Sync>,
    );
    async fn handle_success_response(
        &self,
        m: &Message,
        local: &Arc<dyn Candidate + Send + Sync>,
        remote: &Arc<dyn Candidate + Send + Sync>,
        remote_addr: SocketAddr,
    );
    async fn handle_binding_request(
        &self,
        m: &Message,
        local: &Arc<dyn Candidate + Send + Sync>,
        remote: &Arc<dyn Candidate + Send + Sync>,
    );
}

/// Whether `p` is the selected pair (the two are equal when their candidates are).
fn is_selected(selected: &Option<Arc<CandidatePair>>, p: &CandidatePair) -> bool {
    selected.as_deref().is_some_and(|s| s == p)
}

/// Whether moving from the selected pair to `p` is an improvement: direct before relayed, and
/// among direct pairs only after FASTER_ROUNDS answers that each found `p` clearly faster.
fn is_better(selected: &CandidatePair, p: &CandidatePair) -> bool {
    if selected.is_relayed() != p.is_relayed() {
        return selected.is_relayed();
    }
    !p.is_relayed() && p.schedule.lock().faster_rounds >= FASTER_ROUNDS
}

/// The pair other than the selected one that answered, with the fewest unanswered nominations and then the highest
/// priority: the spare when the selected pair is lost.
fn spare<'a>(
    selected: &CandidatePair,
    pairs: impl Iterator<Item = &'a Arc<CandidatePair>>,
) -> Option<Arc<CandidatePair>> {
    pairs
        .filter(|p| {
            !std::ptr::eq(p.as_ref(), selected)
                && p.state.load(Ordering::SeqCst) == CandidatePairState::Succeeded as u8
        })
        .min_by_key(|p| (p.schedule.lock().unanswered, Reverse(p.priority())))
        .cloned()
}

/// The pairs checked beside a selected pair that works: all of them while it is relayed, as each may be the direct one.
/// Otherwise the spare, and the best relayed pair, which works when no direct one does: without a check now and then the
/// NAT forgets the way to the relay.
pub(crate) fn kept_warm(
    selected: &CandidatePair,
    pairs: &[Arc<CandidatePair>],
) -> Vec<Arc<CandidatePair>> {
    if selected.is_relayed() {
        let others = pairs.iter().filter(|p| !std::ptr::eq(p.as_ref(), selected));
        return others.cloned().collect();
    }
    let any = spare(selected, pairs.iter());
    let relayed = spare(selected, pairs.iter().filter(|p| p.is_relayed()));
    let same = any
        .as_ref()
        .zip(relayed.as_ref())
        .is_some_and(|(a, b)| Arc::ptr_eq(a, b));
    any.into_iter().chain(relayed.filter(|_| !same)).collect()
}

/// Notes the round trip of an answer to a check of `p`. Answers that are not clearly faster than
/// the selected direct pair (more than 10 ms and 20 % lower) reset the count.
fn note_answer(p: &CandidatePair, selected: Option<&CandidatePair>, rtt: Duration) {
    let selected_rtt = selected
        .filter(|s| !std::ptr::eq(*s, p) && !s.is_relayed() && !p.is_relayed())
        .and_then(|s| s.schedule.lock().rtt);
    let mut schedule = p.schedule.lock();
    schedule.rtt = Some(rtt);
    schedule.unanswered = 0;
    schedule.faster_rounds = match selected_rtt {
        Some(sel) if rtt + Duration::from_millis(10) < sel && rtt * 5 < sel * 4 => {
            schedule.faster_rounds.saturating_add(1)
        }
        _ => 0,
    };
}

impl AgentInternal {
    fn is_nominatable(&self, c: &Arc<dyn Candidate + Send + Sync>) -> bool {
        let start_time = *self.start_time.lock();
        match c.candidate_type() {
            CandidateType::Host => {
                Instant::now()
                    .checked_duration_since(start_time)
                    .unwrap_or_else(|| Duration::from_secs(0))
                    .as_nanos()
                    > self.host_acceptance_min_wait.as_nanos()
            }
            CandidateType::ServerReflexive => {
                Instant::now()
                    .checked_duration_since(start_time)
                    .unwrap_or_else(|| Duration::from_secs(0))
                    .as_nanos()
                    > self.srflx_acceptance_min_wait.as_nanos()
            }
            CandidateType::PeerReflexive => {
                Instant::now()
                    .checked_duration_since(start_time)
                    .unwrap_or_else(|| Duration::from_secs(0))
                    .as_nanos()
                    > self.prflx_acceptance_min_wait.as_nanos()
            }
            CandidateType::Relay => {
                Instant::now()
                    .checked_duration_since(start_time)
                    .unwrap_or_else(|| Duration::from_secs(0))
                    .as_nanos()
                    > self.relay_acceptance_min_wait.as_nanos()
            }
            CandidateType::Unspecified => {
                log::error!(
                    "is_nominatable invalid candidate type {}",
                    c.candidate_type()
                );
                false
            }
        }
    }

    /// A check of the pair in the controlling role that asks the peer to nominate it. `chosen` says that it is the
    /// pair we use, or want to: a marked peer then moves to it whatever it uses.
    pub(crate) async fn send_nomination(
        &self,
        local: &Arc<dyn Candidate + Send + Sync>,
        remote: &Arc<dyn Candidate + Send + Sync>,
        chosen: bool,
    ) {
        let (msg, result) = {
            let ufrag_pwd = self.ufrag_pwd.lock().await;
            let username = ufrag_pwd.remote_ufrag.clone() + ":" + ufrag_pwd.local_ufrag.as_str();
            let mut msg = Message::new();
            // The controlling agent MUST include the USE-CANDIDATE attribute in order to nominate
            // a candidate pair (Section 8.1.1). The controlled agent MUST NOT include it in a
            // Binding request.
            let result = msg.build(&[
                Box::new(BINDING_REQUEST),
                Box::new(TransactionId::new()),
                Box::new(Username::new(ATTR_USERNAME, username)),
                Box::<UseCandidateAttr>::default(),
                Box::new(ChosenAttr(chosen)),
                Box::new(AttrControlling(self.tie_breaker.load(Ordering::SeqCst))),
                Box::new(PriorityAttr(local.priority())),
                Box::new(MessageIntegrity::new_short_term_integrity(
                    ufrag_pwd.remote_pwd.clone(),
                )),
                Box::new(FINGERPRINT),
            ]);
            (msg, result)
        };

        if let Err(err) = result {
            log::error!("{err}");
        } else {
            log::trace!("ping STUN (nominate candidate pair from {local} to {remote}");
            self.send_binding_request(&msg, local, remote).await;
        }
    }

    async fn nominate_pair(&self) {
        let pair = self.nominated_pair.lock().await.clone();
        if let Some(pair) = pair {
            self.send_nomination(&pair.local, &pair.remote, false).await;
        }
    }

    /// The controlled side takes a pair that the peer nominated and that works. A marked peer nominates with the
    /// first check of every pair, so only the first of those counts: it says itself which pair it uses.
    async fn take_nominated(&self, p: &Arc<CandidatePair>) {
        if self.remote_openuu.load(Ordering::SeqCst) {
            self.select_first(p).await;
        } else if !is_selected(&self.agent_conn.get_selected_pair(), p) {
            self.set_selected_pair(Some(Arc::clone(p))).await;
        }
    }

    pub(crate) async fn start(&self) {
        if self.is_controlling.load(Ordering::SeqCst) {
            ControllingSelector::start(self).await;
        } else {
            ControlledSelector::start(self).await;
        }
    }

    pub(crate) async fn contact_candidates(&self) {
        if self.is_controlling.load(Ordering::SeqCst) {
            ControllingSelector::contact_candidates(self).await;
        } else {
            ControlledSelector::contact_candidates(self).await;
        }
    }

    pub(crate) async fn ping_candidate(
        &self,
        local: &Arc<dyn Candidate + Send + Sync>,
        remote: &Arc<dyn Candidate + Send + Sync>,
    ) {
        if self.is_controlling.load(Ordering::SeqCst) {
            ControllingSelector::ping_candidate(self, local, remote).await;
        } else {
            ControlledSelector::ping_candidate(self, local, remote).await;
        }
    }

    pub(crate) async fn handle_success_response(
        &self,
        m: &Message,
        local: &Arc<dyn Candidate + Send + Sync>,
        remote: &Arc<dyn Candidate + Send + Sync>,
        remote_addr: SocketAddr,
    ) {
        if self.is_controlling.load(Ordering::SeqCst) {
            ControllingSelector::handle_success_response(self, m, local, remote, remote_addr).await;
        } else {
            ControlledSelector::handle_success_response(self, m, local, remote, remote_addr).await;
        }
    }

    pub(crate) async fn handle_binding_request(
        &self,
        m: &Message,
        local: &Arc<dyn Candidate + Send + Sync>,
        remote: &Arc<dyn Candidate + Send + Sync>,
    ) {
        if self.is_controlling.load(Ordering::SeqCst) {
            ControllingSelector::handle_binding_request(self, m, local, remote).await;
        } else {
            ControlledSelector::handle_binding_request(self, m, local, remote).await;
        }
    }

    /// The best pair that answered and is better than the selected one (see is_better). Between
    /// direct pairs the selection waits SWITCH_EVERY; a relayed selection is replaced at once.
    async fn better_pair(&self, selected: &Arc<CandidatePair>) -> Option<Arc<CandidatePair>> {
        if !selected.is_relayed()
            && Instant::now().duration_since(*self.selected_at.lock()) < SWITCH_EVERY
        {
            return None;
        }
        let checklist = self.agent_conn.checklist.lock().await;
        let best = checklist
            .iter()
            .filter(|p| {
                !Arc::ptr_eq(p, selected)
                    && p.state.load(Ordering::SeqCst) == CandidatePairState::Succeeded as u8
                    && is_better(selected, p)
                    && p.schedule.lock().unanswered == 0
            })
            .min_by_key(|p| Reverse(p.priority()))
            .cloned();
        best
    }

    /// Nominates `p` to take over from the selected pair. Its answer selects it.
    async fn switch_to(&self, p: &Arc<CandidatePair>) {
        {
            let mut schedule = p.schedule.lock();
            let now = Instant::now();
            // Not judged by the last check: those go out more often than a nomination may.
            if schedule
                .nominated
                .is_some_and(|last| now.duration_since(last) < NOMINATE_EVERY)
            {
                return;
            }
            if schedule.nominated.replace(now).is_some() {
                schedule.unanswered = schedule.unanswered.saturating_add(1);
            }
            schedule.last = Some(now);
        }
        self.send_nomination(&p.local, &p.remote, true).await;
    }

    /// Keeps the selected pair of a marked peer under watch: it is probed, the spare takes over when nothing comes over
    /// it or nothing gets through, and a better pair takes over by `is_better`. The other pairs are checked meanwhile.
    async fn maintain_selected_pair(&self) {
        // An agent that is to keep nothing alive lets its pairs go silent.
        if self.keepalive_interval.is_zero() {
            return;
        }
        let Some(selected) = self.agent_conn.get_selected_pair() else {
            return;
        };
        let (silent_for, unanswered_for) = (self.silent_for(), self.unanswered_for());
        let round_trip = selected.schedule.lock().rtt.unwrap_or_default();
        let patience = SILENT_AFTER.max(PROBE_AFTER + 2 * round_trip);
        let gone = selected.state.load(Ordering::SeqCst) == CandidatePairState::Failed as u8;
        let lost = gone || silent_for > patience || unanswered_for > ANSWER_WITHIN;
        if lost {
            {
                // Not to be taken back before it answers again: we may only be the one who cannot hear.
                let mut schedule = selected.schedule.lock();
                schedule.unanswered = schedule.unanswered.max(1);
            }
            let spare = spare(&selected, self.agent_conn.checklist.lock().await.iter());
            if let Some(spare) = spare {
                self.switch_to(&spare).await;
            }
        } else if let Some(better) = self.better_pair(&selected).await {
            self.switch_to(&better).await;
        }
        if !gone && (silent_for > PROBE_AFTER || unanswered_for > CONSENT_EVERY) {
            self.probe(&selected).await;
        }
        self.check_other_pairs(&selected, lost).await;
    }

    /// Checks the selected pair, at most every PROBE_EVERY. A marked peer that is on another pair moves here.
    pub(crate) async fn probe(&self, selected: &Arc<CandidatePair>) {
        {
            let mut schedule = selected.schedule.lock();
            let now = Instant::now();
            if schedule
                .last
                .is_some_and(|last| now.duration_since(last) < PROBE_EVERY)
            {
                return;
            }
            schedule.last = Some(now);
        }
        if self.is_controlling.load(Ordering::SeqCst) && self.remote_openuu.load(Ordering::SeqCst) {
            self.send_nomination(&selected.local, &selected.remote, true)
                .await;
        } else {
            self.ping_candidate(&selected.local, &selected.remote).await;
        }
    }

    async fn check_other_pairs(&self, selected: &Arc<CandidatePair>, lost: bool) {
        let now = Instant::now();
        let selected_for = now.duration_since(*self.selected_at.lock());
        let often = lost || selected_for < FAST_AFTER_SELECTION;
        let every = if often {
            FAST_CHECK_EVERY
        } else if selected_for < WARM_AFTER_SELECTION {
            KEEP_WARM_EVERY
        } else {
            KEEP_EVERY
        };
        let mut others = {
            let checklist = self.agent_conn.checklist.lock().await;
            if often {
                checklist.clone()
            } else {
                kept_warm(selected, &checklist)
            }
        };
        others.retain(|p| {
            let last = p.schedule.lock().last;
            !Arc::ptr_eq(p, selected) && last.is_none_or(|last| now.duration_since(last) >= every)
        });
        if !often {
            others.sort_by_key(|p| p.schedule.lock().last);
            others.truncate(KEEP_WARM_PAIRS);
        }
        for p in others {
            p.schedule.lock().last = Some(now);
            p.binding_request_count.fetch_add(1, Ordering::SeqCst);
            self.ping_candidate(&p.local, &p.remote).await;
        }
    }
}

#[async_trait]
impl ControllingSelector for AgentInternal {
    async fn start(&self) {
        {
            let mut nominated_pair = self.nominated_pair.lock().await;
            *nominated_pair = None;
        }
        *self.start_time.lock() = Instant::now();
    }

    async fn contact_candidates(&self) {
        // A lite selector should not contact candidates
        if self.lite.load(Ordering::SeqCst) {
            // This only happens if both peers are lite. See RFC 8445 S6.1.1 and S6.2
            log::trace!("now falling back to full agent");
        }

        let nominated_pair_is_some = {
            let nominated_pair = self.nominated_pair.lock().await;
            nominated_pair.is_some()
        };

        let marked = self.remote_openuu.load(Ordering::SeqCst);
        if self.agent_conn.get_selected_pair().is_some() {
            if self.validate_selected_pair().await {
                if marked {
                    self.maintain_selected_pair().await;
                } else {
                    log::trace!("[{}]: checking keepalive", self.get_name());
                    self.check_keepalive().await;
                }
            }
        } else if marked {
            // A marked peer nominates with the first check of every pair; the first answer is
            // selected, relayed or not.
            self.ping_all_candidates(true).await;
        } else if nominated_pair_is_some {
            self.nominate_pair().await;
        } else {
            let has_nominated_pair =
                if let Some(p) = self.agent_conn.get_best_valid_candidate_pair().await {
                    self.is_nominatable(&p.local) && self.is_nominatable(&p.remote)
                } else {
                    false
                };

            if has_nominated_pair {
                if let Some(p) = self.agent_conn.get_best_valid_candidate_pair().await {
                    log::trace!(
                        "Nominatable pair found, nominating ({}, {})",
                        p.local,
                        p.remote
                    );
                    p.nominated.store(true, Ordering::SeqCst);
                    {
                        let mut nominated_pair = self.nominated_pair.lock().await;
                        *nominated_pair = Some(p);
                    }
                }

                self.nominate_pair().await;
            } else {
                self.ping_all_candidates(false).await;
            }
        }
    }

    async fn ping_candidate(
        &self,
        local: &Arc<dyn Candidate + Send + Sync>,
        remote: &Arc<dyn Candidate + Send + Sync>,
    ) {
        let (msg, result) = {
            let ufrag_pwd = self.ufrag_pwd.lock().await;
            let username = ufrag_pwd.remote_ufrag.clone() + ":" + ufrag_pwd.local_ufrag.as_str();
            let mut msg = Message::new();
            let result = msg.build(&[
                Box::new(BINDING_REQUEST),
                Box::new(TransactionId::new()),
                Box::new(Username::new(ATTR_USERNAME, username)),
                Box::new(AttrControlling(self.tie_breaker.load(Ordering::SeqCst))),
                Box::new(PriorityAttr(local.priority())),
                Box::new(MessageIntegrity::new_short_term_integrity(
                    ufrag_pwd.remote_pwd.clone(),
                )),
                Box::new(FINGERPRINT),
            ]);
            (msg, result)
        };

        if let Err(err) = result {
            log::error!("{err}");
        } else {
            self.send_binding_request(&msg, local, remote).await;
        }
    }

    async fn handle_success_response(
        &self,
        m: &Message,
        local: &Arc<dyn Candidate + Send + Sync>,
        remote: &Arc<dyn Candidate + Send + Sync>,
        remote_addr: SocketAddr,
    ) {
        if let Some(pending_request) = self.handle_inbound_binding_success(m.transaction_id).await {
            let transaction_addr = pending_request.destination;

            // Assert that NAT is not symmetric
            // https://tools.ietf.org/html/rfc8445#section-7.2.5.2.1
            if transaction_addr != remote_addr {
                log::debug!("discard message: transaction source and destination does not match expected({transaction_addr}), actual({remote})");
                return;
            }

            log::trace!("inbound STUN (SuccessResponse) from {remote} to {local}");
            let selected = self.agent_conn.get_selected_pair();
            let marked = self.remote_openuu.load(Ordering::SeqCst);

            if let Some(p) = self.find_pair(local, remote).await {
                p.state
                    .store(CandidatePairState::Succeeded as u8, Ordering::SeqCst);
                note_answer(
                    &p,
                    selected.as_deref(),
                    Instant::now().duration_since(pending_request.timestamp),
                );
                log::trace!(
                    "Found valid candidate pair: {}, p.state: {}, isUseCandidate: {}",
                    p,
                    p.state.load(Ordering::SeqCst),
                    pending_request.is_use_candidate,
                );
                if pending_request.is_use_candidate {
                    let switching = p.schedule.lock().nominated.take().is_some();
                    if switching {
                        self.set_selected_pair(Some(Arc::clone(&p))).await;
                    } else if self.select_first(&p).await && marked {
                        // Every first check nominated its pair. This one says which of them it is.
                        self.send_nomination(local, remote, true).await;
                    }
                }
                if selected.as_deref().is_some_and(|s| *s == *p) {
                    self.note_answered();
                }
                if marked && selected.is_some_and(|s| is_better(&s, &p)) {
                    self.request_connectivity_check();
                }
            } else {
                // This shouldn't happen
                log::error!("Success response from invalid candidate pair");
            }
        } else {
            log::warn!(
                "discard message from ({}), unknown TransactionID 0x{:?}",
                remote,
                m.transaction_id
            );
        }
    }

    async fn handle_binding_request(
        &self,
        m: &Message,
        local: &Arc<dyn Candidate + Send + Sync>,
        remote: &Arc<dyn Candidate + Send + Sync>,
    ) {
        self.send_binding_success(m, local, remote).await;
        log::trace!("controllingSelector: sendBindingSuccess");

        if let Some(p) = self.find_pair(local, remote).await {
            let nominated_pair_is_none = {
                let nominated_pair = self.nominated_pair.lock().await;
                nominated_pair.is_none()
            };

            log::trace!(
                "controllingSelector: after findPair {}, p.state: {}, {}",
                p,
                p.state.load(Ordering::SeqCst),
                nominated_pair_is_none,
                //self.agent_conn.get_selected_pair().await.is_none() //, {}
            );
            if p.state.load(Ordering::SeqCst) == CandidatePairState::Succeeded as u8
                && nominated_pair_is_none
                && self.agent_conn.get_selected_pair().is_none()
                && !self.remote_openuu.load(Ordering::SeqCst)
            {
                if let Some(best_pair) = self.agent_conn.get_best_available_candidate_pair().await {
                    log::trace!("controllingSelector: getBestAvailableCandidatePair {best_pair}");
                    if best_pair == p
                        && self.is_nominatable(&p.local)
                        && self.is_nominatable(&p.remote)
                    {
                        log::trace!("The candidate ({}, {}) is the best candidate available, marking it as nominated",
                            p.local, p.remote);
                        {
                            let mut nominated_pair = self.nominated_pair.lock().await;
                            *nominated_pair = Some(p);
                        }
                        self.nominate_pair().await;
                    }
                } else {
                    log::trace!("No best pair available");
                }
            }
        } else {
            log::trace!("controllingSelector: addPair");
            self.add_pair(local.clone(), remote.clone()).await;
        }
    }
}

#[async_trait]
impl ControlledSelector for AgentInternal {
    async fn start(&self) {}

    async fn contact_candidates(&self) {
        // A lite selector should not contact candidates
        if self.lite.load(Ordering::SeqCst) {
            self.validate_selected_pair().await;
        } else if let Some(selected) = self.agent_conn.get_selected_pair() {
            if self.validate_selected_pair().await {
                if selected.state.load(Ordering::SeqCst) == CandidatePairState::Failed as u8 {
                    // Its socket is gone. The peer chooses among the ways that these checks show it.
                    self.ping_all_candidates(false).await;
                } else {
                    log::trace!("[{}]: checking keepalive", self.get_name());
                    self.check_keepalive().await;
                }
            }
        } else {
            self.ping_all_candidates(false).await;
        }
    }

    async fn ping_candidate(
        &self,
        local: &Arc<dyn Candidate + Send + Sync>,
        remote: &Arc<dyn Candidate + Send + Sync>,
    ) {
        let (msg, result) = {
            let ufrag_pwd = self.ufrag_pwd.lock().await;
            let username = ufrag_pwd.remote_ufrag.clone() + ":" + ufrag_pwd.local_ufrag.as_str();
            let mut msg = Message::new();
            let result = msg.build(&[
                Box::new(BINDING_REQUEST),
                Box::new(TransactionId::new()),
                Box::new(Username::new(ATTR_USERNAME, username)),
                Box::new(AttrControlled(self.tie_breaker.load(Ordering::SeqCst))),
                Box::new(PriorityAttr(local.priority())),
                Box::new(MessageIntegrity::new_short_term_integrity(
                    ufrag_pwd.remote_pwd.clone(),
                )),
                Box::new(FINGERPRINT),
            ]);
            (msg, result)
        };

        if let Err(err) = result {
            log::error!("{err}");
        } else {
            self.send_binding_request(&msg, local, remote).await;
        }
    }

    async fn handle_success_response(
        &self,
        m: &Message,
        local: &Arc<dyn Candidate + Send + Sync>,
        remote: &Arc<dyn Candidate + Send + Sync>,
        remote_addr: SocketAddr,
    ) {
        // https://tools.ietf.org/html/rfc8445#section-7.3.1.5
        // If the controlled agent does not accept the request from the
        // controlling agent, the controlled agent MUST reject the nomination
        // request with an appropriate error code response (e.g., 400)
        // [RFC5389].

        if let Some(pending_request) = self.handle_inbound_binding_success(m.transaction_id).await {
            let transaction_addr = pending_request.destination;

            // Assert that NAT is not symmetric
            // https://tools.ietf.org/html/rfc8445#section-7.2.5.2.1
            if transaction_addr != remote_addr {
                log::debug!("discard message: transaction source and destination does not match expected({transaction_addr}), actual({remote})");
                return;
            }

            log::trace!("inbound STUN (SuccessResponse) from {remote} to {local}");

            if let Some(p) = self.find_pair(local, remote).await {
                p.state
                    .store(CandidatePairState::Succeeded as u8, Ordering::SeqCst);
                note_answer(&p, None, pending_request.timestamp.elapsed());
                log::trace!("Found valid candidate pair: {p}");

                if p.nominate_on_binding_success.swap(false, Ordering::SeqCst) {
                    self.take_nominated(&p).await;
                }
            } else {
                // This shouldn't happen
                log::error!("Success response from invalid candidate pair");
            }
        } else {
            log::warn!(
                "discard message from ({}), unknown TransactionID 0x{:?}",
                remote,
                m.transaction_id
            );
        }
    }

    async fn handle_binding_request(
        &self,
        m: &Message,
        local: &Arc<dyn Candidate + Send + Sync>,
        remote: &Arc<dyn Candidate + Send + Sync>,
    ) {
        if self.find_pair(local, remote).await.is_none() {
            self.add_pair(local.clone(), remote.clone()).await;
        }

        if let Some(p) = self.find_pair(local, remote).await {
            let use_candidate = m.contains(ATTR_USE_CANDIDATE);
            if use_candidate && m.contains(ATTR_CHOSEN) {
                // The peer uses this pair, so it has heard from us over it: that proves the pair for both, and a check
                // of our own would tell nothing more.
                p.state
                    .store(CandidatePairState::Succeeded as u8, Ordering::SeqCst);
                self.send_binding_success(m, local, remote).await;
                if !is_selected(&self.agent_conn.get_selected_pair(), &p) {
                    self.set_selected_pair(Some(Arc::clone(&p))).await;
                }
                return;
            }
            if use_candidate {
                // https://tools.ietf.org/html/rfc8445#section-7.3.1.5

                if p.state.load(Ordering::SeqCst) == CandidatePairState::Succeeded as u8 {
                    // If the state of this pair is Succeeded, it means that the check
                    // previously sent by this pair produced a successful response and
                    // generated a valid pair (Section 7.2.5.3.2).  The agent sets the
                    // nominated flag value of the valid pair to true.
                    self.take_nominated(&p).await;
                } else {
                    // If the received Binding request triggered a new check to be
                    // enqueued in the triggered-check queue (Section 7.3.1.4), once the
                    // check is sent and if it generates a successful response, and
                    // generates a valid pair, the agent sets the nominated flag of the
                    // pair to true.  If the request fails (Section 7.2.5.2), the agent
                    // MUST remove the candidate pair from the valid list, set the
                    // candidate pair state to Failed, and set the checklist state to
                    // Failed.
                    p.nominate_on_binding_success.store(true, Ordering::SeqCst);
                }
            }

            self.send_binding_success(m, local, remote).await;
            self.ping_candidate(local, remote).await;
        }
    }
}
