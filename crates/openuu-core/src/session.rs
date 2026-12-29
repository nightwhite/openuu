use serde::{Deserialize, Serialize};

use crate::protocol::ControlMessage;

pub const DIRECT_PROBE_TIMEOUT_MS: u64 = 9_000;
pub const RECONNECT_GRACE_MS: u64 = 15_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ConnectionPath {
    Direct,
    Relayed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum IcePolicy {
    All,
    Relay,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum SessionState {
    Idle,
    ProbingDirect {
        controller_id: String,
        deadline_ms: u64,
    },
    SwitchingToRelay {
        controller_id: String,
    },
    Active {
        controller_id: String,
        path: ConnectionPath,
    },
    Locked {
        controller_id: String,
        path: ConnectionPath,
    },
    GracePeriod {
        controller_id: String,
        expires_at_ms: u64,
    },
    Ended,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SessionDirective {
    StartIce {
        policy: IcePolicy,
        cleanup_previous: bool,
    },
    Connected {
        path: ConnectionPath,
    },
    Wait,
    Fail {
        reason: &'static str,
    },
    Takeover {
        previous_controller: Option<String>,
        new_controller: String,
    },
}

#[derive(Debug, Clone)]
pub struct SessionMachine {
    state: SessionState,
}

impl Default for SessionMachine {
    fn default() -> Self {
        Self::new()
    }
}

impl SessionMachine {
    pub fn new() -> Self {
        Self {
            state: SessionState::Idle,
        }
    }

    pub fn state(&self) -> &SessionState {
        &self.state
    }

    pub fn can_inject_input(&self) -> bool {
        matches!(self.state, SessionState::Active { .. })
    }

    pub fn begin_connect(&mut self, controller_id: String, now_ms: u64) -> SessionDirective {
        self.state = SessionState::ProbingDirect {
            controller_id,
            deadline_ms: now_ms.saturating_add(DIRECT_PROBE_TIMEOUT_MS),
        };
        SessionDirective::StartIce {
            policy: IcePolicy::All,
            cleanup_previous: false,
        }
    }

    pub fn on_ice_state(
        &mut self,
        ice_failed: bool,
        now_ms: u64,
        has_turn: bool,
        selected_is_relay: bool,
        ice_connected: bool,
    ) -> SessionDirective {
        match self.state.clone() {
            SessionState::ProbingDirect {
                controller_id,
                deadline_ms,
            } => {
                if ice_connected {
                    let path = if selected_is_relay {
                        ConnectionPath::Relayed
                    } else {
                        ConnectionPath::Direct
                    };
                    self.state = SessionState::Active {
                        controller_id,
                        path,
                    };
                    SessionDirective::Connected { path }
                } else if ice_failed || now_ms >= deadline_ms {
                    if has_turn {
                        self.state = SessionState::SwitchingToRelay { controller_id };
                        SessionDirective::StartIce {
                            policy: IcePolicy::Relay,
                            cleanup_previous: true,
                        }
                    } else {
                        self.state = SessionState::Ended;
                        SessionDirective::Fail {
                            reason: "direct_failed_no_turn",
                        }
                    }
                } else {
                    SessionDirective::Wait
                }
            }
            SessionState::SwitchingToRelay { controller_id } => {
                if ice_connected {
                    let path = if selected_is_relay {
                        ConnectionPath::Relayed
                    } else {
                        ConnectionPath::Direct
                    };
                    self.state = SessionState::Active {
                        controller_id,
                        path,
                    };
                    SessionDirective::Connected { path }
                } else if ice_failed {
                    self.state = SessionState::Ended;
                    SessionDirective::Fail {
                        reason: "relay_failed",
                    }
                } else {
                    SessionDirective::Wait
                }
            }
            _ => SessionDirective::Wait,
        }
    }

    pub fn on_takeover(&mut self, new_controller_id: String) -> SessionDirective {
        let previous_controller = match &self.state {
            SessionState::ProbingDirect { controller_id, .. }
            | SessionState::SwitchingToRelay { controller_id }
            | SessionState::Active { controller_id, .. }
            | SessionState::Locked { controller_id, .. }
            | SessionState::GracePeriod { controller_id, .. } => Some(controller_id.clone()),
            SessionState::Idle | SessionState::Ended => None,
        };
        match &mut self.state {
            SessionState::Active { controller_id, .. }
            | SessionState::Locked { controller_id, .. }
            | SessionState::ProbingDirect { controller_id, .. }
            | SessionState::SwitchingToRelay { controller_id } => {
                *controller_id = new_controller_id.clone();
            }
            SessionState::GracePeriod { .. } | SessionState::Idle | SessionState::Ended => {
                self.state = SessionState::ProbingDirect {
                    controller_id: new_controller_id.clone(),
                    deadline_ms: DIRECT_PROBE_TIMEOUT_MS,
                };
            }
        }
        SessionDirective::Takeover {
            previous_controller,
            new_controller: new_controller_id,
        }
    }

    pub fn on_host_lock_changed(&mut self, locked: bool) -> Option<ControlMessage> {
        match self.state.clone() {
            SessionState::Active {
                controller_id,
                path,
            } if locked => {
                self.state = SessionState::Locked {
                    controller_id,
                    path,
                };
                Some(ControlMessage::SessionLocked {
                    locked: true,
                    controllable: false,
                })
            }
            SessionState::Locked {
                controller_id,
                path,
            } if !locked => {
                self.state = SessionState::Active {
                    controller_id,
                    path,
                };
                Some(ControlMessage::SessionLocked {
                    locked: false,
                    controllable: false,
                })
            }
            _ => None,
        }
    }

    pub fn on_disconnect(&mut self, now_ms: u64) {
        let controller_id = match &self.state {
            SessionState::Active { controller_id, .. }
            | SessionState::Locked { controller_id, .. }
            | SessionState::ProbingDirect { controller_id, .. }
            | SessionState::SwitchingToRelay { controller_id } => controller_id.clone(),
            _ => return,
        };
        self.state = SessionState::GracePeriod {
            controller_id,
            expires_at_ms: now_ms.saturating_add(RECONNECT_GRACE_MS),
        };
    }

    pub fn end(&mut self) {
        self.state = SessionState::Ended;
    }

    pub fn on_grace_tick(&mut self, now_ms: u64) -> bool {
        if let SessionState::GracePeriod { expires_at_ms, .. } = self.state
            && now_ms >= expires_at_ms
        {
            self.end();
            return true;
        }
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn direct_to_relay_transition_and_lock_screen_gate() {
        let mut sm = SessionMachine::new();
        assert_eq!(
            sm.begin_connect("iphone-1".into(), 1_000),
            SessionDirective::StartIce {
                policy: IcePolicy::All,
                cleanup_previous: false,
            }
        );

        // Before direct probe deadline, stays ProbingDirect.
        assert_eq!(
            sm.on_ice_state(false, 5_000, true, false, false),
            SessionDirective::Wait
        );
        assert!(!sm.can_inject_input());

        // Direct fails without TURN configured -> explicit failure, no silent loop.
        let mut sm_no_turn = sm.clone();
        assert_eq!(
            sm_no_turn.on_ice_state(true, 6_000, false, false, false),
            SessionDirective::Fail {
                reason: "direct_failed_no_turn",
            }
        );

        // Direct times out with TURN configured -> explicit cleanup + Relay policy.
        assert_eq!(
            sm.on_ice_state(false, 10_000, true, false, false),
            SessionDirective::StartIce {
                policy: IcePolicy::Relay,
                cleanup_previous: true,
            }
        );

        // Once connected via relay candidate pair, marks path as Relayed cleanly.
        assert_eq!(
            sm.on_ice_state(false, 11_000, true, true, true),
            SessionDirective::Connected {
                path: ConnectionPath::Relayed,
            }
        );
        assert!(sm.can_inject_input());

        // Lock screen emits SessionLocked(true) and disables input injection.
        assert_eq!(
            sm.on_host_lock_changed(true),
            Some(ControlMessage::SessionLocked {
                locked: true,
                controllable: false
            })
        );
        assert!(!sm.can_inject_input());
        assert_eq!(
            sm.on_host_lock_changed(false),
            Some(ControlMessage::SessionLocked {
                locked: false,
                controllable: false
            })
        );
        assert!(sm.can_inject_input());

        // Authenticated takeover replaces controller while preserving active session.
        assert_eq!(
            sm.on_takeover("ipad-2".into()),
            SessionDirective::Takeover {
                previous_controller: Some("iphone-1".into()),
                new_controller: "ipad-2".into(),
            }
        );
    }
}
