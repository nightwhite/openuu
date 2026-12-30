use std::io;
use std::net::{SocketAddr, UdpSocket as StdUdpSocket};
use std::os::fd::{AsRawFd, RawFd};
use std::sync::Arc;

use tokio::net::UdpSocket;
use tokio::sync::mpsc;
use tokio::time::{Duration, Instant};

use super::agent_path_test::agent_on;
use super::agent_socket_test::{full_cone, gather_all, stun_url, two_homed_vnet};
use super::agent_ttl::{
    is_opening_target, opening_applies, CONTROLLING_TTL_WAIT, OPENING_SRFLX_WINDOW, OPENING_TTL,
};
use super::*;
use crate::candidate::CandidateType;
use crate::error::{Error, Result};

#[test]
fn test_opening_ttl_applies_by_role_and_time() {
    let t0 = Instant::now();
    let creds = t0 + Duration::from_millis(10);
    let just_after = creds + Duration::from_millis(1);

    // A packet from the peer ends the opening for that address, whatever else is known.
    assert!(!opening_applies(false, just_after, Some(creds), None, true));
    assert!(!opening_applies(
        true,
        just_after,
        Some(creds),
        Some(creds),
        true
    ));

    // Controlled: until a packet arrives, or one window after the server reflexive candidate.
    assert!(opening_applies(false, just_after, Some(creds), None, false));
    // Without such a candidate the window counts from the credentials: low checks reach nobody, and the peer may
    // have no address of ours to open the way from its side.
    assert!(!opening_applies(
        false,
        creds + OPENING_SRFLX_WINDOW,
        Some(creds),
        None,
        false
    ));
    // A candidate announced long before the credentials has not used the window up.
    assert!(opening_applies(
        false,
        creds + OPENING_SRFLX_WINDOW - Duration::from_millis(1),
        Some(creds),
        Some(t0),
        false
    ));
    assert!(opening_applies(
        false,
        t0 + OPENING_SRFLX_WINDOW - Duration::from_millis(1),
        Some(creds),
        Some(t0),
        false
    ));
    assert!(!opening_applies(
        false,
        creds + OPENING_SRFLX_WINDOW,
        Some(creds),
        Some(t0),
        false
    ));

    // Controlling: only for a candidate that came after the remote credentials, and only for
    // CONTROLLING_TTL_WAIT. Before the candidate is known, and when it was announced before the
    // credentials, checks go out normally.
    assert!(!opening_applies(true, just_after, Some(creds), None, false));
    assert!(!opening_applies(
        true,
        just_after,
        Some(creds),
        Some(t0),
        false
    ));
    assert!(!opening_applies(true, just_after, None, Some(creds), false));
    assert!(opening_applies(
        true,
        creds + CONTROLLING_TTL_WAIT - Duration::from_millis(1),
        Some(creds),
        Some(creds),
        false
    ));
    assert!(!opening_applies(
        true,
        creds + CONTROLLING_TTL_WAIT,
        Some(creds),
        Some(creds),
        false
    ));
}

#[test]
fn test_only_global_ipv4_peers_get_the_opening_ttl() {
    for dst in ["8.8.8.8:3478", "198.20.0.1:9"] {
        assert!(is_opening_target(dst.parse().unwrap()), "{dst} is global");
    }
    for dst in [
        "192.168.0.1:3478",
        "10.2.0.1:9",
        "127.0.0.1:9",
        "198.18.0.1:9",
        "[2606:4700::1111]:3478",
    ] {
        assert!(
            !is_opening_target(dst.parse().unwrap()),
            "{dst} is not global IPv4"
        );
    }
}

/// Turns on IP_RECVTTL for `fd`, so that each datagram carries the TTL it arrived with.
fn enable_recvttl(fd: RawFd) -> io::Result<()> {
    let on: libc::c_int = 1;
    // SAFETY: `on` outlives the call, and the length matches its type.
    let rc = unsafe {
        libc::setsockopt(
            fd,
            libc::IPPROTO_IP,
            libc::IP_RECVTTL,
            (&on as *const libc::c_int).cast(),
            std::mem::size_of::<libc::c_int>() as libc::socklen_t,
        )
    };
    if rc != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// The cmsg type that carries the TTL of a datagram after IP_RECVTTL: IP_TTL on Linux, IP_RECVTTL on macOS.
const TTL_CMSG: libc::c_int = if cfg!(target_os = "linux") {
    libc::IP_TTL
} else {
    libc::IP_RECVTTL
};

/// Receives one datagram on `fd` and returns the IP TTL it arrived with.
fn recv_ttl(fd: RawFd) -> io::Result<u8> {
    let mut data = [0_u8; 64];
    let mut control = [0_u8; 64];
    let mut iov = libc::iovec {
        iov_base: data.as_mut_ptr().cast(),
        iov_len: data.len(),
    };
    // SAFETY: msghdr is plain data, and every pointer in it refers to a local that outlives the
    // recvmsg call.
    let mut msg: libc::msghdr = unsafe { std::mem::zeroed() };
    msg.msg_iov = &mut iov;
    msg.msg_iovlen = 1 as _;
    msg.msg_control = control.as_mut_ptr().cast();
    msg.msg_controllen = control.len() as _;
    // SAFETY: fd is an open socket and msg points at the buffers above.
    if unsafe { libc::recvmsg(fd, &mut msg, 0) } < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: the control buffer holds the cmsg records the kernel wrote for this message.
    unsafe {
        let mut hdr = libc::CMSG_FIRSTHDR(&msg);
        while !hdr.is_null() {
            if (*hdr).cmsg_level == libc::IPPROTO_IP && (*hdr).cmsg_type == TTL_CMSG {
                // The TTL is the low byte of the value (an int on Linux, a byte on macOS).
                return Ok(*libc::CMSG_DATA(hdr));
            }
            hdr = libc::CMSG_NXTHDR(&msg, hdr);
        }
    }
    Err(io::Error::other("no IP_TTL control message"))
}

#[tokio::test]
async fn test_opening_packet_leaves_with_ttl_4_and_the_socket_keeps_its_ttl() -> Result<()> {
    let rx = StdUdpSocket::bind("127.0.0.1:0")?;
    enable_recvttl(rx.as_raw_fd())?;
    rx.set_read_timeout(Some(Duration::from_secs(5)))?;
    let dst: SocketAddr = rx.local_addr()?;

    let tx = Arc::new(UdpSocket::bind("127.0.0.1:0").await?);
    let before = socket2::SockRef::from(&*tx).ttl()?;
    let conn: Arc<dyn util::Conn + Send + Sync> = tx.clone();

    crate::util::send_on(&conn, b"opening", dst, Some(OPENING_TTL)).await?;
    assert_eq!(u32::from(recv_ttl(rx.as_raw_fd())?), OPENING_TTL);
    assert_eq!(
        socket2::SockRef::from(&*tx).ttl()?,
        before,
        "TTL is put back"
    );

    crate::util::send_on(&conn, b"normal", dst, None).await?;
    assert_eq!(u32::from(recv_ttl(rx.as_raw_fd())?), before);
    Ok(())
}

/// Accepts a remote agent (controlled role) with the remote credentials of `peer`, without
/// waiting for a connection. The cancel sender is kept by the caller.
fn accept_from(
    agent: &Arc<Agent>,
    peer_ufrag: String,
    peer_pwd: String,
) -> (mpsc::Sender<()>, tokio::task::JoinHandle<Result<()>>) {
    let (cancel, cancel_rx) = mpsc::channel(1);
    let agent = Arc::clone(agent);
    let task = tokio::spawn(async move {
        agent.accept(cancel_rx, peer_ufrag, peer_pwd).await?;
        Ok(())
    });
    (cancel, task)
}

#[tokio::test]
async fn test_controlled_server_reflexive_waits_for_the_opening_packet() -> Result<()> {
    let v = two_homed_vnet(full_cone()).await?;
    let a = agent_on(&v.net0, vec![stun_url()], None).await?;
    let b = agent_on(&v.net1, vec![stun_url()], None).await?;
    let a_locals = gather_all(&a).await?;
    let a_srflx: Vec<_> = a_locals
        .iter()
        .filter(|c| c.candidate_type() == CandidateType::ServerReflexive)
        .cloned()
        .collect();
    assert!(
        !a_srflx.is_empty(),
        "a has a server reflexive candidate to open toward"
    );

    // b is controlled and has the remote credentials before it gathers: its server reflexive
    // candidate must be held back.
    let (a_ufrag, a_pwd) = a.get_local_user_credentials().await;
    let (_cancel, _accepting) = accept_from(&b, a_ufrag, a_pwd);
    let b_locals = gather_all(&b).await?;
    assert!(
        b_locals
            .iter()
            .all(|c| c.candidate_type() != CandidateType::ServerReflexive),
        "b's server reflexive candidate is held before its opening packet has left"
    );

    // The opening packet goes out toward a's server reflexive address, which is global.
    let started = Instant::now();
    for c in &a_srflx {
        b.add_remote_candidate(c)?;
    }
    loop {
        let announced = b
            .get_local_candidates()
            .await?
            .iter()
            .any(|c| c.candidate_type() == CandidateType::ServerReflexive);
        if announced {
            break;
        }
        if started.elapsed() > Duration::from_millis(500) {
            return Err(Error::Other(
                "b's server reflexive candidate was not released by its opening packet".to_owned(),
            ));
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    a.close().await?;
    b.close().await?;
    v.close().await?;
    Ok(())
}
