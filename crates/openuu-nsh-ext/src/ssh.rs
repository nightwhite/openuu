//! SSH between paired Macs, over the network of trusted devices: this Mac's own side of it, and
//! the port here that leads to another one's.

use crate::{host_ipc, service};
use openuu_core::network::SSH_PORT;
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::io::Read;
use std::net::{Ipv4Addr, SocketAddr, TcpStream};
use std::path::Path;
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// Whether an SSH server answers on `port` of this Mac: "Remote Login" is on.
pub(crate) fn answers(port: u16) -> bool {
    let address = SocketAddr::from((Ipv4Addr::LOCALHOST, port));
    let Ok(mut stream) = TcpStream::connect_timeout(&address, Duration::from_millis(500)) else {
        return false;
    };
    let _ = stream.set_read_timeout(Some(Duration::from_secs(1)));
    let mut greeting = [0; 4];
    stream.read_exact(&mut greeting).is_ok() && &greeting == b"SSH-"
}

/// Whether Remote Login answered, remembered for a minute: asking leaves a line in the SSH
/// server's log, and the home screen asks every few seconds.
fn remote_login(port: u16) -> bool {
    static ANSWERED: Mutex<BTreeMap<u16, Instant>> = Mutex::new(BTreeMap::new());
    let mut answered = ANSWERED.lock().unwrap();
    let lately = Duration::from_secs(60);
    if answered.get(&port).is_some_and(|at| at.elapsed() < lately) {
        return true;
    }
    let on = answers(port);
    if on {
        answered.insert(port, Instant::now());
    }
    on
}

/// The device of the paired Mac `host_id` in a status of the network.
pub(crate) fn peer<'a>(status: &'a Value, host_id: &str) -> Option<&'a Value> {
    let peers = status["network"]["peers"].as_array()?;
    peers.iter().find(|peer| peer["host_id"] == host_id)
}

/// Whether `name` is a short name macOS gives an account. Nothing else goes into a command that is
/// copied into a terminal: the shell or `ssh` could take it for more than a name.
fn is_login_name(name: &str) -> bool {
    (1..=64).contains(&name.len())
        && !name.starts_with('-')
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
}

/// What to type to get there, through `port` here, as `user` where that is known.
pub(crate) fn command(port: u64, peer_id: &str, user: Option<&str>) -> String {
    // The same address and port range stand for different computers over time.
    let alias = peer_id.get(..12).unwrap_or(peer_id);
    let user = user.filter(|name| is_login_name(name)).unwrap_or("用户名");
    format!("ssh -p {port} -o HostKeyAlias=openuu-{alias} {user}@127.0.0.1")
}

const NOT_ON_THE_NETWORK: &str = "这台 Mac 还不在设备网络里。两台要用同一个服务器，并且配对过";
const NO_ANSWER: &str = "本机后台服务没有回应，请重启 OpenUU 后再试";
/// The daemon refuses a way out only to a device that was removed here.
const REMOVED_HERE: &str = "这台 Mac 在本机被移除过授权";

/// The peer ID of the paired Mac `host_id` on the network.
fn find(dir: &Path, host_id: &str) -> Result<String, String> {
    if !host_ipc::is_hostd_listening_in_dir(dir) {
        // Sharing is off here: the service is started for the network alone. Not while the app is
        // starting or stopping it.
        let _host = service::lock_host();
        service::ensure_host(dir)?;
    }
    let status = ask(dir, json!({"op": "network_status"}))?;
    let device = peer(&status, host_id).ok_or(NOT_ON_THE_NETWORK)?;
    let peer_id = device["peer_id"].as_str().ok_or(NOT_ON_THE_NETWORK)?;
    Ok(peer_id.to_string())
}

/// A way to the SSH server of the paired Mac `host_id`, and what to type to use it as `user`.
pub(crate) fn forward(dir: &Path, host_id: &str, user: Option<&str>) -> Result<String, String> {
    let peer_id = find(dir, host_id)?;
    let reply = ask(
        dir,
        json!({"op": "network_ssh_forward", "peer_id": peer_id}),
    )?;
    let port = reply["local_port"].as_u64().ok_or(NO_ANSWER)?;
    Ok(json!({"command": command(port, &peer_id, user)}).to_string())
}

/// Lets a Mac that was removed here be reached again. It stays removed: nothing opens to it.
pub(crate) fn allow_again(dir: &Path, host_id: &str) -> Result<(), String> {
    let peer_id = find(dir, host_id)?;
    let approve = json!({"op": "network_approve_ssh", "peer_id": peer_id});
    ask(dir, approve).map(drop)
}

/// This Mac's side: whether paired Macs may connect, whether it answers, and as whom. None while
/// the service does not say.
pub(crate) fn state(dir: &Path) -> Option<Value> {
    state_on(dir, SSH_PORT)
}

fn state_on(dir: &Path, port: u16) -> Option<Value> {
    let status = ask(dir, json!({"op": "network_status"})).ok()?;
    let allowed = status["network"]["ssh"].as_bool()?;
    Some(json!({
        "allowed": allowed,
        "remoteLogin": allowed && remote_login(port),
        "user": std::env::var("USER").unwrap_or_default(),
    }))
}

pub(crate) fn set_allowed(dir: &Path, enabled: bool) -> Result<(), String> {
    ask(dir, json!({"op": "network_set_ssh", "enabled": enabled})).map(drop)
}

fn ask(dir: &Path, request: Value) -> Result<Value, String> {
    let raw = host_ipc::call_hostd_in_dir(dir, request).map_err(|_| NO_ANSWER)?;
    let reply: Value = serde_json::from_str(&raw).map_err(|_| NO_ANSWER)?;
    Err(match reply["error"].as_str() {
        None => return Ok(reply),
        Some("not_allowed") => REMOVED_HERE,
        Some("unsupported_device") => "只有两台 Mac 之间能用 SSH",
        Some("not_configured" | "network_unavailable") => "设备网络没有启动",
        Some("port_in_use") => "本机端口被占用",
        Some(_) => NO_ANSWER,
    }
    .into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use std::net::TcpListener;

    /// A server that says `greeting` to whoever connects, once.
    fn serving(greeting: &'static [u8]) -> u16 {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        std::thread::spawn(move || {
            if let Ok((mut stream, _)) = listener.accept() {
                let _ = stream.write_all(greeting);
            }
        });
        port
    }

    #[test]
    fn only_an_ssh_server_counts_as_remote_login() {
        assert!(answers(serving(b"SSH-2.0-OpenSSH_9.9\r\n")));
        assert!(!answers(serving(b"HTTP/1.1 200 OK\r\n")));
        let closed = TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        assert!(!answers(closed));
    }

    #[test]
    fn a_paired_mac_is_found_by_its_pairing() {
        let status = json!({"network": {"peers": [
            {"peer_id": "a", "host_id": null},
            {"peer_id": "b", "host_id": "studio"},
        ]}});
        assert_eq!(peer(&status, "studio").unwrap()["peer_id"], "b");
        assert_eq!(peer(&status, "office"), None);
    }

    #[cfg(unix)]
    #[test]
    fn a_way_to_a_paired_mac_is_asked_of_the_daemon() {
        use std::io::{BufRead, BufReader};
        use std::os::unix::net::UnixListener;
        // A socket's path has little room.
        let dir = std::env::temp_dir().join(format!("ou-ssh-{:x}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let listener = UnixListener::bind(dir.join("hostd.sock")).unwrap();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let mut stream = stream.unwrap();
                let mut line = String::new();
                let _ = BufReader::new(stream.try_clone().unwrap()).read_line(&mut line);
                let op: Value = serde_json::from_str(&line).unwrap_or_default();
                let reply = match op["op"].as_str() {
                    Some("network_status") => json!({"network": {"ssh": true, "peers": [
                        {"peer_id": "abcdefghijklmnop", "host_id": "studio"},
                        {"peer_id": "qrstuvwxyz", "host_id": "old"},
                    ]}}),
                    Some("network_ssh_forward") if op["peer_id"] == "abcdefghijklmnop" => {
                        json!({"local_port": 42005})
                    }
                    // Only the way out is asked for: nothing is allowed in here.
                    Some("network_approve_ssh") if op["peer_id"] == "qrstuvwxyz" => {
                        json!({"ok": true})
                    }
                    _ => json!({"error": "not_allowed"}),
                };
                let _ = writeln!(stream, "{reply}");
            }
        });
        for user in [None, Some("wang")] {
            let reply = forward(&dir, "studio", user).unwrap();
            let reply: Value = serde_json::from_str(&reply).unwrap();
            assert_eq!(reply["command"], command(42005, "abcdefghijklmnop", user));
        }
        let refused = |host_id| forward(&dir, host_id, None).unwrap_err();
        assert_eq!(refused("office"), NOT_ON_THE_NETWORK);
        assert_eq!(refused("old"), REMOVED_HERE);
        assert_eq!(allow_again(&dir, "old"), Ok(()));
        assert_eq!(allow_again(&dir, "office"), Err(NOT_ON_THE_NETWORK.into()));
        assert_eq!(state(&dir).unwrap()["allowed"], true);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_server_that_answered_is_not_asked_again_at_once() {
        let port = serving(b"SSH-2.0-OpenSSH_9.9\r\n");
        assert!(remote_login(port));
        // It answered once only, and would refuse a second caller.
        std::thread::sleep(Duration::from_millis(100));
        assert!(remote_login(port));
    }

    #[cfg(unix)]
    #[test]
    fn remote_login_is_looked_at_only_while_macs_are_let_in() {
        use std::io::{BufRead, BufReader};
        use std::os::unix::net::UnixListener;
        let dir = std::env::temp_dir().join(format!("ou-sshl-{:x}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let daemon = UnixListener::bind(dir.join("hostd.sock")).unwrap();
        std::thread::spawn(move || {
            for stream in daemon.incoming() {
                let mut stream = stream.unwrap();
                let mut line = String::new();
                let _ = BufReader::new(stream.try_clone().unwrap()).read_line(&mut line);
                let _ = writeln!(
                    stream,
                    "{}",
                    json!({"network": {"ssh": false, "peers": []}})
                );
            }
        });
        let ssh_server = TcpListener::bind("127.0.0.1:0").unwrap();
        ssh_server.set_nonblocking(true).unwrap();
        let port = ssh_server.local_addr().unwrap().port();
        assert_eq!(state_on(&dir, port).unwrap()["remoteLogin"], false);
        let caller = ssh_server.accept().map(drop).map_err(|e| e.kind());
        assert_eq!(caller, Err(std::io::ErrorKind::WouldBlock), "it was called");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn the_command_keeps_each_mac_s_key_apart() {
        assert_eq!(
            command(42001, "abcdefghijklmnop", None),
            "ssh -p 42001 -o HostKeyAlias=openuu-abcdefghijkl 用户名@127.0.0.1"
        );
    }

    #[test]
    fn the_command_names_the_account_when_that_is_known() {
        let long = "a".repeat(64);
        for user in ["wang", "wang.xiao_2-b", "_guest", long.as_str()] {
            assert_eq!(
                command(42001, "abcdefghijklmnop", Some(user)),
                format!("ssh -p 42001 -o HostKeyAlias=openuu-abcdefghijkl {user}@127.0.0.1")
            );
        }
    }

    #[test]
    fn only_a_login_name_gets_into_the_command() {
        let too_long = "a".repeat(65);
        for user in [
            "",
            "a b",
            "a@b",
            "-x",
            "-oProxyCommand=x",
            "a;ls",
            "$(ls)",
            "a'b",
            "a\nb",
            "王",
            &too_long,
        ] {
            assert_eq!(
                command(42001, "abcdefghijklmnop", Some(user)),
                command(42001, "abcdefghijklmnop", None),
                "{user:?}"
            );
        }
    }
}
