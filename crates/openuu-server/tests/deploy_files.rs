//! The shipped relay files must give a relay that the Macs can use.

use openuu_server::relays_over_udp;

const COMPOSE: &str = include_str!("../../../deploy/coturn/docker-compose.yml");
const ENV_EXAMPLE: &str = include_str!("../../../deploy/coturn/signal-account.env.example");
const TURN_CONF: &str = include_str!("../../../deploy/coturn/turnserver.conf");
const SEALOS: &str = include_str!("../../../deploy/sealos/openuu-server.yaml");

/// The rest of the line after `before`, without its closing quote and braces.
fn value<'a>(text: &'a str, before: &str) -> &'a str {
    let (_, after) = text.split_once(before).expect(before);
    after.lines().next().unwrap().trim_matches(['"', '}'])
}

#[test]
fn every_turn_url_example_offers_udp_on_3478() {
    let sealos = SEALOS.split_once("- name: OPENUU_TURN_URLS").unwrap().1;
    for urls in [
        value(COMPOSE, "RSDESK_TURN_URLS:-"),
        value(ENV_EXAMPLE, "\nOPENUU_TURN_URLS="),
        value(sealos, "value: \""),
    ] {
        let mut urls = urls.split(',');
        assert!(urls.any(|url| relays_over_udp(url) && url.contains(":3478?")));
    }
}

#[test]
fn the_coturn_files_relay_from_the_host_and_hold_no_secret() {
    // coturn accepts every secret it is given: a placeholder is a public password.
    assert!(
        !TURN_CONF
            .lines()
            .any(|line| line.starts_with("static-auth-secret"))
    );
    for setting in [
        "network_mode: host",
        "--relay-ip=",
        "--external-ip=",
        "--static-auth-secret=${OPENUU_TURN_SECRET:?",
    ] {
        assert!(COMPOSE.contains(setting), "{setting}");
    }
    // Compose fails on the inner name of `${A:-${B:?}}` even when A is set.
    for line in COMPOSE.lines() {
        assert!(!(line.contains(":-${") && line.contains(":?")), "{line}");
    }
}
