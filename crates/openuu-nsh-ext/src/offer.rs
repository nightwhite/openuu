//! The offer as it is sent when it carries the handshake (contract C1). A host that reads the line
//! can answer before the control channel is open; one that does not ignores it.

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;

const ATTRIBUTE: &str = "a=openuu-handshake:";

/// The local description with the handshake after its `t=` line. The local description keeps none.
pub(crate) fn carrying_handshake(sdp: &str, handshake: &[u8]) -> String {
    let mut sent = String::with_capacity(sdp.len() + handshake.len() * 4 / 3 + 64);
    let mut placed = false;
    for line in sdp.split_inclusive('\n') {
        sent.push_str(line);
        if !placed && line.starts_with("t=") {
            sent.push_str(ATTRIBUTE);
            sent.push_str(&STANDARD.encode(handshake));
            sent.push_str("\r\n");
            placed = true;
        }
    }
    sent
}

#[cfg(test)]
mod tests {
    use super::*;

    const OFFER: &str = "v=0\r\no=- 4611731400430051336 2 IN IP4 127.0.0.1\r\ns=-\r\nt=0 0\r\n\
        a=group:BUNDLE 0\r\nm=application 9 UDP/DTLS/SCTP webrtc-datachannel\r\nc=IN IP4 0.0.0.0\r\n";

    #[test]
    fn the_handshake_follows_the_time_line_and_reads_back_as_it_was_sent() {
        let handshake = br#"{"type":"handshake","device_id":"mac-1","platform":"mac_os"}"#;
        let sent = carrying_handshake(OFFER, &handshake[..]);
        let lines: Vec<&str> = sent.split_inclusive("\r\n").collect();
        assert_eq!(lines[3], "t=0 0\r\n");
        let attribute = lines[4]
            .strip_prefix(ATTRIBUTE)
            .expect("the handshake follows the time line")
            .trim_end();
        assert_eq!(STANDARD.decode(attribute).unwrap(), &handshake[..]);
        assert_eq!(sent.matches("openuu-handshake").count(), 1);
        assert_eq!(sent.replace(&lines[4], ""), OFFER);
    }
}
