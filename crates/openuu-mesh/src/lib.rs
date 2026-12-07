//! `openuu-mesh` — the mesh data plane for openuu.
//!
//! This crate implements the network layer that carries IP packets between
//! devices of one owner over a WireGuard virtual network (`100.64.0.0/10`).
//! It is a library, not a binary: TUN devices, UDP sockets and the control
//! plane are injected by the host process.
//!
//! # Module map
//!
//! ```text
//!  control plane (openuu-server)                <-- interface only, see `directory`
//!        │ topology / revocation / VIP assignment
//!        ▼
//!   node::MeshNode ──owns──► routing::MeshTable ──owns──► session::PeerSession (boringtun)
//!        │                        │ vip → slot
//!        │                        ▼
//!        │                   path::PathState (Direct | Relay)
//!        │
//!        ├──► transport::DatagramTransport (trait; real UDP socket injected by host)
//!        │
//!   relay::RelayNode — standalone zero-trust forwarder core (runs on relay hosts)
//!        │
//!   keys — ed25519 device key → X25519 WireGuard key derivation (see security notes)
//!   frame — OMR relay framing (opaque ciphertext transport)
//!   mtu — packet-size budget arithmetic for direct vs relay paths
//! ```
//!
//! # What is deliberately NOT here
//!
//! - TUN device plumbing (next step; `node` emits/receives raw IP packets).
//! - Automatic path selection by RTT/loss (`path` provides manual selection).
//! - Control-plane implementation (`directory` is a trait the server implements).
//! - TCP fallback: the data plane is UDP-only, matching the deployment research.

pub mod directory;
pub mod frame;
pub mod keys;
pub mod model;
pub mod mtu;
pub mod node;
pub mod path;
pub mod relay;
pub mod routing;
pub mod session;
pub mod transport;

pub use model::{DeviceId, MeshIp, OwnerId, PeerEndpoint, RouteKey, X25519Pubkey};
pub use node::{MeshAction, MeshNode};
pub use path::ActivePath;
