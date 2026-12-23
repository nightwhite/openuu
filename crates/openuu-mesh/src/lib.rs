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
//!   network::Network ──owns──► link (automatic path selection), stack (TCP in process)
//!        │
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
//! - TUN device plumbing (`node` emits/receives raw IP packets). `network`
//!   offers TCP connections without a system interface instead.
//! - Control-plane implementation (`directory` is a trait the server implements).
//! - Sockets. The host decides how a relay frame travels. The private service
//!   carries them over its existing WebSocket endpoint.

pub mod directory;
pub mod frame;
pub mod keys;
pub mod link;
pub mod model;
pub mod mtu;
pub mod network;
pub mod node;
pub mod path;
pub mod relay;
pub mod routing;
pub mod session;
pub mod stack;
pub mod transport;

pub use link::Route;
pub use model::{DeviceId, MeshIp, OwnerId, PeerEndpoint, RouteKey, X25519Pubkey};
pub use network::Network;
pub use node::{MeshAction, MeshNode};
pub use path::ActivePath;
