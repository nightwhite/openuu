//! Verify the production PLI send helper reaches an actual WebRTC sender.
use std::sync::Arc;
use std::time::{Duration, Instant};

use bytes::Bytes;
use openuu_nsh_ext::jbuf::{JitterConfig, RtpIn};
use openuu_nsh_ext::video_receiver::{VideoEvent, VideoReceiver, send_pli};
use tokio::sync::mpsc;
use webrtc::api::APIBuilder;
use webrtc::api::interceptor_registry::register_default_interceptors;
use webrtc::api::media_engine::{MIME_TYPE_H264, MediaEngine};
use webrtc::interceptor::registry::Registry;
use webrtc::peer_connection::configuration::RTCConfiguration;
use webrtc::rtcp::payload_feedbacks::picture_loss_indication::PictureLossIndication;
use webrtc::rtp::header::Header;
use webrtc::rtp::packet::Packet;
use webrtc::rtp_transceiver::rtp_codec::RTCRtpCodecCapability;
use webrtc::track::track_local::track_local_static_rtp::TrackLocalStaticRTP;
use webrtc::track::track_local::{TrackLocal, TrackLocalWriter};

#[tokio::test]
async fn loss_feedback_reaches_the_remote_rtp_sender() -> anyhow::Result<()> {
    let mut engine = MediaEngine::default();
    engine.register_default_codecs()?;
    let registry = register_default_interceptors(Registry::new(), &mut engine)?;
    let api = APIBuilder::new()
        .with_media_engine(engine)
        .with_interceptor_registry(registry)
        .build();
    let sender_pc = api.new_peer_connection(RTCConfiguration::default()).await?;
    let receiver_pc = api.new_peer_connection(RTCConfiguration::default()).await?;
    let track = Arc::new(TrackLocalStaticRTP::new(
        RTCRtpCodecCapability {
            mime_type: MIME_TYPE_H264.to_owned(),
            ..Default::default()
        },
        "video".into(),
        "test".into(),
    ));
    let sender = sender_pc
        .add_track(Arc::clone(&track) as Arc<dyn TrackLocal + Send + Sync>)
        .await?;
    let (track_tx, mut track_rx) = mpsc::unbounded_channel();
    receiver_pc.on_track(Box::new(move |remote, _, _| {
        let tx = track_tx.clone();
        Box::pin(async move {
            let _ = tx.send(remote.ssrc());
        })
    }));

    let offer = sender_pc.create_offer(None).await?;
    let mut gather = sender_pc.gathering_complete_promise().await;
    sender_pc.set_local_description(offer).await?;
    tokio::time::timeout(Duration::from_secs(10), gather.recv()).await?;
    receiver_pc
        .set_remote_description(sender_pc.local_description().await.unwrap())
        .await?;
    let answer = receiver_pc.create_answer(None).await?;
    let mut gather = receiver_pc.gathering_complete_promise().await;
    receiver_pc.set_local_description(answer).await?;
    tokio::time::timeout(Duration::from_secs(10), gather.recv()).await?;
    sender_pc
        .set_remote_description(receiver_pc.local_description().await.unwrap())
        .await?;

    let media_ssrc = tokio::time::timeout(Duration::from_secs(15), async {
        let mut sequence = 0;
        loop {
            track
                .write_rtp(&Packet {
                    header: Header {
                        version: 2,
                        sequence_number: sequence,
                        timestamp: 100,
                        marker: true,
                        ..Default::default()
                    },
                    payload: Bytes::from_static(&[0x65, 1, 2, 3]),
                })
                .await?;
            sequence = sequence.wrapping_add(1);
            tokio::select! {
                Some(ssrc) = track_rx.recv() => break Ok::<u32, webrtc::Error>(ssrc),
                _ = tokio::time::sleep(Duration::from_millis(50)) => {}
            }
        }
    })
    .await??;

    // Inject a sequence gap into the production receiver, then send its
    // resulting PLI over the real connection and observe it at the sender.
    let mut receiver = VideoReceiver::new(JitterConfig::default());
    let start = Instant::now();
    let packet = |sequence_number, timestamp, marker, payload: &'static [u8]| RtpIn {
        sequence_number,
        timestamp,
        marker,
        payload: Bytes::from_static(payload),
    };
    receiver.push(packet(100, 100, true, &[0x61, 1, 2]), start);
    receiver.poll(start + Duration::from_millis(150));
    // Anchored and contiguous, the frame resolves at push time without
    // waiting out the inactivity window.
    assert!(
        receiver
            .push(
                packet(101, 200, true, &[0x65, 1, 2]),
                start + Duration::from_millis(60),
            )
            .iter()
            .any(|event| matches!(event, VideoEvent::Frame { .. }))
    );
    receiver.push(
        packet(102, 300, false, &[0x61, 1, 2]),
        start + Duration::from_millis(700),
    );
    receiver.push(
        packet(104, 300, true, &[0x61, 1, 2]),
        start + Duration::from_millis(701),
    );
    let request = receiver.poll(start + Duration::from_millis(851));
    assert!(
        request
            .iter()
            .any(|event| matches!(event, VideoEvent::RequestKeyframe))
    );
    send_pli(&receiver_pc, 42, media_ssrc).await?;
    let pli = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let (packets, _) = sender.read_rtcp().await?;
            if let Some(pli) = packets
                .iter()
                .find_map(|p| p.as_any().downcast_ref::<PictureLossIndication>())
            {
                break Ok::<PictureLossIndication, webrtc::Error>(pli.clone());
            }
        }
    })
    .await??;
    assert_eq!(pli.media_ssrc, media_ssrc);
    assert_eq!(pli.sender_ssrc, 42);
    sender_pc.close().await?;
    receiver_pc.close().await?;
    Ok(())
}
