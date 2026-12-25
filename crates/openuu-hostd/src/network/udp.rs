//! UDP sockets for direct paths, and how they look from outside.
//!
//! Every socket is bound to one concrete address of this device, never to all
//! of them.

use std::collections::{BTreeMap, HashSet};
use std::net::{IpAddr, SocketAddr, UdpSocket};
use std::sync::Arc;
use std::time::Duration;

use openuu_mesh::Route;
use tokio::net::lookup_host;
use tokio::sync::mpsc;
use tokio::time::{sleep, timeout};
use webrtc::ice::url::Url;
use webrtc::stun::agent::TransactionId;
use webrtc::stun::message::{BINDING_REQUEST, BINDING_SUCCESS, Getter as _, Message};
use webrtc::stun::xoraddr::XorMappedAddress;
use webrtc::util::ifaces::ifaces;

use super::engine::Engine;
use super::{Shared, Task};

const LOOKUP_TIMEOUT: Duration = Duration::from_secs(3);
/// More than this network ever sends at once.
const LARGEST_DATAGRAM: usize = 2_048;
/// Datagrams waiting to be processed, enough for a full window of two TCP
/// connections.
const QUEUED_DATAGRAMS: usize = 1_024;
/// Datagrams processed at once. All of them are acknowledged together.
const BATCH: usize = 64;

/// Addresses at which other devices may be able to reach this one.
pub fn system_addresses() -> Vec<IpAddr> {
    let mut addresses: Vec<IpAddr> = ifaces()
        .unwrap_or_default()
        .into_iter()
        .filter_map(|interface| interface.addr)
        .map(|address| address.ip())
        .filter(|address| usable(*address))
        .collect();
    addresses.sort_unstable();
    addresses.dedup();
    addresses
}

fn usable(address: IpAddr) -> bool {
    match address {
        IpAddr::V4(ip) => {
            !(ip.is_loopback() || ip.is_link_local() || ip.is_unspecified() || ip.is_multicast())
        }
        // Link-local addresses need an interface number that means nothing on
        // the other device.
        IpAddr::V6(ip) => {
            !(ip.is_loopback()
                || ip.is_unspecified()
                || ip.is_multicast()
                || ip.is_unicast_link_local())
        }
    }
}

#[derive(Default)]
pub(super) struct Sockets(BTreeMap<IpAddr, Socket>);

struct Socket {
    local: SocketAddr,
    sender: Arc<UdpSocket>,
    /// The last question to a STUN server, and what the answer was.
    question: Option<TransactionId>,
    outside: Option<SocketAddr>,
    _tasks: [Task; 2],
}

impl Sockets {
    /// Open and close sockets so that they match the addresses. Returns whether
    /// anything changed.
    pub fn update(&mut self, shared: &Arc<Shared>, addresses: &[IpAddr]) -> bool {
        let before: Vec<SocketAddr> = self.0.values().map(|socket| socket.local).collect();
        self.0.retain(|address, _| addresses.contains(address));
        for address in addresses {
            if !self.0.contains_key(address)
                && let Ok(socket) = open(shared, *address)
            {
                self.0.insert(*address, socket);
            }
        }
        let changed = !self.0.values().map(|socket| socket.local).eq(before);
        if changed {
            self.announce(&shared.engine);
        }
        changed
    }

    fn announce(&self, engine: &Engine) {
        let sockets = self
            .0
            .values()
            .map(|socket| (socket.local, Arc::clone(&socket.sender)))
            .collect();
        let own = |v4: bool| {
            self.0
                .values()
                .map(|socket| socket.local)
                .filter(move |address| address.is_ipv4() == v4)
        };
        // Peers try them in this order and may stop before the end.
        let mut announced: Vec<SocketAddr> = own(true).collect();
        announced.extend(self.0.values().filter_map(|socket| socket.outside));
        announced.extend(own(false));
        let mut seen = HashSet::new();
        announced.retain(|address| seen.insert(*address));
        engine.set_sockets(sockets, announced);
    }

    /// Ask how the sockets look from outside. Only IPv4 addresses are normally
    /// translated on the way.
    pub fn ask(&mut self, servers: &[SocketAddr]) {
        for socket in self.0.values_mut().filter(|s| s.local.is_ipv4()) {
            let question = TransactionId::new();
            let mut request = Message::new();
            if request
                .build(&[Box::new(question), Box::new(BINDING_REQUEST)])
                .is_err()
            {
                continue;
            }
            socket.question = Some(question);
            for server in servers.iter().filter(|server| server.is_ipv4()) {
                let _ = socket.sender.send_to(&request.raw, server);
            }
        }
    }

    pub fn answered(&mut self, engine: &Engine, local: SocketAddr, datagram: &[u8]) {
        let Some(socket) = self.0.get_mut(&local.ip()) else {
            return;
        };
        let mut answer = Message::new();
        let mut address = XorMappedAddress::default();
        // The question is random, so nobody off the path can answer it.
        if answer.unmarshal_binary(datagram).is_err()
            || answer.typ != BINDING_SUCCESS
            || socket.question != Some(answer.transaction_id)
            || address.get_from(&answer).is_err()
        {
            return;
        }
        // Servers may see different addresses. Taking turns between them would
        // make peers start over each time.
        socket.question = None;
        let outside = SocketAddr::new(address.ip, address.port);
        if socket.outside.replace(outside) != Some(outside) {
            self.announce(engine);
        }
    }
}

fn open(shared: &Arc<Shared>, address: IpAddr) -> std::io::Result<Socket> {
    let sender = UdpSocket::bind((address, 0))?;
    sender.set_nonblocking(true)?;
    let local = sender.local_addr()?;
    let receiver = tokio::net::UdpSocket::from_std(sender.try_clone()?)?;
    let (queue, waiting) = mpsc::channel(QUEUED_DATAGRAMS);
    let tasks = [
        Task::spawn(read(receiver, queue)),
        Task::spawn(process(Arc::clone(shared), local, waiting)),
    ];
    Ok(Socket {
        local,
        sender: Arc::new(sender),
        question: None,
        outside: None,
        _tasks: tasks,
    })
}

type Datagram = (SocketAddr, Vec<u8>);

/// Only empties the socket. The system keeps few datagrams, so everything that
/// takes time happens elsewhere.
async fn read(socket: tokio::net::UdpSocket, queue: mpsc::Sender<Datagram>) {
    loop {
        let mut datagram = Vec::with_capacity(LARGEST_DATAGRAM);
        match socket.recv_buf_from(&mut datagram).await {
            Ok((_, remote)) => {
                let _ = queue.try_send((remote, datagram));
            }
            // An earlier datagram could not be delivered. That concerns one
            // destination, not the socket.
            Err(_) => sleep(Duration::from_millis(10)).await,
        }
    }
}

async fn process(shared: Arc<Shared>, local: SocketAddr, mut waiting: mpsc::Receiver<Datagram>) {
    let mut batch = Vec::with_capacity(BATCH);
    while waiting.recv_many(&mut batch, BATCH).await > 0 {
        batch.retain(|(_, datagram)| {
            // The type of a WireGuard message is followed by three zero bytes.
            let stun = datagram.starts_with(&[1, 1]);
            if stun {
                shared.outside_address(local, datagram);
            }
            !stun
        });
        shared.engine.drive(|network, now| {
            for (remote, datagram) in batch.drain(..) {
                network.receive(now, Route::Direct { local, remote }, &datagram);
            }
        });
    }
}

/// Look up the STUN servers the service recommends.
pub(super) async fn stun_servers(urls: &[String]) -> Vec<SocketAddr> {
    let mut servers = Vec::new();
    for url in urls {
        let Ok(url) = Url::parse_url(url) else {
            continue;
        };
        if let Ok(Ok(found)) =
            timeout(LOOKUP_TIMEOUT, lookup_host((url.host.as_str(), url.port))).await
        {
            servers.extend(found.filter(SocketAddr::is_ipv4).take(1));
        }
    }
    servers
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_addresses_that_work_from_another_device_are_used() {
        for (address, expected) in [
            ("127.0.0.1", false),
            ("169.254.1.2", false),
            ("0.0.0.0", false),
            ("::1", false),
            ("fe80::1", false),
            ("192.168.1.2", true),
            ("203.0.113.7", true),
            ("fd00::1", true),
            ("2001:db8::1", true),
        ] {
            assert_eq!(usable(address.parse().unwrap()), expected, "{address}");
        }
    }
}
