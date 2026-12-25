//! Manual path selection for a peer. Automatic probing and selection are left
//! to a future controller; directory-provided candidates are not trusted by
//! this module as proof that a direct path works.

use serde::{Deserialize, Serialize};
use std::net::SocketAddr;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ActivePath {
    Direct,
    Relay,
}

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum PathError {
    #[error("direct path has no candidate endpoint")]
    NoDirectEndpoint,
}

#[derive(Debug, Clone)]
pub struct PathState {
    active: ActivePath,
    candidate: Option<SocketAddr>,
    relay: SocketAddr,
}

impl PathState {
    pub fn new(relay: SocketAddr, candidate: Option<SocketAddr>) -> Self {
        Self {
            active: ActivePath::Relay,
            candidate,
            relay,
        }
    }

    pub fn active(&self) -> ActivePath {
        self.active
    }

    pub fn candidate(&self) -> Option<SocketAddr> {
        self.candidate
    }

    pub fn relay_endpoint(&self) -> SocketAddr {
        self.relay
    }

    pub fn egress_endpoint(&self) -> SocketAddr {
        match self.active {
            ActivePath::Direct => self.candidate.expect("direct path requires a candidate"),
            ActivePath::Relay => self.relay,
        }
    }

    /// A changed candidate must be selected again explicitly. This also
    /// prevents an operator's earlier choice from silently applying to an
    /// unverified address.
    pub fn update_endpoints(&mut self, relay: SocketAddr, candidate: Option<SocketAddr>) {
        if candidate != self.candidate || candidate == Some(relay) {
            self.active = ActivePath::Relay;
        }
        self.relay = relay;
        self.candidate = candidate;
    }

    /// Select a path manually. `None` restores the default relay path.
    pub fn set_override(&mut self, path: Option<ActivePath>) -> Result<(), PathError> {
        let path = path.unwrap_or(ActivePath::Relay);
        if path == ActivePath::Direct
            && (self.candidate.is_none() || self.candidate == Some(self.relay))
        {
            return Err(PathError::NoDirectEndpoint);
        }
        self.active = path;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn selection_is_manual_and_candidate_changes_reset_it() {
        let relay = "192.0.2.1:41820".parse().unwrap();
        let direct = "192.0.2.2:5000".parse().unwrap();
        let mut state = PathState::new(relay, None);
        assert_eq!(
            state.set_override(Some(ActivePath::Direct)),
            Err(PathError::NoDirectEndpoint)
        );
        assert_eq!(state.egress_endpoint(), relay);
        state.update_endpoints(relay, Some(direct));
        assert_eq!(state.active(), ActivePath::Relay);
        state.set_override(Some(ActivePath::Direct)).unwrap();
        assert_eq!(state.egress_endpoint(), direct);
        state.update_endpoints(relay, None);
        assert_eq!(state.active(), ActivePath::Relay);
        assert_eq!(state.egress_endpoint(), relay);
    }
}
