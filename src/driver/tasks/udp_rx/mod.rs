mod decode_sizes;
mod playout_buffer;
mod ssrc_state;

use self::{decode_sizes::*, playout_buffer::*, ssrc_state::*};

use super::message::*;
use crate::driver::{CryptoMode, DecodeMode};
use crate::{
    constants::*,
    driver::crypto::Cipher,
    events::{context_data::VoiceTick, internal_data::*, CoreContext},
    Config,
};
use bytes::BytesMut;
use discortp::{
    demux::{self, DemuxedMut},
    rtp::RtpPacket,
};
use discortp::{MutablePacket, Packet};
use flume::Receiver;
use std::sync::{
    atomic::{AtomicU16, Ordering},
    RwLock,
};
use std::{
    collections::{HashMap, HashSet, VecDeque},
    num::Wrapping,
    sync::Arc,
    time::Duration,
};
use tokio::{net::UdpSocket, select, time::Instant};
use tracing::{error, instrument, trace, warn};

type RtpSequence = Wrapping<u16>;
type RtpTimestamp = Wrapping<u32>;
type RtpSsrc = u32;

/// How long the DAVE frames of an SSRC whose user is not yet known are held for, awaiting the
/// `Speaking` event that names them.
const HELD_FOR: Duration = Duration::from_secs(1);

struct UdpRx {
    cipher: Cipher,
    crypto_mode: CryptoMode,
    decoder_map: HashMap<RtpSsrc, SsrcState>,
    config: Config,
    rx: Receiver<UdpRxMessage>,
    ssrc_signalling: Arc<SsrcTracker>,
    udp_socket: UdpSocket,
    dave_session: Arc<RwLock<Option<davey::DaveSession>>>,
    dave_protocol_version: Arc<AtomicU16>,
    /// DAVE frames, as received, of SSRCs whose user is not yet known, with when they arrived.
    held_frames: HashMap<RtpSsrc, VecDeque<(Instant, BytesMut)>>,
}

impl UdpRx {
    /// Processes again the held frames of every SSRC whose user is now known, bar any which have
    /// been held for too long.
    async fn release_held_frames(&mut self, interconnect: &Interconnect) {
        if self.held_frames.is_empty() {
            return;
        }

        let now = Instant::now();
        let known: Vec<RtpSsrc> = self
            .held_frames
            .keys()
            .copied()
            .filter(|ssrc| self.ssrc_signalling.ssrc_user_map.contains_key(ssrc))
            .collect();

        for ssrc in known {
            for (at, frame) in self.held_frames.remove(&ssrc).unwrap_or_default() {
                if now.duration_since(at) < HELD_FOR {
                    self.process_udp_message(interconnect, frame).await;
                }
            }
        }
    }

    #[instrument(skip(self))]
    async fn run(&mut self, interconnect: &mut Interconnect) {
        let mut cleanup_time = Instant::now();
        let mut playout_time = Instant::now() + TIMESTEP_LENGTH;
        let mut byte_dest: Option<BytesMut> = None;

        loop {
            if byte_dest.is_none() {
                byte_dest = Some(BytesMut::zeroed(VOICE_PACKET_MAX));
            }

            select! {
                Ok((len, _addr)) = self.udp_socket.recv_from(byte_dest.as_mut().unwrap()) => {
                    let mut pkt = byte_dest.take().unwrap();
                    pkt.truncate(len);

                    // Held frames come before this packet: were it processed first, playout would
                    // start from it, and discard them as late.
                    self.release_held_frames(interconnect).await;
                    self.process_udp_message(interconnect, pkt).await;
                    // Their user may have become known in the meantime.
                    self.release_held_frames(interconnect).await;
                },
                msg = self.rx.recv_async() => {
                    match msg {
                        Ok(UdpRxMessage::ReplaceInterconnect(i)) => {
                            *interconnect = i;
                        },
                        Ok(UdpRxMessage::SetConfig(new_config)) => {
                            if let DecodeMode::Decode(old_config) = &mut self.config.decode_mode {
                                if *old_config != new_config {
                                    *old_config = new_config;
                                    self.decoder_map.values_mut().for_each(|v| v.reconfigure_decoder(new_config));
                                }
                            }
                        },
                        Err(flume::RecvError::Disconnected) => break,
                    }
                },
                () = tokio::time::sleep_until(playout_time) => {
                    let mut tick = VoiceTick {
                        speaking: HashMap::new(),
                        silent: HashSet::new(),
                    };

                    for (ssrc, state) in &mut self.decoder_map {
                        match state.get_voice_tick(&self.config) {
                            Ok(Some(data)) => {
                                tick.speaking.insert(*ssrc, data);
                            },
                            Ok(None) => {
                                if !state.disconnected {
                                    tick.silent.insert(*ssrc);
                                }
                            },
                            Err(e) => {
                                warn!("Decode error for SSRC {ssrc}: {e:?}");
                                tick.silent.insert(*ssrc);
                            },
                        }
                    }

                    playout_time += TIMESTEP_LENGTH;

                    drop(interconnect.events.send(EventMessage::FireCoreEvent(CoreContext::VoiceTick(tick))));
                },
                () = tokio::time::sleep_until(cleanup_time) => {
                    // periodic cleanup.
                    let now = Instant::now();

                    // check ssrc map to see if the WS task has informed us of any disconnects.
                    loop {
                        // This is structured in an odd way to prevent deadlocks.
                        // while-let seemed to keep the dashmap iter() alive for block scope, rather than
                        // just the initialiser.
                        let id = {
                            if let Some(id) = self.ssrc_signalling.disconnected_users.iter().next().map(|v| *v.key()) {
                                id
                            } else {
                                break;
                            }
                        };

                        _ = self.ssrc_signalling.disconnected_users.remove(&id);
                        if let Some((_, ssrc)) = self.ssrc_signalling.user_ssrc_map.remove(&id) {
                            let _ = self.ssrc_signalling.ssrc_user_map.remove(&ssrc);

                            if let Some(state) = self.decoder_map.get_mut(&ssrc) {
                                // don't cleanup immediately: leave for later cycle
                                // this is key with reorder/jitter buffers where we may
                                // still need to decode post disconnect for ~0.2s.
                                state.prune_time = now + Duration::from_secs(1);
                                state.disconnected = true;
                            }
                        }
                    }

                    // now remove all dead ssrcs.
                    self.decoder_map.retain(|_, v| v.prune_time > now);

                    // and frames held for SSRCs never named by a `Speaking` event.
                    self.held_frames.retain(|_, frames| {
                        frames.back().is_some_and(|(at, _)| now.duration_since(*at) < HELD_FOR)
                    });

                    cleanup_time = now + Duration::from_secs(5);
                },
            }
        }
    }

    async fn process_udp_message(&mut self, interconnect: &Interconnect, mut packet: BytesMut) {
        // NOTE: errors here (and in general for UDP) are not fatal to the connection.
        // Panics should be avoided due to adversarial nature of rx'd packets,
        // but correct handling should not prompt a reconnect.
        //
        // For simplicity, if the event task fails then we nominate the mixing thread
        // to rebuild their context etc. (hence, the `let _ =` statements.), as it will
        // try to make contact every 20ms.
        let crypto_mode = self.crypto_mode;

        match demux::demux_mut(packet.as_mut()) {
            DemuxedMut::Rtp(mut rtp) => {
                if !rtp_valid(&rtp.to_immutable()) {
                    error!("Illegal RTP message received.");
                    return;
                }

                // A copy, as received, of a packet from an SSRC whose user is not yet known:
                // if it is a DAVE frame, it is held and processed again once they are.
                // The same goes if earlier frames are still held, as the user may become known at
                // any time: this one must not overtake them.
                let received = (self.dave_protocol_version.load(Ordering::Relaxed) != 0
                    && (self.held_frames.contains_key(&rtp.get_ssrc())
                        || !self
                            .ssrc_signalling
                            .ssrc_user_map
                            .contains_key(&rtp.get_ssrc())))
                .then(|| BytesMut::from(rtp.packet()));

                let mut packet_data = if self.config.decode_mode.should_decrypt() {
                    let out = self.cipher.decrypt_rtp_in_place(&mut rtp).map(|(s, t)| {
                        if rtp.get_padding() != 0 {
                            let payload = rtp.payload();
                            let payload_length = payload.len();
                            let padding_count = payload[payload_length - t - 1] as usize;

                            (s, t + padding_count, true)
                        } else {
                            (s, t, true)
                        }
                    });

                    if let Err(ref e) = out {
                        warn!("RTP decryption failed: {:?}", e);
                    }

                    out.ok()
                } else {
                    None
                };

                if let Some((rtp_body_start, rtp_body_tail, decrypted)) = packet_data {
                    let ssrc = rtp.get_ssrc();
                    let seq = rtp.get_sequence().0;
                    let payload = rtp.payload_mut();
                    let payload_length = payload.len();
                    let body = &mut payload[rtp_body_start..payload_length - rtp_body_tail];
                    let body_length = body.len();

                    // A packet holding only RTP padding carries no audio: senders emit runs of
                    // these as bandwidth probes when they start to transmit. Handing one to the
                    // decoder fails, and giving it a playout slot inserts 20ms of concealment,
                    // so its sequence number is instead marked as passed over.
                    if body_length == 0 {
                        if let Some(entry) = self.decoder_map.get_mut(&ssrc) {
                            entry.skip_packet(seq);
                        }
                        return;
                    }

                    // If the packet is transport-decrypted, DAVE is enabled, and the packet
                    // looks encrypted: https://daveprotocol.com/#protocol-frame-check
                    // The packet must be at least 11 bytes consisting of:
                    // - 8 byte truncated AES128-GCM authentication tag
                    // - 1 byte protocol supplemental data size
                    // - 2 byte magic marker
                    if decrypted
                        && self.dave_protocol_version.load(Ordering::Relaxed) != 0
                        && body_length >= 11
                        && body[body_length - DAVE_MAGIC_MARKER.len()..body_length]
                            == DAVE_MAGIC_MARKER
                    {
                        // Silently drop encrypted packets if it's not possible to decrypt them for
                        // one reason or another; otherwise there'd be error logs for trying to decode
                        // Opus
                        if let Some(received) = received {
                            // A user's first frames may arrive a few milliseconds before the
                            // `Speaking` event naming them: hold these for a while rather than
                            // lose the start of what they say.
                            let now = Instant::now();
                            let frames = self.held_frames.entry(ssrc).or_default();
                            while frames
                                .front()
                                .is_some_and(|(at, _)| now.duration_since(*at) >= HELD_FOR)
                            {
                                frames.pop_front();
                            }
                            frames.push_back((now, received));
                            return;
                        }
                        let Some(user_id) = self.ssrc_signalling.ssrc_user_map.get(&ssrc) else {
                            return;
                        };
                        let Some(ref mut dave_session) = *self.dave_session.write().unwrap() else {
                            return;
                        };

                        if !dave_session.is_ready() {
                            return;
                        }

                        let result = dave_session.decrypt(user_id.0, davey::MediaType::AUDIO, body);

                        match result {
                            Ok(decrypted_body) => {
                                packet_data = Some((
                                    rtp_body_start,
                                    rtp_body_tail + (body.len() - decrypted_body.len()),
                                    decrypted,
                                ));
                                body[..decrypted_body.len()].copy_from_slice(&decrypted_body);
                            },
                            Err(davey::errors::DecryptError::NoDecryptorForUser)
                            | Err(davey::errors::DecryptError::DecryptionFailed(
                                davey::errors::DecryptorDecryptError::NoValidCryptorFound {
                                    ..
                                },
                            )) => {
                                // Silently drop encrypted packets for users whose ratchets are not configured yet.
                                return;
                            },
                            Err(e) => {
                                error!(error = ?e, "DAVE decryption failed");
                                return;
                            },
                        }
                    }
                }

                let rtp = rtp.to_immutable();
                let (rtp_body_start, rtp_body_tail, decrypted) = packet_data.unwrap_or_else(|| {
                    (
                        crypto_mode.payload_prefix_len(),
                        crypto_mode.payload_suffix_len(),
                        false,
                    )
                });

                let entry = self
                    .decoder_map
                    .entry(rtp.get_ssrc())
                    .or_insert_with(|| SsrcState::new(&rtp, crypto_mode, &self.config));

                // Only do this on RTP, rather than RTCP -- this pins decoder state liveness
                // to *speech* rather than just presence.
                entry.refresh_timer(self.config.decode_state_timeout.into());

                let store_pkt = StoredPacket {
                    packet: packet.freeze(),
                    decrypted,
                };
                let packet = store_pkt.packet.clone();
                entry.store_packet(store_pkt, &self.config);

                drop(interconnect.events.send(EventMessage::FireCoreEvent(
                    CoreContext::RtpPacket(InternalRtpPacket {
                        packet,
                        payload_offset: rtp_body_start,
                        payload_end_pad: rtp_body_tail,
                    }),
                )));
            },
            DemuxedMut::Rtcp(mut rtcp) => {
                let packet_data = if self.config.decode_mode.should_decrypt() {
                    let out = self.cipher.decrypt_rtcp_in_place(&mut rtcp);

                    if let Err(ref e) = out {
                        warn!("RTCP decryption failed: {:?}", e);
                    }

                    out.ok()
                } else {
                    None
                };

                let (start, tail) = packet_data.unwrap_or_else(|| {
                    (
                        crypto_mode.payload_prefix_len(),
                        crypto_mode.payload_suffix_len(),
                    )
                });

                drop(interconnect.events.send(EventMessage::FireCoreEvent(
                    CoreContext::RtcpPacket(InternalRtcpPacket {
                        packet: packet.freeze(),
                        payload_offset: start,
                        payload_end_pad: tail,
                    }),
                )));
            },
            DemuxedMut::FailedParse(t) => {
                warn!("Failed to parse message of type {:?}.", t);
            },
            DemuxedMut::TooSmall => {
                warn!("Illegal UDP packet from voice server.");
            },
        }
    }
}

#[instrument(skip(interconnect, rx, cipher))]
pub(crate) async fn runner(
    mut interconnect: Interconnect,
    rx: Receiver<UdpRxMessage>,
    cipher: Cipher,
    crypto_mode: CryptoMode,
    config: Config,
    udp_socket: UdpSocket,
    ssrc_signalling: Arc<SsrcTracker>,
    dave_session: Arc<RwLock<Option<davey::DaveSession>>>,
    dave_protocol_version: Arc<AtomicU16>,
) {
    trace!("UDP receive handle started.");

    let mut state = UdpRx {
        cipher,
        crypto_mode,
        decoder_map: HashMap::new(),
        config,
        rx,
        ssrc_signalling,
        udp_socket,
        dave_session,
        dave_protocol_version,
        held_frames: HashMap::new(),
    };

    state.run(&mut interconnect).await;

    trace!("UDP receive handle stopped.");
}

#[inline]
fn rtp_valid(packet: &RtpPacket<'_>) -> bool {
    packet.get_version() == RTP_VERSION && packet.get_payload_type() == RTP_PROFILE_TYPE
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::driver::crypto::CryptoState;
    use discortp::rtp::MutableRtpPacket;
    use serenity_voice_model::id::UserId;
    use std::num::NonZeroU8;

    const SPEAKER: RtpSsrc = 1;
    const OTHER_SPEAKER: RtpSsrc = 2;
    const FIRST_SEQ: u16 = 1000;
    const FIRST_TS: u32 = 48_000;
    const BODY_LEN: usize = 20;
    const MODE: CryptoMode = CryptoMode::Aes256Gcm;

    fn cipher() -> Cipher {
        MODE.cipher_from_key(&[7u8; 32]).unwrap()
    }

    /// The `n`th audio packet of `ssrc`, transport-encrypted, looking like a DAVE frame if `dave`.
    fn datagram(ssrc: RtpSsrc, n: u16, dave: bool) -> BytesMut {
        let header_len = MutableRtpPacket::minimum_packet_size();
        let mut bytes = BytesMut::zeroed(header_len + BODY_LEN + MODE.payload_suffix_len());

        let mut rtp = MutableRtpPacket::new(&mut bytes[..]).unwrap();
        rtp.set_version(RTP_VERSION);
        rtp.set_payload_type(RTP_PROFILE_TYPE);
        rtp.set_ssrc(ssrc);
        rtp.set_sequence((FIRST_SEQ + n).into());
        rtp.set_timestamp((FIRST_TS + u32::from(n) * MONO_FRAME_SIZE as u32).into());
        if dave {
            rtp.payload_mut()[BODY_LEN - DAVE_MAGIC_MARKER.len()..BODY_LEN]
                .copy_from_slice(&DAVE_MAGIC_MARKER);
        }

        let len = CryptoState::from(MODE).write_packet_nonce(&mut rtp, BODY_LEN);
        cipher().encrypt_pkt_in_place(&mut rtp, len).unwrap();

        bytes
    }

    async fn udp_rx(playout_buffer_length: u8) -> (UdpRx, Interconnect, Receiver<EventMessage>) {
        let (core, _) = flume::unbounded();
        let (events, events_rx) = flume::unbounded();
        let (mixer, _) = flume::unbounded();
        let (_, rx) = flume::unbounded();

        let state = UdpRx {
            cipher: cipher(),
            crypto_mode: MODE,
            decoder_map: HashMap::new(),
            config: Config::default()
                .decode_mode(DecodeMode::Decrypt)
                .playout_buffer_length(NonZeroU8::new(playout_buffer_length).unwrap()),
            rx,
            ssrc_signalling: Arc::default(),
            udp_socket: UdpSocket::bind("127.0.0.1:0").await.unwrap(),
            dave_session: Arc::default(),
            dave_protocol_version: Arc::new(AtomicU16::new(davey::DAVE_PROTOCOL_VERSION)),
            held_frames: HashMap::new(),
        };

        (
            state,
            Interconnect {
                core,
                events,
                mixer,
            },
            events_rx,
        )
    }

    /// Runs the receive loop: `SPEAKER`'s first frame arrives before they are known, and their
    /// following ones just after. Returns the order in which their packets are played out.
    async fn playout_around_speaking(playout_buffer_length: u8, following_dave: bool) -> Vec<u16> {
        let (mut state, mut interconnect, events) = udp_rx(playout_buffer_length).await;
        // Keep the config channel open: the loop ends when it closes.
        let (_config_tx, config_rx) = flume::unbounded();
        state.rx = config_rx;

        let signalling = state.ssrc_signalling.clone();
        let dave_version = state.dave_protocol_version.clone();
        let to = state.udp_socket.local_addr().unwrap();
        let sender = UdpSocket::bind("127.0.0.1:0").await.unwrap();

        let task = tokio::spawn(async move { state.run(&mut interconnect).await });

        sender
            .send_to(&datagram(SPEAKER, 0, true), to)
            .await
            .unwrap();

        // Once another speaker's packet is seen, the first frame has been received and held.
        sender
            .send_to(&datagram(OTHER_SPEAKER, 0, false), to)
            .await
            .unwrap();
        loop {
            if let EventMessage::FireCoreEvent(CoreContext::RtpPacket(_)) =
                events.recv_async().await.unwrap()
            {
                break;
            }
        }

        // There is no DAVE group here to decrypt with: turning DAVE off lets released frames
        // through as they are, so that only their order is tested.
        dave_version.store(0, Ordering::Relaxed);
        signalling.ssrc_user_map.insert(SPEAKER, UserId(1));

        let total = u16::from(playout_buffer_length) + 1;
        for n in 1..total {
            sender
                .send_to(&datagram(SPEAKER, n, following_dave), to)
                .await
                .unwrap();
        }

        let mut played = vec![];
        let collect = async {
            while played.last() != Some(&(FIRST_SEQ + total - 1)) {
                if let EventMessage::FireCoreEvent(CoreContext::VoiceTick(tick)) =
                    events.recv_async().await.unwrap()
                {
                    let packet = tick.speaking.get(&SPEAKER).and_then(|v| v.packet.as_ref());
                    played.extend(packet.map(|p| p.rtp().get_sequence().0 .0));
                }
            }
        };
        // Too few packets to fill the buffer also ends the wait.
        drop(tokio::time::timeout(Duration::from_secs(2), collect).await);
        task.abort();

        played
    }

    #[tokio::test]
    async fn held_frames_play_before_those_following_speaking() {
        for playout_buffer_length in [1, 5] {
            for following_dave in [true, false] {
                let expected: Vec<u16> = (0..=u16::from(playout_buffer_length))
                    .map(|n| FIRST_SEQ + n)
                    .collect();

                assert_eq!(
                    playout_around_speaking(playout_buffer_length, following_dave).await,
                    expected,
                    "playout buffer of {playout_buffer_length}, following_dave: {following_dave}",
                );
            }
        }
    }

    #[tokio::test]
    async fn frames_queue_behind_those_held_for_their_ssrc() {
        let (mut state, interconnect, _events) = udp_rx(1).await;

        // `Speaking` lands after the loop last looked for frames to release, but before the
        // second frame is processed: that one must not overtake the first.
        state
            .process_udp_message(&interconnect, datagram(SPEAKER, 0, true))
            .await;
        state
            .ssrc_signalling
            .ssrc_user_map
            .insert(SPEAKER, UserId(1));
        state
            .process_udp_message(&interconnect, datagram(SPEAKER, 1, true))
            .await;

        let held: Vec<u16> = state.held_frames[&SPEAKER]
            .iter()
            .map(|(_, frame)| RtpPacket::new(frame).unwrap().get_sequence().0 .0)
            .collect();
        assert_eq!(held, [FIRST_SEQ, FIRST_SEQ + 1]);
    }

    #[tokio::test]
    async fn frames_held_for_too_long_are_not_released() {
        let (mut state, interconnect, _events) = udp_rx(1).await;

        state
            .process_udp_message(&interconnect, datagram(SPEAKER, 0, true))
            .await;
        state.held_frames.get_mut(&SPEAKER).unwrap()[0].0 -= HELD_FOR;

        state.dave_protocol_version.store(0, Ordering::Relaxed);
        state
            .ssrc_signalling
            .ssrc_user_map
            .insert(SPEAKER, UserId(1));
        state.release_held_frames(&interconnect).await;

        assert!(state.held_frames.is_empty());
        assert!(state.decoder_map.is_empty());
    }
}
