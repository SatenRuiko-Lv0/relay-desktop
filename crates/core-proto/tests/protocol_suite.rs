use core_proto::*;

fn sample_relay_cfg(allow_insecure_local: bool, wss_url: &str) -> RelayEndpointConfig {
    RelayEndpointConfig {
        wss_url: wss_url.to_owned(),
        quic_addr: Some("127.0.0.1:9444".to_owned()),
        relay_token: "tok_0123456789abcdef".to_owned(),
        tls_sha256: Some([0xAB; 32]),
        allow_insecure_local,
        noise_pub: None,
    }
}

fn sample_caps() -> ClientCapabilities {
    ClientCapabilities {
        supported_codecs: vec![VideoCodec::H264, VideoCodec::Hevc],
        screen_width: 2560,
        screen_height: 1440,
        refresh_hz: 120,
        dpi: 480,
    }
}

#[test]
fn relay_register_roundtrip_and_prefix_vs_exact() {
    let pkt = RelayRegisterPacket {
        role: Role::Client,
        channel: Channel::Control,
        payload: RelayRegisterPayload {
            room_id: "0123456789abcdef0123456789abcdef".to_owned(),
            relay_token: "secret-token-xyz".to_owned(),
            conn_id: 0x1122_3344_5566_7788,
        },
    };
    let encoded = pkt.encode().expect("encode relay register");
    assert_eq!(&encoded[0..2], b"RP");
    assert_eq!(encoded[2], 0x01);
    assert_eq!(encoded[3], 0x01);
    assert_eq!(encoded[4], 0x00);
    let declared_len = u16::from_be_bytes([encoded[5], encoded[6]]) as usize;
    assert_eq!(encoded.len(), 7 + declared_len);

    assert_eq!(RelayRegisterPacket::decode(&encoded).unwrap(), pkt);

    let mut stream = encoded.clone();
    stream.extend_from_slice(b"extra");
    assert_eq!(
        RelayRegisterPacket::decode(&stream),
        Err(ProtoError::TrailingBytes)
    );
    let (decoded_prefix, consumed) = RelayRegisterPacket::decode_prefix(&stream).unwrap();
    assert_eq!(decoded_prefix, pkt);
    assert_eq!(consumed, encoded.len());
}

#[test]
fn relay_register_rejects_malformed_inputs() {
    assert!(matches!(
        RelayRegisterPacket::decode(&[b'R', b'P', 1, 0, 0, 0]),
        Err(ProtoError::Truncated { .. })
    ));

    let pkt = RelayRegisterPacket {
        role: Role::Host,
        channel: Channel::Media,
        payload: RelayRegisterPayload {
            room_id: "room1".to_owned(),
            relay_token: String::new(),
            conn_id: 42,
        },
    };
    let valid = pkt.encode().unwrap();

    let mut bad_magic = valid.clone();
    bad_magic[0] = b'X';
    assert_eq!(
        RelayRegisterPacket::decode(&bad_magic),
        Err(ProtoError::InvalidMagic)
    );

    let mut bad_ver = valid.clone();
    bad_ver[2] = 0x02;
    assert_eq!(
        RelayRegisterPacket::decode(&bad_ver),
        Err(ProtoError::UnsupportedVersion(0x02))
    );

    let mut bad_role = valid.clone();
    bad_role[3] = 0x02;
    assert_eq!(
        RelayRegisterPacket::decode(&bad_role),
        Err(ProtoError::InvalidRole(0x02))
    );

    let mut bad_chan = valid.clone();
    bad_chan[4] = 0x02;
    assert_eq!(
        RelayRegisterPacket::decode(&bad_chan),
        Err(ProtoError::InvalidChannel(0x02))
    );

    let mut oversized_hdr = [b'R', b'P', 1, 0, 0, 0, 0];
    oversized_hdr[5..7].copy_from_slice(&4097u16.to_be_bytes());
    assert!(matches!(
        RelayRegisterPacket::decode(&oversized_hdr),
        Err(ProtoError::OversizedPayload { len: 4097, .. })
    ));

    let mut truncated_body = valid.clone();
    truncated_body.pop();
    assert!(matches!(
        RelayRegisterPacket::decode(&truncated_body),
        Err(ProtoError::Truncated { .. })
    ));

    // Trailing garbage inside declared PayloadLen must be rejected
    let mut inner_trailing = valid.clone();
    let new_len = (inner_trailing.len() - 7 + 1) as u16;
    inner_trailing[5..7].copy_from_slice(&new_len.to_be_bytes());
    inner_trailing.push(0xAA);
    assert!(matches!(
        RelayRegisterPacket::decode(&inner_trailing),
        Err(ProtoError::InvalidPayload(_))
    ));

    // Bounds validation on room_id and relay_token
    let empty_room = RelayRegisterPacket {
        role: Role::Host,
        channel: Channel::Control,
        payload: RelayRegisterPayload {
            room_id: String::new(),
            relay_token: "tok".to_owned(),
            conn_id: 1,
        },
    };
    assert!(matches!(empty_room.encode(), Err(ProtoError::InvalidPayload(_))));

    let long_token = RelayRegisterPacket {
        role: Role::Host,
        channel: Channel::Control,
        payload: RelayRegisterPayload {
            room_id: "room".to_owned(),
            relay_token: "a".repeat(MAX_RELAY_TOKEN_LEN + 1),
            conn_id: 1,
        },
    };
    assert!(matches!(long_token.encode(), Err(ProtoError::InvalidPayload(_))));
}

#[test]
fn relay_reply_roundtrip_and_errors() {
    let statuses = [
        RelayStatus::RegisteredWaiting,
        RelayStatus::PeerPaired,
        RelayStatus::AuthRejected,
        RelayStatus::MediaBound,
        RelayStatus::PeerDisconnected,
        RelayStatus::ReplacedByNewSession,
    ];
    for status in statuses {
        let reply = RelayReply {
            status,
            reason: format!("status={status:?}"),
        };
        let encoded = reply.encode().unwrap();
        assert_eq!(&encoded[0..2], b"RR");
        assert_eq!(encoded[2], 0x01);
        assert_eq!(encoded[3], status as u8);
        assert_eq!(RelayReply::decode(&encoded).unwrap(), reply);

        let mut with_extra = encoded.clone();
        with_extra.push(0x99);
        assert_eq!(RelayReply::decode(&with_extra), Err(ProtoError::TrailingBytes));
        let (pref, n) = RelayReply::decode_prefix(&with_extra).unwrap();
        assert_eq!(pref, reply);
        assert_eq!(n, encoded.len());
    }

    assert_eq!(
        RelayReply::decode(&[b'R', b'R', 1, 0x06, 0, 0]),
        Err(ProtoError::InvalidRelayStatus(0x06))
    );
    assert_eq!(
        RelayReply::decode(&[b'R', b'R', 1, 0x00, 0, 2, 0xFF, 0xFE]),
        Err(ProtoError::InvalidUtf8)
    );
}

#[test]
fn all_frame_types_roundtrip_and_header_layout() {
    let payloads = vec![
        FramePayload::VideoConfig(VideoConfig {
            codec: VideoCodec::H264,
            width: 1920,
            height: 1080,
            fps: 60,
            extradata: vec![0, 0, 0, 1, 0x67, 0x42],
            is_dual_atlas: false,
        }),
        FramePayload::VideoFrame(VideoFrame {
            is_idr: true,
            data: vec![0, 0, 0, 1, 0x65, 0x88, 0x84],
        }),
        FramePayload::VideoFrame(VideoFrame {
            is_idr: false,
            data: vec![0, 0, 0, 1, 0x41, 0x9A],
        }),
        FramePayload::AudioConfig(AudioConfig {
            codec: AudioCodec::Opus,
            sample_rate: 48_000,
            channels: 2,
        }),
        FramePayload::AudioFrame(AudioFrame {
            data: vec![0xFC, 0x01, 0x02, 0x03],
        }),
        FramePayload::AuthHello(AuthHello {
            client_device_id: "0123456789abcdef".to_owned(),
            client_id_pub: [1u8; 32],
            e_c_pub: [2u8; 32],
            nonce_c: [3u8; 32],
            capabilities: sample_caps(),
            sig_c: [4u8; 64],
            is_preview: false,
            supports_aes256gcm: false,
        }),
        FramePayload::AuthChallenge(AuthChallenge {
            e_h_pub: [5u8; 32],
            nonce_h: [6u8; 32],
            host_id_pub: [7u8; 32],
            mac_h: [8u8; 32],
            sig_h: [18u8; 64],
            use_aes256gcm: false,
        }),
        FramePayload::AuthConfirm(AuthConfirm { mac_c: [9u8; 32] }),
        FramePayload::AuthReject(AuthReject {
            code: AuthRejectCode::DeviceRevoked,
            reason: "revoked by host".to_owned(),
        }),
        FramePayload::PairRequest(PairRequest {
            client_device_id: "0123456789abcdef".to_owned(),
            client_id_pub: [10u8; 32],
            device_name: "Pixel 9 Pro".to_owned(),
            e_c_pub: [11u8; 32],
            nonce_c: [12u8; 32],
            proof_c: [13u8; 32],
            sig_c: [19u8; 64],
        }),
        FramePayload::PairResponse(PairResponse {
            accepted: true,
            host_id_pub: [14u8; 32],
            e_h_pub: [15u8; 32],
            nonce_h: [16u8; 32],
            proof_h: [17u8; 32],
            sig_h: [20u8; 64],
            reject_reason: None,
        }),
        FramePayload::PingPong(PingPong {
            is_pong: false,
            timestamp_us: 123_456_789,
        }),
        FramePayload::PingPong(PingPong {
            is_pong: true,
            timestamp_us: 987_654_321,
        }),
        FramePayload::MediaAck(MediaAck {
            last_decoded_seq: 42,
            decode_ms: 4,
            recv_queue_depth: 1,
        }),
        FramePayload::RequestIdr(RequestIdr {
            reason: IdrReason::PacketLoss,
        }),
        FramePayload::LanCandidates(LanCandidates {
            addrs: vec!["192.168.1.10:50000".to_owned(), "10.0.0.5:50000".to_owned()],
            probe_token: [0x55; 16],
        }),
        FramePayload::LanProbe(LanProbe {
            probe_nonce: 777,
            probe_token: [0x55; 16],
        }),
        FramePayload::LanProbeAck(LanProbeAck {
            probe_nonce: 777,
            probe_token: [0x55; 16],
        }),
        FramePayload::MouseMoveRel(MouseMoveRel { dx: -120, dy: 450 }),
        FramePayload::MouseMoveAbs(MouseMoveAbs { x: 32768, y: 65535 }),
        FramePayload::MouseButton(MouseButtonEvent {
            button: MouseButton::X1,
            pressed: true,
        }),
        FramePayload::MouseWheel(MouseWheel { dx: -15, dy: 120 }),
        FramePayload::TouchEvent(TouchEvent {
            points: vec![
                TouchPoint {
                    id: 1,
                    phase: TouchPhase::Down,
                    x: 1000,
                    y: 2000,
                },
                TouchPoint {
                    id: 2,
                    phase: TouchPhase::Move,
                    x: 3000,
                    y: 4000,
                },
            ],
        }),
        FramePayload::KeyEvent(KeyEvent {
            scancode: 0xE048,
            vk: 0x26,
            pressed: true,
            modifiers: 0b0000_0011,
        }),
        FramePayload::UnicodeText(UnicodeText {
            text: "你好世界🚀".to_owned(),
        }),
        FramePayload::CursorState(CursorState {
            visible: true,
            x: 500,
            y: 600,
            cursor_hash: 0xDEAD_BEEF_CAFE_BABE,
        }),
        FramePayload::CursorImage(CursorImage {
            cursor_hash: 0x1234_5678,
            width: 2,
            height: 2,
            hotspot_x: 1,
            hotspot_y: 0,
            rgba: vec![255; 2 * 2 * 4],
        }),
        FramePayload::ClipboardSync(ClipboardSync {
            seq_hash: 99,
            text: "clipboard hello".to_owned(),
        }),
        FramePayload::DisplayConfig(DisplayConfig {
            target_width: 2560,
            target_height: 1440,
            fps: 120,
            privacy_screen: true,
            virtual_display: true,
        }),
        FramePayload::QualityConfig(QualityConfig {
            max_bitrate_kbps: 25_000,
            min_bitrate_kbps: 1_500,
            prefer_codec: VideoCodec::Hevc,
        }),
    ];

    for (idx, payload) in payloads.into_iter().enumerate() {
        let frame = Frame::new(idx as u32 + 1, 1_000_000 + idx as u64, payload).unwrap();
        let bytes = frame.encode_plaintext().unwrap();
        assert!(bytes.len() >= FRAME_HEADER_LEN);
        assert_eq!(bytes[0], frame.header.frame_type as u8);
        assert_eq!(bytes[1], frame.header.flags);
        assert_eq!(&bytes[2..4], &[0, 0]);
        assert_eq!(
            u32::from_be_bytes(bytes[4..8].try_into().unwrap()),
            frame.header.seq_id
        );
        assert_eq!(
            u64::from_be_bytes(bytes[8..16].try_into().unwrap()),
            frame.header.timestamp_us
        );
        assert_eq!(
            u32::from_be_bytes(bytes[16..20].try_into().unwrap()) as usize,
            bytes.len() - FRAME_HEADER_LEN
        );
        let decoded = Frame::decode_plaintext(&bytes).unwrap();
        assert_eq!(decoded, frame);
    }
}

#[test]
fn frame_payload_bounds_and_overflow_checks() {
    // VIDEO_CONFIG bounds
    assert!(VideoConfig {
        codec: VideoCodec::H264,
        width: 0,
        height: 1080,
        fps: 60,
        extradata: vec![],
        is_dual_atlas: false,
    }
    .validate()
    .is_err());
    assert!(VideoConfig {
        codec: VideoCodec::H264,
        width: 16385,
        height: 1080,
        fps: 60,
        extradata: vec![],
        is_dual_atlas: false,
    }
    .validate()
    .is_err());
    assert!(VideoConfig {
        codec: VideoCodec::H264,
        width: 1920,
        height: 1080,
        fps: 241,
        extradata: vec![],
        is_dual_atlas: false,
    }
    .validate()
    .is_err());

    // VIDEO_FRAME empty
    assert!(VideoFrame {
        is_idr: false,
        data: vec![]
    }
    .validate()
    .is_err());

    // AUDIO_CONFIG bounds
    assert!(AudioConfig {
        codec: AudioCodec::Opus,
        sample_rate: 7999,
        channels: 2
    }
    .validate()
    .is_err());
    assert!(AudioConfig {
        codec: AudioCodec::Opus,
        sample_rate: 48_000,
        channels: 9
    }
    .validate()
    .is_err());

    // TOUCH_EVENT bounds (0 and 11 rejected, 10 accepted)
    assert!(TouchEvent { points: vec![] }.validate().is_err());
    let pts11 = (0..11)
        .map(|id| TouchPoint {
            id,
            phase: TouchPhase::Move,
            x: 100,
            y: 100,
        })
        .collect::<Vec<_>>();
    assert!(TouchEvent { points: pts11 }.validate().is_err());
    let pts10 = (0..10)
        .map(|id| TouchPoint {
            id,
            phase: TouchPhase::Move,
            x: 100,
            y: 100,
        })
        .collect::<Vec<_>>();
    assert!(TouchEvent { points: pts10 }.validate().is_ok());

    // CURSOR_IMAGE overflow & bounds
    assert!(CursorImage {
        cursor_hash: 1,
        width: 65535,
        height: 65535,
        hotspot_x: 0,
        hotspot_y: 0,
        rgba: vec![0; 4],
    }
    .validate()
    .is_err());
    assert!(CursorImage {
        cursor_hash: 1,
        width: 32,
        height: 32,
        hotspot_x: 32,
        hotspot_y: 0,
        rgba: vec![0; 32 * 32 * 4],
    }
    .validate()
    .is_err());
    assert!(CursorImage {
        cursor_hash: 1,
        width: 512,
        height: 512,
        hotspot_x: 511,
        hotspot_y: 511,
        rgba: vec![0; 512 * 512 * 4],
    }
    .validate()
    .is_ok());
    assert!(CursorImage {
        cursor_hash: 1,
        width: 513,
        height: 1,
        hotspot_x: 0,
        hotspot_y: 0,
        rgba: vec![0; 513 * 4],
    }
    .validate()
    .is_err());

    // DISPLAY_CONFIG bounds
    assert!(DisplayConfig {
        target_width: 0,
        target_height: 1080,
        fps: 60,
        privacy_screen: false,
        virtual_display: false,
    }
    .validate()
    .is_err());
    assert!(DisplayConfig {
        target_width: 0,
        target_height: 0,
        fps: 0,
        privacy_screen: true,
        virtual_display: false,
    }
    .validate()
    .is_ok());

    // QUALITY_CONFIG bounds
    assert!(QualityConfig {
        min_bitrate_kbps: 99,
        max_bitrate_kbps: 1000,
        prefer_codec: VideoCodec::H264,
    }
    .validate()
    .is_err());
    assert!(QualityConfig {
        min_bitrate_kbps: 5000,
        max_bitrate_kbps: 4000,
        prefer_codec: VideoCodec::H264,
    }
    .validate()
    .is_err());

    // Inner 20B length mismatch
    let ping = Frame::new(
        1,
        2,
        FramePayload::PingPong(PingPong {
            is_pong: false,
            timestamp_us: 99,
        }),
    )
    .unwrap();
    let mut raw = ping.encode_plaintext().unwrap();
    raw.push(0x00);
    assert!(matches!(
        Frame::decode_plaintext(&raw),
        Err(ProtoError::PayloadLengthMismatch { .. })
    ));

    // Unknown frame type
    let mut bad_ft = ping.encode_plaintext().unwrap();
    bad_ft[0] = 0xFE;
    assert_eq!(
        Frame::decode_plaintext(&bad_ft),
        Err(ProtoError::InvalidFrameType(0xFE))
    );
}

#[test]
fn mode_a_cleartext_whitelist_and_context_rules() {
    let auth_confirm = Frame::new(1, 0, FramePayload::AuthConfirm(AuthConfirm { mac_c: [1; 32] })).unwrap();
    let rec = encode_cleartext(&auth_confirm).unwrap();
    assert_eq!(rec[0], 0x00);
    assert_eq!(decode_cleartext(&rec).unwrap(), auth_confirm);
    assert_eq!(
        decode_cleartext_for(&rec, Channel::Control, false, false).unwrap(),
        auth_confirm
    );
    assert_eq!(
        decode_cleartext_for(&rec, Channel::Media, false, false),
        Err(ProtoError::CleartextForbiddenOnChannel)
    );
    assert!(matches!(
        decode_cleartext_for(&rec, Channel::Control, false, true),
        Err(ProtoError::CleartextFrameForbidden(0x0A))
    ));
    assert!(matches!(
        decode_cleartext_for(&rec, Channel::Control, true, false),
        Err(ProtoError::CleartextFrameForbidden(0x0A))
    ));

    let probe = Frame::new(
        1,
        0,
        FramePayload::LanProbe(LanProbe {
            probe_nonce: 42,
            probe_token: [9; 16],
        }),
    )
    .unwrap();
    let probe_rec = encode_cleartext(&probe).unwrap();
    assert_eq!(
        decode_cleartext_for(&probe_rec, Channel::Control, true, true).unwrap(),
        probe
    );
    assert!(matches!(
        decode_cleartext_for(&probe_rec, Channel::Control, false, false),
        Err(ProtoError::CleartextFrameForbidden(0x14))
    ));

    // Mode A must reject non-whitelisted frame types even if manually crafted
    for forbidden_frame in [
        Frame::new(
            1,
            0,
            FramePayload::VideoFrame(VideoFrame {
                is_idr: true,
                data: vec![1, 2, 3],
            }),
        )
        .unwrap(),
        Frame::new(
            2,
            0,
            FramePayload::MouseMoveAbs(MouseMoveAbs { x: 10, y: 20 }),
        )
        .unwrap(),
        Frame::new(
            3,
            0,
            FramePayload::PingPong(PingPong {
                is_pong: false,
                timestamp_us: 100,
            }),
        )
        .unwrap(),
    ] {
        assert!(matches!(
            encode_cleartext(&forbidden_frame),
            Err(ProtoError::CleartextFrameForbidden(_))
        ));
        let mut forged = vec![0x00u8];
        forged.extend_from_slice(&forbidden_frame.encode_plaintext().unwrap());
        assert!(matches!(
            decode_cleartext(&forged),
            Err(ProtoError::CleartextFrameForbidden(_))
        ));
    }
}

#[test]
fn mode_b_aead_replay_anti_poisoning_aad_and_nonce_overflow() {
    let key = [0x42u8; 32];
    let mut tx_nonce = NonceCounter::new();
    let mut rx_guard = ReplayGuard::new();

    let frame0 = Frame::new(
        10,
        555,
        FramePayload::MouseMoveRel(MouseMoveRel { dx: 12, dy: -34 }),
    )
    .unwrap();
    let rec0 = encrypt_record(
        &key,
        Channel::Control,
        Direction::ClientToHost,
        &mut tx_nonce,
        &frame0,
    )
    .unwrap();
    assert_eq!(rec0[0], 0x01);
    assert_eq!(&rec0[1..9], &0u64.to_be_bytes());
    assert!(rec0.len() >= AEAD_MIN_RECORD_LEN);

    let dec0 = decrypt_record(
        &key,
        Channel::Control,
        Direction::ClientToHost,
        &mut rx_guard,
        &rec0,
    )
    .unwrap();
    assert_eq!(dec0, frame0);
    assert_eq!(rx_guard.last_seen_nonce(), Some(0));

    // Replay nonce 0 -> rejected
    assert_eq!(
        decrypt_record(
            &key,
            Channel::Control,
            Direction::ClientToHost,
            &mut rx_guard,
            &rec0,
        ),
        Err(ProtoError::ReplayNonce { nonce: 0, last: 0 })
    );

    // Prepare valid nonce 1
    let frame1 = Frame::new(
        11,
        556,
        FramePayload::PingPong(PingPong {
            is_pong: true,
            timestamp_us: 556,
        }),
    )
    .unwrap();
    let rec1 = encrypt_record(
        &key,
        Channel::Control,
        Direction::ClientToHost,
        &mut tx_nonce,
        &frame1,
    )
    .unwrap();

    // Attacker sends forged packet with nonce = 99999 and invalid tag -> MUST NOT poison rx_guard
    let mut forged = rec1.clone();
    forged[1..9].copy_from_slice(&99_999u64.to_be_bytes());
    assert_eq!(
        decrypt_record(
            &key,
            Channel::Control,
            Direction::ClientToHost,
            &mut rx_guard,
            &forged,
        ),
        Err(ProtoError::AeadError)
    );
    assert_eq!(rx_guard.last_seen_nonce(), Some(0));

    // Valid nonce 1 must still succeed
    let dec1 = decrypt_record(
        &key,
        Channel::Control,
        Direction::ClientToHost,
        &mut rx_guard,
        &rec1,
    )
    .unwrap();
    assert_eq!(dec1, frame1);
    assert_eq!(rx_guard.last_seen_nonce(), Some(1));

    // Authenticated unknown FrameType (0x7E) MUST advance rx_guard so immediate replay fails,
    // whereas tampered/unauthenticated 0x7E ciphertext MUST NOT advance rx_guard.
    let mut unk_plain = [0u8; FRAME_HEADER_LEN + 2];
    unk_plain[0] = 0x7E;
    unk_plain[4..8].copy_from_slice(&12u32.to_be_bytes());
    unk_plain[16..20].copy_from_slice(&2u32.to_be_bytes());
    unk_plain[FRAME_HEADER_LEN..].copy_from_slice(&[0xCA, 0xFE]);
    let unk_rec = encrypt_record_with_nonce(
        &key,
        Channel::Control,
        Direction::ClientToHost,
        2,
        &unk_plain,
    )
    .unwrap();
    let mut tampered_unk = encrypt_record_with_nonce(
        &key,
        Channel::Control,
        Direction::ClientToHost,
        99,
        &unk_plain,
    )
    .unwrap();
    let last_idx = tampered_unk.len() - 1;
    tampered_unk[last_idx] ^= 0x01;
    assert_eq!(
        decrypt_record(
            &key,
            Channel::Control,
            Direction::ClientToHost,
            &mut rx_guard,
            &tampered_unk,
        ),
        Err(ProtoError::AeadError)
    );
    assert_eq!(rx_guard.last_seen_nonce(), Some(1));

    assert_eq!(
        decrypt_record(
            &key,
            Channel::Control,
            Direction::ClientToHost,
            &mut rx_guard,
            &unk_rec,
        ),
        Err(ProtoError::InvalidFrameType(0x7E))
    );
    assert_eq!(rx_guard.last_seen_nonce(), Some(2));
    assert_eq!(
        decrypt_record(
            &key,
            Channel::Control,
            Direction::ClientToHost,
            &mut rx_guard,
            &unk_rec,
        ),
        Err(ProtoError::ReplayNonce { nonce: 2, last: 2 })
    );

    // AAD binding: wrong channel or direction fails AEAD
    let mut other_guard = ReplayGuard::new();
    assert_eq!(
        decrypt_record(
            &key,
            Channel::Media,
            Direction::ClientToHost,
            &mut other_guard,
            &rec1,
        ),
        Err(ProtoError::AeadError)
    );
    assert_eq!(
        decrypt_record(
            &key,
            Channel::Control,
            Direction::HostToClient,
            &mut other_guard,
            &rec1,
        ),
        Err(ProtoError::AeadError)
    );

    // Nonce overflow never wraps u64::MAX
    let mut edge = NonceCounter::starting_at(u64::MAX);
    assert_eq!(edge.next_nonce().unwrap(), u64::MAX);
    assert_eq!(edge.next_nonce(), Err(ProtoError::NonceOverflow));

    // QUIC length-prefix helper
    let quic_wire = encode_quic_record(&rec1).unwrap();
    let (slice, consumed) = decode_quic_record_prefix(&quic_wire).unwrap();
    assert_eq!(slice, rec1.as_slice());
    assert_eq!(consumed, quic_wire.len());
}

#[test]
fn uri_codecs_validate_schemes_and_bundles() {
    let cfg = sample_relay_cfg(false, "wss://relay.example.com:443/v1/connect");
    let uri = cfg.to_uri().unwrap();
    assert!(uri.starts_with(RELAY_CONFIG_URI_PREFIX));
    assert_eq!(RelayEndpointConfig::from_uri(&uri).unwrap(), cfg);

    // ws:// rejected when allow_insecure_local == false, allowed when true
    let bad_ws = sample_relay_cfg(false, "ws://127.0.0.1:9443/v1/connect");
    assert!(matches!(bad_ws.to_uri(), Err(ProtoError::InvalidUri(_))));

    let ok_ws = sample_relay_cfg(true, "ws://127.0.0.1:9443/v1/connect");
    let ok_ws_uri = ok_ws.to_uri().unwrap();
    assert_eq!(RelayEndpointConfig::from_uri(&ok_ws_uri).unwrap(), ok_ws);

    // Pairing bundle URI
    let host_id = IdentityKeypair::generate();
    let bundle = PairingBundle {
        room_id: "0123456789abcdef0123456789abcdef".to_owned(),
        pairing_code: "AB12CD34".to_owned(),
        host_id_pub: host_id.public_bytes(),
        relay_config: cfg,
    };
    let pair_uri = bundle.to_uri().unwrap();
    assert!(pair_uri.starts_with(PAIRING_BUNDLE_URI_PREFIX));
    assert_eq!(PairingBundle::from_uri(&pair_uri).unwrap(), bundle);

    let mut bad_bundle = bundle.clone();
    bad_bundle.pairing_code = "abc".to_owned();
    assert!(bad_bundle.to_uri().is_err());
}

#[test]
fn pairing_e2ee_handshake_revocation_and_reconnect_key_uniqueness() {
    let host_id = IdentityKeypair::generate();
    let client_id = IdentityKeypair::generate();
    let room_id = "0123456789abcdef0123456789abcdef".to_owned();
    let mut trust_store = TrustStore::new();

    // 1. Pairing
    let mut session = PairingSession::new_random(room_id.clone(), 1_000).unwrap();
    assert_eq!(session.pairing_code.len(), 8);
    assert!(session.is_active(1_000));

    let (client_pair, pair_req) = ClientPairingHandshake::start(
        &client_id,
        room_id.clone(),
        "Android Pixel 9".to_owned(),
        &session.pairing_code,
        Some(host_id.public_bytes()),
    )
    .unwrap();

    let pair_resp = session.handle_request(&host_id, &pair_req, 2_000, 1_700_000_000, &mut trust_store);
    assert!(pair_resp.accepted);
    assert!(session.consumed);
    assert!(!session.is_active(2_001));

    let client_trust_secret = client_pair.finish(&pair_resp).unwrap();
    let stored = trust_store
        .lookup_active(&client_id.device_id(), &client_id.public_bytes())
        .unwrap();
    assert_eq!(stored.trust_secret, client_trust_secret);

    // Reuse of consumed session rejected
    let (_cp2, req2) = ClientPairingHandshake::start(
        &client_id,
        room_id.clone(),
        "Android 2".to_owned(),
        &session.pairing_code,
        None,
    )
    .unwrap();
    let resp2 = session.handle_request(&host_id, &req2, 2_500, 1_700_000_001, &mut trust_store);
    assert!(!resp2.accepted);

    // 2. First 2-RTT E2EE Handshake
    let (c_hs1, hello1) = ClientAuthHandshake::start(
        &client_id,
        room_id.clone(),
        sample_caps(),
        Some(host_id.public_bytes()),
    )
    .unwrap();
    let (h_hs1, challenge1) =
        HostAuthHandshake::process_hello(&host_id, &room_id, &trust_store, &hello1).unwrap();
    let (confirm1, c_keys1) = c_hs1
        .process_challenge(&challenge1, &client_trust_secret)
        .unwrap();
    let h_keys1 = h_hs1.process_confirm(&confirm1).unwrap();
    assert_eq!(c_keys1, h_keys1);

    // All 4 directional keys in one session must be distinct
    assert_ne!(c_keys1.k_h2c_ctrl, c_keys1.k_c2h_ctrl);
    assert_ne!(c_keys1.k_h2c_ctrl, c_keys1.k_h2c_media);
    assert_ne!(c_keys1.k_h2c_ctrl, c_keys1.k_c2h_media);
    assert_ne!(c_keys1.k_c2h_ctrl, c_keys1.k_h2c_media);
    assert_ne!(c_keys1.k_c2h_ctrl, c_keys1.k_c2h_media);
    assert_ne!(c_keys1.k_h2c_media, c_keys1.k_c2h_media);

    // Verify encrypted Media frame H -> C with derived keys
    let mut h_media_tx = NonceCounter::new();
    let mut c_media_rx = ReplayGuard::new();
    let vf = Frame::new(
        1,
        10_000,
        FramePayload::VideoFrame(VideoFrame {
            is_idr: true,
            data: vec![0, 0, 0, 1, 0x65, 0x01, 0x02],
        }),
    )
    .unwrap();
    let enc = encrypt_record(
        h_keys1.key_for(Channel::Media, Direction::HostToClient),
        Channel::Media,
        Direction::HostToClient,
        &mut h_media_tx,
        &vf,
    )
    .unwrap();
    let dec = decrypt_record(
        c_keys1.key_for(Channel::Media, Direction::HostToClient),
        Channel::Media,
        Direction::HostToClient,
        &mut c_media_rx,
        &enc,
    )
    .unwrap();
    assert_eq!(dec, vf);

    // 3. Second reconnect derives completely fresh session keys
    let (c_hs2, hello2) = ClientAuthHandshake::start(
        &client_id,
        room_id.clone(),
        sample_caps(),
        Some(host_id.public_bytes()),
    )
    .unwrap();
    let (h_hs2, challenge2) =
        HostAuthHandshake::process_hello(&host_id, &room_id, &trust_store, &hello2).unwrap();
    let (confirm2, c_keys2) = c_hs2
        .process_challenge(&challenge2, &client_trust_secret)
        .unwrap();
    let h_keys2 = h_hs2.process_confirm(&confirm2).unwrap();
    assert_eq!(c_keys2, h_keys2);
    assert_ne!(c_keys1.k_h2c_ctrl, c_keys2.k_h2c_ctrl);
    assert_ne!(c_keys1.k_c2h_ctrl, c_keys2.k_c2h_ctrl);
    assert_ne!(c_keys1.k_h2c_media, c_keys2.k_h2c_media);
    assert_ne!(c_keys1.k_c2h_media, c_keys2.k_c2h_media);

    // 4. Tampered AuthHello signature rejected
    let mut bad_hello = hello2.clone();
    bad_hello.sig_c[0] ^= 0xFF;
    let err = HostAuthHandshake::process_hello(&host_id, &room_id, &trust_store, &bad_hello)
        .err()
        .unwrap();
    assert_eq!(err.code, AuthRejectCode::InvalidSignature);

    // 5. All-zero X25519 key rejected
    let mut zero_hello = hello2.clone();
    zero_hello.e_c_pub = [0u8; 32];
    let sign_msg = [
        b"AUTH_HELLO".as_slice(),
        &zero_hello.e_c_pub,
        &zero_hello.nonce_c,
        room_id.as_bytes(),
    ]
    .concat();
    zero_hello.sig_c = client_id.sign(&sign_msg);
    let err = HostAuthHandshake::process_hello(&host_id, &room_id, &trust_store, &zero_hello)
        .err()
        .unwrap();
    assert_eq!(err.code, AuthRejectCode::ProtocolError);

    // 6. Revocation takes effect immediately
    assert!(trust_store.revoke(&client_id.device_id()));
    let (_c_hs3, hello3) =
        ClientAuthHandshake::start(&client_id, room_id.clone(), sample_caps(), None).unwrap();
    let err = HostAuthHandshake::process_hello(&host_id, &room_id, &trust_store, &hello3)
        .err()
        .unwrap();
    assert_eq!(err.code, AuthRejectCode::DeviceRevoked);

    // 7. Unknown device rejected
    let stranger = IdentityKeypair::generate();
    let (_c_hs4, hello4) =
        ClientAuthHandshake::start(&stranger, room_id.clone(), sample_caps(), None).unwrap();
    let err = HostAuthHandshake::process_hello(&host_id, &room_id, &trust_store, &hello4)
        .err()
        .unwrap();
    assert_eq!(err.code, AuthRejectCode::UnknownDevice);
}

#[test]
fn pairing_brute_force_lockout_and_ttl_expiry() {
    let host_id = IdentityKeypair::generate();
    let client_id = IdentityKeypair::generate();
    let room_id = "room-lockout-test".to_owned();
    let mut trust_store = TrustStore::new();

    // Brute force lockout after 5 wrong codes
    let mut session = PairingSession::new(room_id.clone(), "RIGHT123".to_owned(), 10_000).unwrap();
    for attempt in 0..5 {
        let (_c, req) = ClientPairingHandshake::start(
            &client_id,
            room_id.clone(),
            "Phone".to_owned(),
            "WRONG999",
            None,
        )
        .unwrap();
        let resp = session.handle_request(&host_id, &req, 10_100 + attempt, 100, &mut trust_store);
        assert!(!resp.accepted);
    }
    assert_eq!(session.failed_attempts, 5);
    assert!(!session.is_active(10_200));

    // Even the right code must now be rejected
    let (_c_ok, req_ok) = ClientPairingHandshake::start(
        &client_id,
        room_id.clone(),
        "Phone".to_owned(),
        "RIGHT123",
        None,
    )
    .unwrap();
    let resp_locked = session.handle_request(&host_id, &req_ok, 10_300, 100, &mut trust_store);
    assert!(!resp_locked.accepted);

    // TTL expiry after 300_000 ms
    let mut ttl_session = PairingSession::new(room_id.clone(), "GOODCODE".to_owned(), 5_000).unwrap();
    let (_c_exp, req_exp) = ClientPairingHandshake::start(
        &client_id,
        room_id,
        "Phone".to_owned(),
        "GOODCODE",
        None,
    )
    .unwrap();
    let resp_exp = ttl_session.handle_request(
        &host_id,
        &req_exp,
        5_000 + DEFAULT_PAIRING_TTL_MS + 1,
        100,
        &mut trust_store,
    );
    assert!(!resp_exp.accepted);
}

#[test]
fn flow_controller_deadband_cooldowns_red_drain_and_timeout() {
    assert!(FlowController::new(FlowConfig {
        min_bitrate_kbps: 99,
        ..Default::default()
    })
    .is_err());

    let mut fc = FlowController::new(FlowConfig {
        min_bitrate_kbps: 1_500,
        max_bitrate_kbps: 20_000,
        initial_bitrate_kbps: 10_000,
        yellow_cut_cooldown_ms: 500,
        green_ramp_cooldown_ms: 1_000,
        drain_timeout_ms: 2_000,
    })
    .unwrap();

    // Tick 0 Green baseline (no ramp yet)
    let d0 = fc.on_tick(FlowInput {
        in_flight_frames: 1,
        send_stall_ms: 5,
        rtt_ms: 30,
        now_ms: 0,
    });
    assert_eq!(d0.tier, FlowTier::Green);
    assert_eq!(d0.target_bitrate_kbps, 10_000);
    assert!(!d0.bitrate_changed);

    // Tick at 500ms: Green cooldown not elapsed
    let d1 = fc.on_tick(FlowInput {
        in_flight_frames: 2,
        send_stall_ms: 10,
        rtt_ms: 30,
        now_ms: 500,
    });
    assert_eq!(d1.target_bitrate_kbps, 10_000);

    // Tick at 1000ms: Green ramps +15% (10_000 -> 11_500)
    let d2 = fc.on_tick(FlowInput {
        in_flight_frames: 2,
        send_stall_ms: 10,
        rtt_ms: 30,
        now_ms: 1_000,
    });
    assert_eq!(d2.tier, FlowTier::Green);
    assert_eq!(d2.target_bitrate_kbps, 11_500);
    assert!(d2.bitrate_changed);

    // Hold deadband [20ms, 30ms) with in_flight < 6 preserves tier & bitrate
    let d_hold = fc.on_tick(FlowInput {
        in_flight_frames: 4,
        send_stall_ms: 24,
        rtt_ms: 30,
        now_ms: 2_500,
    });
    assert_eq!(d_hold.tier, FlowTier::Green);
    assert_eq!(d_hold.target_bitrate_kbps, 11_500);
    assert!(!d_hold.bitrate_changed);

    // Yellow entry at in_flight = 6: -25% (11_500 * 75 / 100 = 8_625)
    let d_y1 = fc.on_tick(FlowInput {
        in_flight_frames: 6,
        send_stall_ms: 10,
        rtt_ms: 40,
        now_ms: 3_000,
    });
    assert_eq!(d_y1.tier, FlowTier::Yellow);
    assert_eq!(d_y1.target_bitrate_kbps, 8_625);
    assert!(!d_y1.should_skip_pframe);

    // Yellow within 500ms cooldown does not cut again
    let d_y2 = fc.on_tick(FlowInput {
        in_flight_frames: 7,
        send_stall_ms: 35,
        rtt_ms: 40,
        now_ms: 3_200,
    });
    assert_eq!(d_y2.tier, FlowTier::Yellow);
    assert_eq!(d_y2.target_bitrate_kbps, 8_625);

    // Hold deadband while in Yellow keeps Yellow & 8_625
    let d_y_hold = fc.on_tick(FlowInput {
        in_flight_frames: 3,
        send_stall_ms: 25,
        rtt_ms: 40,
        now_ms: 3_600,
    });
    assert_eq!(d_y_hold.tier, FlowTier::Yellow);
    assert_eq!(d_y_hold.target_bitrate_kbps, 8_625);

    // Red entry at in_flight = 14 (rtt <= 80): proportional -50% cut (8_625 -> 4_312), not cliff to 1_500
    let d_r1 = fc.on_tick(FlowInput {
        in_flight_frames: 14,
        send_stall_ms: 10,
        rtt_ms: 60,
        now_ms: 4_000,
    });
    assert_eq!(d_r1.tier, FlowTier::Red);
    assert_eq!(d_r1.target_bitrate_kbps, 4_312);
    assert!(d_r1.should_skip_pframe);
    assert!(!d_r1.force_idr);

    // Still draining at in_flight = 7
    let d_r2 = fc.on_tick(FlowInput {
        in_flight_frames: 7,
        send_stall_ms: 10,
        rtt_ms: 60,
        now_ms: 4_500,
    });
    assert_eq!(d_r2.tier, FlowTier::Red);
    assert_eq!(d_r2.target_bitrate_kbps, 4_312);
    assert!(d_r2.should_skip_pframe);
    assert!(!d_r2.force_idr);

    // Drained at in_flight = 4 && stall < 120 -> exits to Yellow with force_idr = true
    let d_exit = fc.on_tick(FlowInput {
        in_flight_frames: 4,
        send_stall_ms: 10,
        rtt_ms: 60,
        now_ms: 4_700,
    });
    assert_eq!(d_exit.tier, FlowTier::Yellow);
    assert!(d_exit.force_idr);
    assert!(!d_exit.should_skip_pframe);
    assert_eq!(d_exit.target_bitrate_kbps, 4_312);

    // Red drain timeout (2000ms) forces exit even if in_flight stays 9
    let d_r_again = fc.on_tick(FlowInput {
        in_flight_frames: 0,
        send_stall_ms: 130,
        rtt_ms: 120,
        now_ms: 5_000,
    });
    assert_eq!(d_r_again.tier, FlowTier::Red);
    assert_eq!(d_r_again.target_bitrate_kbps, 2_156);

    let d_timeout = fc.on_tick(FlowInput {
        in_flight_frames: 9,
        send_stall_ms: 25,
        rtt_ms: 120,
        now_ms: 7_000,
    });
    assert_eq!(d_timeout.tier, FlowTier::Yellow);
    assert!(d_timeout.force_idr);
    assert!(!d_timeout.should_skip_pframe);
}


#[test]
fn handshake_mac_tamper_pin_mismatch_and_key_spoof_rejected() {
    let host_id = IdentityKeypair::generate();
    let other_host = IdentityKeypair::generate();
    let client_id = IdentityKeypair::generate();
    let other_client = IdentityKeypair::generate();
    let room_id = "room-mac-tests".to_owned();

    let mut trust_store = TrustStore::new();
    let mut session = PairingSession::new(room_id.clone(), "PAIR1234".to_owned(), 0).unwrap();
    let (cp, req) = ClientPairingHandshake::start(
        &client_id,
        room_id.clone(),
        "Phone".to_owned(),
        "PAIR1234",
        Some(host_id.public_bytes()),
    )
    .unwrap();
    let resp = session.handle_request(&host_id, &req, 10, 10, &mut trust_store);
    assert!(resp.accepted);

    // Tampered PairResponse proof_h rejected by client
    let mut bad_resp = resp.clone();
    bad_resp.proof_h[0] ^= 0x01;
    let (cp_bad, req_bad) = ClientPairingHandshake::start(
        &client_id,
        room_id.clone(),
        "Phone".to_owned(),
        "PAIR1234",
        Some(host_id.public_bytes()),
    )
    .unwrap();
    let mut s2 = PairingSession::new(room_id.clone(), "PAIR1234".to_owned(), 0).unwrap();
    let r2 = s2.handle_request(&host_id, &req_bad, 10, 10, &mut TrustStore::new());
    let mut r2_tampered = r2.clone();
    r2_tampered.proof_h[5] ^= 0xAA;
    assert!(matches!(
        cp_bad.finish(&r2_tampered),
        Err(ProtoError::PairingError(_))
    ));

    // Pinned host mismatch in pairing rejected
    let (cp_pin, _req_pin) = ClientPairingHandshake::start(
        &client_id,
        room_id.clone(),
        "Phone".to_owned(),
        "PAIR1234",
        Some(other_host.public_bytes()),
    )
    .unwrap();
    assert!(matches!(cp_pin.finish(&r2), Err(ProtoError::PairingError(_))));

    let trust_secret = cp.finish(&resp).unwrap();

    // Tampered AuthChallenge mac_h rejected by client
    let (c_hs, hello) = ClientAuthHandshake::start(
        &client_id,
        room_id.clone(),
        sample_caps(),
        Some(host_id.public_bytes()),
    )
    .unwrap();
    let (_h_hs, mut challenge) =
        HostAuthHandshake::process_hello(&host_id, &room_id, &trust_store, &hello).unwrap();
    challenge.mac_h[0] ^= 0xFF;
    assert_eq!(
        c_hs.process_challenge(&challenge, &trust_secret).err(),
        Some(ProtoError::InvalidMac)
    );

    // Pinned host mismatch in AuthChallenge rejected by client
    let (c_hs_pin, hello_pin) = ClientAuthHandshake::start(
        &client_id,
        room_id.clone(),
        sample_caps(),
        Some(other_host.public_bytes()),
    )
    .unwrap();
    let (_h_hs_pin, challenge_pin) =
        HostAuthHandshake::process_hello(&host_id, &room_id, &trust_store, &hello_pin).unwrap();
    assert!(matches!(
        c_hs_pin.process_challenge(&challenge_pin, &trust_secret),
        Err(ProtoError::AuthRejected {
            code: AuthRejectCode::InvalidSignature,
            ..
        })
    ));

    // Tampered AuthConfirm mac_c rejected by host
    let (c_hs2, hello2) =
        ClientAuthHandshake::start(&client_id, room_id.clone(), sample_caps(), None).unwrap();
    let (h_hs2, challenge2) =
        HostAuthHandshake::process_hello(&host_id, &room_id, &trust_store, &hello2).unwrap();
    let (mut confirm2, _) = c_hs2
        .process_challenge(&challenge2, &trust_secret)
        .unwrap();
    confirm2.mac_c[31] ^= 0x01;
    let err = h_hs2.process_confirm(&confirm2).err().unwrap();
    assert_eq!(err.code, AuthRejectCode::InvalidMac);

    // Key spoof: valid device_id paired with wrong client_id_pub
    let (_c_spoof, mut spoof_hello) =
        ClientAuthHandshake::start(&other_client, room_id.clone(), sample_caps(), None).unwrap();
    spoof_hello.client_device_id = client_id.device_id();
    let err_spoof =
        HostAuthHandshake::process_hello(&host_id, &room_id, &trust_store, &spoof_hello)
            .err()
            .unwrap();
    assert_eq!(err_spoof.code, AuthRejectCode::InvalidSignature);
}

#[test]
fn additional_wire_and_flow_edge_cases() {
    // VideoConfig extradata > 65536
    assert!(VideoConfig {
        codec: VideoCodec::Av1,
        width: 1280,
        height: 720,
        fps: 30,
        extradata: vec![0; 65_537],
        is_dual_atlas: false,
    }
    .validate()
    .is_err());

    // AudioFrame empty & > 65536
    assert!(AudioFrame { data: vec![] }.validate().is_err());
    assert!(AudioFrame {
        data: vec![1; 65_537]
    }
    .validate()
    .is_err());
    assert!(AudioFrame {
        data: vec![1; 65_536]
    }
    .validate()
    .is_ok());

    // LanCandidates bounds
    assert!(LanCandidates {
        addrs: vec!["127.0.0.1:1".to_owned(); 17],
        probe_token: [0; 16],
    }
    .validate()
    .is_err());
    assert!(LanCandidates {
        addrs: vec!["".to_owned()],
        probe_token: [0; 16],
    }
    .validate()
    .is_err());
    assert!(LanCandidates {
        addrs: vec!["a".repeat(65)],
        probe_token: [0; 16],
    }
    .validate()
    .is_err());

    // UnicodeText & ClipboardSync bounds
    assert!(UnicodeText {
        text: String::new()
    }
    .validate()
    .is_err());
    assert!(UnicodeText {
        text: "x".repeat(4_097)
    }
    .validate()
    .is_err());
    assert!(ClipboardSync {
        seq_hash: 1,
        text: "c".repeat(1_048_577)
    }
    .validate()
    .is_err());

    // Invalid EnvelopeKind
    assert_eq!(
        decode_cleartext(&[0x02; 25]),
        Err(ProtoError::InvalidEnvelopeKind(0x02))
    );

    // QUIC prefix edge cases
    assert!(matches!(
        decode_quic_record_prefix(&[0, 0, 1]),
        Err(ProtoError::Truncated { .. })
    ));
    let mut big_len = [0u8; 4];
    big_len.copy_from_slice(&((MAX_WIRE_RECORD_LEN as u32) + 1).to_be_bytes());
    assert!(matches!(
        decode_quic_record_prefix(&big_len),
        Err(ProtoError::OversizedPayload { .. })
    ));

    // TrustStore list & remove
    let mut store = TrustStore::new();
    store.upsert(TrustedDevice {
        device_id: "bbbb".to_owned(),
        client_id_pub: [2; 32],
        trust_secret: [3; 32],
        device_name: "B".to_owned(),
        paired_at: 1,
        revoked: false,
    });
    store.upsert(TrustedDevice {
        device_id: "aaaa".to_owned(),
        client_id_pub: [4; 32],
        trust_secret: [5; 32],
        device_name: "A".to_owned(),
        paired_at: 2,
        revoked: false,
    });
    assert_eq!(
        store.list().iter().map(|d| d.device_id.as_str()).collect::<Vec<_>>(),
        vec!["aaaa", "bbbb"]
    );
    assert!(store.get("aaaa").is_some());
    assert!(store.remove("aaaa").is_some());
    assert!(store.get("aaaa").is_none());

    // FlowController set_bitrate_bounds clamping
    let mut fc = FlowController::new(FlowConfig::default()).unwrap();
    fc.set_bitrate_bounds(2_000, 4_000).unwrap();
    assert_eq!(fc.target_bitrate_kbps(), 4_000);
    assert!(fc.set_bitrate_bounds(50, 4_000).is_err());
}

#[test]
fn multi_monitor_frames_roundtrip_validation_cleartext_rejection_and_display_config_compat() {
    assert_eq!(FrameType::MonitorList as u8, 0x42);
    assert_eq!(FrameType::SwitchMonitor as u8, 0x43);
    assert_eq!(FrameType::RequestMonitors as u8, 0x44);

    let list = MonitorList {
        monitors: vec![
            MonitorInfo {
                index: 0,
                name: "显示器 1".into(),
                left: 0,
                top: 0,
                width: 2560,
                height: 1600,
                is_primary: true,
            },
            MonitorInfo {
                index: 1,
                name: "Dell U2723QE".into(),
                left: -1920,
                top: -200,
                width: 1920,
                height: 1080,
                is_primary: false,
            },
        ],
        active_index: 1,
    };

    // Mode B AEAD roundtrip for MonitorList (0x42), SwitchMonitor (0x43), RequestMonitors (0x44)
    let key_h2c = [0x42u8; 32];
    let key_c2h = [0x43u8; 32];
    let mut tx_h = NonceCounter::new();
    let mut rx_c = ReplayGuard::new();
    let f_list = Frame::new(10, 123_456, FramePayload::MonitorList(list.clone())).unwrap();
    let enc_list = encrypt_record(&key_h2c, Channel::Control, Direction::HostToClient, &mut tx_h, &f_list).unwrap();
    let dec_list = decrypt_record(&key_h2c, Channel::Control, Direction::HostToClient, &mut rx_c, &enc_list).unwrap();
    assert_eq!(dec_list, f_list);

    let mut tx_c = NonceCounter::new();
    let mut rx_h = ReplayGuard::new();
    for (seq, payload) in [
        (1u32, FramePayload::RequestMonitors(RequestMonitors {})),
        (2u32, FramePayload::SwitchMonitor(SwitchMonitor { monitor_index: 1 })),
    ] {
        let f = Frame::new(seq, seq as u64 * 1000, payload).unwrap();
        let enc = encrypt_record(&key_c2h, Channel::Control, Direction::ClientToHost, &mut tx_c, &f).unwrap();
        let dec = decrypt_record(&key_c2h, Channel::Control, Direction::ClientToHost, &mut rx_h, &enc).unwrap();
        assert_eq!(dec, f);
    }

    // Mode A cleartext MUST reject post-auth monitor frames.
    for payload in [
        FramePayload::MonitorList(list.clone()),
        FramePayload::SwitchMonitor(SwitchMonitor { monitor_index: 0 }),
        FramePayload::RequestMonitors(RequestMonitors {}),
    ] {
        let f = Frame::new(1, 0, payload).unwrap();
        assert!(encode_cleartext(&f).is_err());
    }

    // Empty monitor list allowed only with active_index == 0
    assert!(MonitorList { monitors: vec![], active_index: 0 }.validate().is_ok());
    assert!(MonitorList { monitors: vec![], active_index: 1 }.validate().is_err());

    // Invalid active_index, > MAX_MONITORS, empty/oversized name, invalid dims rejected
    let mut bad_active = list.clone();
    bad_active.active_index = 99;
    assert!(bad_active.validate().is_err());

    let too_many = MonitorList {
        monitors: (0..=core_proto::frame::MAX_MONITORS as u32)
            .map(|i| MonitorInfo {
                index: i,
                name: format!("M{i}"),
                left: 0,
                top: 0,
                width: 1920,
                height: 1080,
                is_primary: i == 0,
            })
            .collect(),
        active_index: 0,
    };
    assert!(too_many.validate().is_err());

    assert!(MonitorInfo {
        index: 0,
        name: String::new(),
        left: 0,
        top: 0,
        width: 1920,
        height: 1080,
        is_primary: true,
    }
    .validate()
    .is_err());
    assert!(MonitorInfo {
        index: 0,
        name: "x".repeat(core_proto::frame::MAX_MONITOR_NAME_LEN + 1),
        left: 0,
        top: 0,
        width: 1920,
        height: 1080,
        is_primary: true,
    }
    .validate()
    .is_err());
    assert!(MonitorInfo {
        index: 0,
        name: "M0".into(),
        left: 0,
        top: 0,
        width: 0,
        height: 1080,
        is_primary: true,
    }
    .validate()
    .is_err());

    // DisplayConfig (0x40) positional postcard wire layout stays strictly v0.2.7 byte-compatible.
    let dc = DisplayConfig {
        target_width: 1920,
        target_height: 1080,
        fps: 60,
        privacy_screen: true,
        virtual_display: false,
    };
    let dc_frame = Frame::new(7, 42, FramePayload::DisplayConfig(dc)).unwrap();
    let wire = dc_frame.encode_plaintext().unwrap();
    assert_eq!(wire[0], 0x40);
    // Postcard exact encoding of (1920u16, 1080u16, 60u8, true, false):
    // 1920 = [0x80, 0x0F], 1080 = [0xB8, 0x08], 60 = [0x3C], true = [0x01], false = [0x00]
    assert_eq!(&wire[FRAME_HEADER_LEN..], &[0x80, 0x0F, 0xB8, 0x08, 0x3C, 0x01, 0x00]);
    assert_eq!(Frame::decode_plaintext(&wire).unwrap(), dc_frame);
}

#[test]
fn relay_reply_keepalive_capability_tag_preserves_wire_compatibility() {
    let legacy = RelayReply {
        status: RelayStatus::RegisteredWaiting,
        reason: "host standby registered".to_string(),
    };
    assert!(!legacy.supports_raw_tcp_keepalive());

    let upgraded = RelayReply {
        status: RelayStatus::RegisteredWaiting,
        reason: format!("host standby registered;{RAW_TCP_KEEPALIVE_CAP_TAG}"),
    };
    assert!(upgraded.supports_raw_tcp_keepalive());

    let wire = upgraded.encode().unwrap();
    // Exact 6-byte RR binary header unchanged: ["RR", version=1, status=0x00, len_be(2)]
    assert_eq!(&wire[0..2], b"RR");
    assert_eq!(wire[2], RELAY_VERSION);
    assert_eq!(wire[3], RelayStatus::RegisteredWaiting as u8);
    let declared_len = u16::from_be_bytes([wire[4], wire[5]]) as usize;
    assert_eq!(wire.len(), RELAY_REPLY_HEADER_LEN + declared_len);

    let decoded = RelayReply::decode(&wire).unwrap();
    assert_eq!(decoded, upgraded);
    assert!(decoded.supports_raw_tcp_keepalive());
}

#[test]
fn flow_controller_high_rtt_bdp_preserves_t4_03_transitions() {
    let mut fc = FlowController::new(FlowConfig {
        min_bitrate_kbps: 1_500,
        max_bitrate_kbps: 20_000,
        initial_bitrate_kbps: 10_000,
        yellow_cut_cooldown_ms: 500,
        green_ramp_cooldown_ms: 1_000,
        drain_timeout_ms: 2_000,
    })
    .unwrap();

    // At 400ms RTT, bdp_extra = ((400 - 80) / 25).min(24) = 12,
    // so 16 in-flight frames with low stall must stay Green (no false Red collapse).
    let d_bdp = fc.on_tick(FlowInput {
        in_flight_frames: 16,
        send_stall_ms: 5,
        rtt_ms: 400,
        now_ms: 0,
    });
    assert_eq!(d_bdp.tier, FlowTier::Green);
    assert!(!d_bdp.should_skip_pframe);

    // T4-03 transitions still work deterministically: Green -> Yellow -> Red -> Draining -> Yellow (force_idr)
    let d_y = fc.on_tick(FlowInput {
        in_flight_frames: 20, // >= 6 + 12 = 18
        send_stall_ms: 10,
        rtt_ms: 400,
        now_ms: 1_000,
    });
    assert_eq!(d_y.tier, FlowTier::Yellow);

    let d_r = fc.on_tick(FlowInput {
        in_flight_frames: 38, // >= 14 + 24 = 38
        send_stall_ms: 10,
        rtt_ms: 400,
        now_ms: 2_000,
    });
    assert_eq!(d_r.tier, FlowTier::Red);
    assert!(d_r.should_skip_pframe);

    let d_drain = fc.on_tick(FlowInput {
        in_flight_frames: 20, // > 4 + 12 = 16 -> still Draining
        send_stall_ms: 10,
        rtt_ms: 400,
        now_ms: 2_200,
    });
    assert_eq!(d_drain.tier, FlowTier::Red);
    assert!(d_drain.should_skip_pframe);

    let d_exit = fc.on_tick(FlowInput {
        in_flight_frames: 16, // <= 4 + 12 = 16 -> Yellow (force_idr)
        send_stall_ms: 10,
        rtt_ms: 400,
        now_ms: 2_400,
    });
    assert_eq!(d_exit.tier, FlowTier::Yellow);
    assert!(d_exit.force_idr);
    assert!(!d_exit.should_skip_pframe);
}

#[test]
fn sec01_vps_auto_enroll_requires_relay_token_and_raw_tcp_server_proof_binds_transcript() {
    let host_id = IdentityKeypair::generate();
    let client_id = IdentityKeypair::generate();
    let room_id = "room-sec01-vps".to_owned();
    let real_token = "super-secret-relay-token-v062";
    let mut store = TrustStore::new();

    // 1. Public `"VPSKEY"` literal MUST NOT pass handle_vps_key_enroll without real relay_token!
    let (_hs_literal, req_literal) = ClientPairingHandshake::start(
        &client_id,
        room_id.clone(),
        "Attacker".into(),
        VPS_KEY_AUTO_PAIR_CODE,
        Some(host_id.public_bytes()),
    )
    .unwrap();
    let resp_literal = handle_vps_key_enroll(
        &room_id,
        real_token,
        &host_id,
        &req_literal,
        1_700_000_000,
        &mut store,
    );
    assert!(!resp_literal.accepted);
    assert!(store.list().is_empty());

    // 2. Wrong relay_token also fails.
    let (_hs_wrong, req_wrong) = ClientPairingHandshake::start_vps_enroll(
        &client_id,
        room_id.clone(),
        "Attacker2".into(),
        "wrong-token",
        Some(host_id.public_bytes()),
    )
    .unwrap();
    let resp_wrong = handle_vps_key_enroll(
        &room_id,
        real_token,
        &host_id,
        &req_wrong,
        1_700_000_001,
        &mut store,
    );
    assert!(!resp_wrong.accepted);
    assert!(store.list().is_empty());

    // 3. Valid HKDF-derived enrollment with real relay_token succeeds and derives matching trust_secret.
    let (hs_ok, req_ok) = ClientPairingHandshake::start_vps_enroll(
        &client_id,
        room_id.clone(),
        "LegitPhone".into(),
        real_token,
        Some(host_id.public_bytes()),
    )
    .unwrap();
    let resp_ok = handle_vps_key_enroll(
        &room_id,
        real_token,
        &host_id,
        &req_ok,
        1_700_000_002,
        &mut store,
    );
    assert!(resp_ok.accepted);
    let client_secret = hs_ok.finish(&resp_ok).unwrap();
    let stored = store
        .lookup_active(&client_id.device_id(), &client_id.public_bytes())
        .unwrap();
    assert_eq!(stored.trust_secret, client_secret);

    // 4. RawTcpServerProof (RPS1) binds server_nonce, client_nonce, role, channel, conn_id, room_id, reply.
    let server_nonce = [0x11u8; 16];
    let client_nonce = [0x22u8; 16];
    let reply = RelayReply {
        status: RelayStatus::PeerPaired,
        reason: "peer paired;rpt-ka=1;peer_conn_id=99".into(),
    };
    let proof = RawTcpServerProof::new_signed(
        real_token,
        &server_nonce,
        &client_nonce,
        Role::Host,
        Channel::Control,
        0,
        &room_id,
        &reply,
    );
    let wire = proof.encode();
    assert_eq!(wire.len(), RAW_TCP_SERVER_PROOF_LEN);
    let decoded = RawTcpServerProof::decode(&wire).unwrap();
    assert!(decoded.verify(
        real_token,
        &server_nonce,
        &client_nonce,
        Role::Host,
        Channel::Control,
        0,
        &room_id,
        &reply,
    ));
    assert!(!decoded.verify(
        "wrong-token",
        &server_nonce,
        &client_nonce,
        Role::Host,
        Channel::Control,
        0,
        &room_id,
        &reply,
    ));
    assert!(!decoded.verify(
        real_token,
        &server_nonce,
        &[0x33u8; 16],
        Role::Host,
        Channel::Control,
        0,
        &room_id,
        &reply,
    ));
    let mut tampered_reply = reply.clone();
    tampered_reply.status = RelayStatus::RegisteredWaiting;
    assert!(!decoded.verify(
        real_token,
        &server_nonce,
        &client_nonce,
        Role::Host,
        Channel::Control,
        0,
        &room_id,
        &tampered_reply,
    ));
}

#[test]
fn sec02_ed25519_host_and_client_signatures_and_trust_store_overwrite_protection() {
    let host_id = IdentityKeypair::generate();
    let imposter_host = IdentityKeypair::generate();
    let client_id = IdentityKeypair::generate();
    let attacker_id = IdentityKeypair::generate();
    let room_id = "room-sec02-sig".to_owned();
    let mut store = TrustStore::new();

    // 1. Tampered PairRequest.sig_c rejected by both PairingSession and handle_vps_key_enroll.
    let mut pair_sess = PairingSession::new_random(room_id.clone(), 1000).unwrap();
    let (hs_pair, mut bad_req) = ClientPairingHandshake::start(
        &client_id,
        room_id.clone(),
        "Phone".into(),
        &pair_sess.pairing_code,
        Some(host_id.public_bytes()),
    )
    .unwrap();
    bad_req.sig_c[0] ^= 0xFF;
    let rej_bad_sig_c = pair_sess.handle_request(&host_id, &bad_req, 1100, 100, &mut store);
    assert!(!rej_bad_sig_c.accepted);
    assert!(store.list().is_empty());

    // 2. Tampered PairResponse.sig_h rejected by ClientPairingHandshake::finish even with valid proof_h.
    let mut pair_sess2 = PairingSession::new_random(room_id.clone(), 1000).unwrap();
    let (hs_pair2, req2) = ClientPairingHandshake::start(
        &client_id,
        room_id.clone(),
        "Phone".into(),
        &pair_sess2.pairing_code,
        Some(host_id.public_bytes()),
    )
    .unwrap();
    let mut resp2 = pair_sess2.handle_request(&host_id, &req2, 1100, 100, &mut store);
    assert!(resp2.accepted);
    let orig_sig = resp2.sig_h;
    resp2.sig_h[0] ^= 0x01;
    assert_eq!(hs_pair2.finish(&resp2), Err(ProtoError::InvalidSignature));
    let _ = hs_pair; // keep unused binding clean
    resp2.sig_h = orig_sig;

    // 3. Complete valid pairing and verify AuthChallenge.sig_h catches tampered / wrong-host challenge.
    let mut pair_sess3 = PairingSession::new_random(room_id.clone(), 2000).unwrap();
    let (hs_pair3, req3) = ClientPairingHandshake::start(
        &client_id,
        room_id.clone(),
        "Phone".into(),
        &pair_sess3.pairing_code,
        Some(host_id.public_bytes()),
    )
    .unwrap();
    let resp3 = pair_sess3.handle_request(&host_id, &req3, 2100, 200, &mut store);
    assert!(resp3.accepted);
    let trust_secret = hs_pair3.finish(&resp3).unwrap();

    let (c_auth, hello) = ClientAuthHandshake::start(
        &client_id,
        room_id.clone(),
        sample_caps(),
        Some(host_id.public_bytes()),
    )
    .unwrap();
    let (_h_auth, mut chal) =
        HostAuthHandshake::process_hello(&host_id, &room_id, &store, &hello).unwrap();
    chal.sig_h[10] ^= 0x80;
    assert_eq!(
        c_auth.process_challenge(&chal, &trust_secret),
        Err(ProtoError::InvalidSignature)
    );

    // Imposter host signing AuthChallenge with its own key fails pinned host verification.
    let (c_auth2, hello2) = ClientAuthHandshake::start(
        &client_id,
        room_id.clone(),
        sample_caps(),
        Some(host_id.public_bytes()),
    )
    .unwrap();
    let (_h_imp, mut chal_imp) =
        HostAuthHandshake::process_hello(&imposter_host, &room_id, &store, &hello2).unwrap();
    chal_imp.host_id_pub = host_id.public_bytes();
    assert_eq!(
        c_auth2.process_challenge(&chal_imp, &trust_secret),
        Err(ProtoError::InvalidSignature)
    );

    // 4. TrustStore::enroll_verified blocks overwriting a revoked device or hijacking an existing device_id.
    let victim_dev_id = client_id.device_id();
    assert_eq!(
        store.enroll_verified(TrustedDevice {
            device_id: victim_dev_id.clone(),
            device_name: "Hijacker".into(),
            client_id_pub: attacker_id.public_bytes(),
            trust_secret: [0x99; 32],
            paired_at: 300,
            revoked: false,
        }),
        Err(AuthRejectCode::InvalidSignature)
    );
    assert!(store.revoke(&victim_dev_id));
    let mut pair_sess4 = PairingSession::new_random(room_id.clone(), 3000).unwrap();
    let (_hs4, req4) = ClientPairingHandshake::start(
        &client_id,
        room_id.clone(),
        "RevokedPhone".into(),
        &pair_sess4.pairing_code,
        Some(host_id.public_bytes()),
    )
    .unwrap();
    let resp4 = pair_sess4.handle_request(&host_id, &req4, 3100, 400, &mut store);
    assert!(!resp4.accepted, "revoked device MUST NOT silently overwrite trust store");
}

#[test]
fn net02_per_frame_type_size_limits_and_bounded_postcard_deserializers() {
    use core_proto::frame::MAX_LAN_ADDRS;

    // 1. FrameHeader::decode rejects oversized payload length for small FrameType BEFORE allocation.
    let mut hdr_bytes = [0u8; FRAME_HEADER_LEN];
    hdr_bytes[0] = FrameType::LanCandidates as u8;
    hdr_bytes[16..20].copy_from_slice(&(4096u32).to_be_bytes());
    assert!(matches!(
        FrameHeader::decode(&hdr_bytes),
        Err(ProtoError::OversizedPayload { .. })
    ));

    let mut audio_hdr = [0u8; FRAME_HEADER_LEN];
    audio_hdr[0] = FrameType::AudioFrame as u8;
    audio_hdr[16..20].copy_from_slice(&(128_000u32).to_be_bytes());
    assert!(matches!(
        FrameHeader::decode(&audio_hdr),
        Err(ProtoError::OversizedPayload { .. })
    ));

    // 2. Malicious 1-byte-per-element postcard payload declaring > MAX_LAN_ADDRS empty strings
    //    (postcard varint 500 followed by 500 zero-length strings) is rejected cleanly without OOM!
    let mut evil_lan = Vec::new();
    // varint(500) = [0xF4, 0x03], followed by 500 bytes of 0x00 (empty string each) + 16-byte probe_token
    evil_lan.extend_from_slice(&[0xF4, 0x03]);
    evil_lan.resize(2 + 500 + 16, 0u8);
    assert!(evil_lan.len() <= FrameType::LanCandidates.max_payload_len());
    let lan_hdr = FrameHeader {
        frame_type: FrameType::LanCandidates,
        flags: 0,
        reserved: 0,
        seq_id: 1,
        timestamp_us: 0,
        payload_length: evil_lan.len() as u32,
    };
    assert!(
        FramePayload::decode_bytes(&lan_hdr, &evil_lan).is_err(),
        "postcard Vec with > MAX_LAN_ADDRS ({MAX_LAN_ADDRS}) must fail custom bounded deserializer"
    );

    // 3. Oversized string inside AuthHello rejected during deserialization.
    let bad_hello = AuthHello {
        client_device_id: "x".repeat(200),
        client_id_pub: [1; 32],
        e_c_pub: [2; 32],
        nonce_c: [3; 32],
        capabilities: sample_caps(),
        sig_c: [0; 64],
        is_preview: false,
        supports_aes256gcm: false,
    };
    let raw = postcard::to_allocvec(&bad_hello).unwrap();
    let hello_hdr = FrameHeader {
        frame_type: FrameType::AuthHello,
        flags: 0,
        reserved: 0,
        seq_id: 1,
        timestamp_us: 0,
        payload_length: raw.len() as u32,
    };
    assert!(FramePayload::decode_bytes(&hello_hdr, &raw).is_err());
}

#[test]
fn net06_sliding_window_replay_guard_accepts_late_unseen_and_rejects_duplicates() {
    let mut guard = ReplayGuard::with_sliding_window();
    for n in [1u64, 2, 10] {
        guard.check(n).unwrap();
        guard.commit(n);
    }
    // Late unseen pre-upgrade frames (e.g., MouseButton UP / KeyEvent UP) within 64-slot window accepted:
    for n in [3u64, 9] {
        guard.check(n).unwrap();
        guard.commit(n);
    }
    // Duplicate replay strictly rejected:
    assert!(matches!(
        guard.check(3),
        Err(ProtoError::ReplayNonce { nonce: 3, last: 10 })
    ));
    assert!(matches!(
        guard.check(10),
        Err(ProtoError::ReplayNonce { nonce: 10, last: 10 })
    ));
    // Advance window far ahead: stale nonce >= 64 behind highest strictly rejected, 63 behind accepted.
    guard.check(100).unwrap();
    guard.commit(100);
    assert!(matches!(
        guard.check(36),
        Err(ProtoError::ReplayNonce { nonce: 36, last: 100 })
    ));
    guard.check(37).unwrap();
    guard.commit(37);
    assert!(matches!(
        guard.check(37),
        Err(ProtoError::ReplayNonce { nonce: 37, last: 100 })
    ));

    // 1024-slot media sliding window accepts unseen nonces up to 1023 behind last,
    // rejects >= 1024 behind last, and rejects duplicates across the entire 1024-slot range.
    let mut media_guard = ReplayGuard::with_media_sliding_window();
    media_guard.check(2000).unwrap();
    media_guard.commit(2000);
    // 1023 behind last (977) accepted once, then rejected as duplicate:
    media_guard.check(977).unwrap();
    media_guard.commit(977);
    assert!(matches!(
        media_guard.check(977),
        Err(ProtoError::ReplayNonce { nonce: 977, last: 2000 })
    ));
    // 120 behind last (1880) accepted once, then rejected as duplicate:
    media_guard.check(1880).unwrap();
    media_guard.commit(1880);
    assert!(matches!(
        media_guard.check(1880),
        Err(ProtoError::ReplayNonce { nonce: 1880, last: 2000 })
    ));
    // 1024 behind last (976) strictly rejected:
    assert!(matches!(
        media_guard.check(976),
        Err(ProtoError::ReplayNonce { nonce: 976, last: 2000 })
    ));
}

#[test]
fn net07_excess_delay_qos_transport_switch_reset_and_standing_queue_anti_drift() {
    // 1. LAN (2ms) -> WAN (160ms) handover resets baseline so QoS stays Green without 5fps collapse.
    let mut qos = ExcessDelayQos::new(ExcessDelayQosConfig {
        min_bitrate_kbps: 1_500,
        max_bitrate_kbps: 20_000,
        initial_bitrate_kbps: 10_000,
        ceiling_fps: 60,
        startup_fps: 60,
        is_lan_direct: true,
    });
    for i in 0..10u64 {
        let _ = qos.on_rtt_sample(2, i * 1_000);
    }
    assert_eq!(qos.baseline_rtt_ms(), 2);

    qos.on_transport_changed(false);
    for i in 0..15u64 {
        let dec = qos.on_rtt_sample(160, 20_000 + i * 1_000);
        assert_eq!(
            dec.tier,
            FlowTier::Green,
            "after LAN->WAN transport switch, 160ms baseline must stay Green (step {i})"
        );
        assert!(
            dec.target_fps >= 30,
            "must never collapse to 5fps on healthy 160ms WAN after LAN->WAN switch"
        );
    }
    assert_eq!(qos.baseline_rtt_ms(), 160);

    // 2. Sustained 30s standing queue congestion does NOT pull baseline up or cause false Green.
    let mut qos2 = ExcessDelayQos::new(ExcessDelayQosConfig {
        min_bitrate_kbps: 1_500,
        max_bitrate_kbps: 12_000,
        initial_bitrate_kbps: 6_000,
        ceiling_fps: 60,
        startup_fps: 60,
        is_lan_direct: false,
    });
    for i in 0..6u64 {
        let dec = qos2.on_rtt_sample(30, i * 1_000);
        assert_eq!(dec.tier, FlowTier::Green);
    }
    let baseline_before = qos2.baseline_rtt_ms();
    assert_eq!(baseline_before, 30);

    // 30 seconds (30 evals at 1s interval) of standing queue at 200ms (170ms excess):
    let mut saw_false_green = false;
    for i in 0..30u64 {
        let dec = qos2.on_rtt_sample(200, 10_000 + i * 1_000);
        if i >= 2 && dec.tier == FlowTier::Green {
            saw_false_green = true;
        }
    }
    assert!(
        !saw_false_green,
        "sustained standing queue must NOT drift baseline upward into false Green"
    );
    assert!(
        qos2.baseline_rtt_ms() <= baseline_before + 1,
        "baseline must remain pinned during congestion: before={baseline_before}, after={}",
        qos2.baseline_rtt_ms()
    );

    // Recovery back to 30ms restores Green cleanly.
    let mut recovered = false;
    for i in 0..10u64 {
        let dec = qos2.on_rtt_sample(30, 50_000 + i * 1_000);
        if dec.tier == FlowTier::Green {
            recovered = true;
            break;
        }
    }
    assert!(recovered, "QoS must recover to Green once standing queue drains");
}

#[test]
fn milestone2_preview_flags_and_session_mode_config_roundtrip() {
    let mode_cfg = SessionModeConfig {
        mode: SessionMode::Preview,
        max_bitrate_kbps: 900,
        target_fps: 12,
        composite_dual_monitor: true,
        target_monitor_index: u32::MAX,
    };
    let f_mode = Frame::new(7, 123, FramePayload::SessionModeConfig(mode_cfg)).unwrap();
    assert_eq!(f_mode.header.frame_type, FrameType::SessionModeConfig);
    assert!(!FrameType::SessionModeConfig.is_cleartext_allowed());
    assert_eq!(FrameType::SessionModeConfig.expected_channel(), Some(Channel::Control));
    let raw_mode = f_mode.encode_plaintext().unwrap();
    let dec_mode = Frame::decode_plaintext(&raw_mode).unwrap();
    assert_eq!(dec_mode.payload, FramePayload::SessionModeConfig(mode_cfg));

    // Invalid bounds rejected
    assert!(SessionModeConfig {
        max_bitrate_kbps: core_proto::frame::MAX_BITRATE_KBPS + 1,
        ..mode_cfg
    }
    .validate()
    .is_err());
    assert!(SessionModeConfig {
        target_fps: 241,
        ..mode_cfg
    }
    .validate()
    .is_err());

    // VideoConfig.is_dual_atlas uses header flag bit0 without changing Postcard bytes.
    let vc_plain = VideoConfig {
        codec: VideoCodec::Hevc,
        width: 832,
        height: 1024,
        fps: 12,
        extradata: vec![0, 0, 0, 1, 0x40, 0x01],
        is_dual_atlas: false,
    };
    let vc_atlas = VideoConfig {
        is_dual_atlas: true,
        ..vc_plain.clone()
    };
    let enc_plain = Frame::new(1, 0, FramePayload::VideoConfig(vc_plain))
        .unwrap()
        .encode_plaintext()
        .unwrap();
    let enc_atlas = Frame::new(1, 0, FramePayload::VideoConfig(vc_atlas.clone()))
        .unwrap()
        .encode_plaintext()
        .unwrap();
    assert_eq!(&enc_plain[FRAME_HEADER_LEN..], &enc_atlas[FRAME_HEADER_LEN..]);
    assert_eq!(enc_plain[1], 0);
    assert_eq!(enc_atlas[1], FLAG_VIDEO_CONFIG_DUAL_ATLAS);
    let dec_atlas = Frame::decode_plaintext(&enc_atlas).unwrap();
    assert_eq!(dec_atlas.payload, FramePayload::VideoConfig(vc_atlas));

    // AuthHello.is_preview uses header flag bit0 without changing Postcard bytes or signature.
    let id = IdentityKeypair::generate();
    let (_, h_plain) =
        ClientAuthHandshake::start(&id, "room-1".into(), sample_caps(), None).unwrap();
    let mut h_prev = h_plain.clone();
    h_prev.is_preview = true;
    let enc_hp = Frame::new(1, 0, FramePayload::AuthHello(h_plain))
        .unwrap()
        .encode_plaintext()
        .unwrap();
    let enc_hv = Frame::new(1, 0, FramePayload::AuthHello(h_prev.clone()))
        .unwrap()
        .encode_plaintext()
        .unwrap();
    assert_eq!(&enc_hp[FRAME_HEADER_LEN..], &enc_hv[FRAME_HEADER_LEN..]);
    assert_ne!(enc_hv[1] & FLAG_AUTH_HELLO_PREVIEW, 0);
    let dec_hv = Frame::decode_plaintext(&enc_hv).unwrap();
    assert_eq!(dec_hv.payload, FramePayload::AuthHello(h_prev));
}

#[test]
fn milestone3_aes256gcm_negotiation_roundtrip_and_legacy_fallback() {
    use core_proto::{
        preferred_cipher_suite, CipherSuite, DirectionalCipher, FLAG_AUTH_CHALLENGE_AES256GCM,
        FLAG_AUTH_HELLO_AES256GCM,
    };

    // (a) Direct AES-256-GCM cipher seal/open roundtrip + tamper rejection.
    let key = [0x42u8; 32];
    let tx_cipher = DirectionalCipher::new_with_suite(&key, CipherSuite::Aes256Gcm).unwrap();
    let rx_cipher = DirectionalCipher::new_with_suite(&key, CipherSuite::Aes256Gcm).unwrap();
    assert_eq!(tx_cipher.suite(), CipherSuite::Aes256Gcm);
    let mut tx_nonce = NonceCounter::new();
    let mut rx_guard = ReplayGuard::new();
    let frame = Frame::new(
        7,
        1234,
        FramePayload::PingPong(PingPong {
            is_pong: false,
            timestamp_us: 99,
        }),
    )
    .unwrap();
    let mut sealed = encrypt_record_with_cipher(
        &tx_cipher,
        Channel::Control,
        Direction::ClientToHost,
        &mut tx_nonce,
        &frame,
    )
    .unwrap();
    let opened = decrypt_record_with_cipher(
        &rx_cipher,
        Channel::Control,
        Direction::ClientToHost,
        &mut rx_guard,
        &sealed,
    )
    .unwrap();
    assert_eq!(opened.payload, frame.payload);
    let last = sealed.len() - 1;
    sealed[last] ^= 0x55;
    assert!(decrypt_record_with_cipher(
        &rx_cipher,
        Channel::Control,
        Direction::ClientToHost,
        &mut ReplayGuard::new(),
        &sealed,
    )
    .is_err());

    // (b) Header-flag negotiation preserves Postcard bytes and falls back cleanly for legacy peers.
    let host_id = IdentityKeypair::generate();
    let client_id = IdentityKeypair::generate();
    let mut store = TrustStore::new();
    store.upsert(TrustedDevice {
        device_id: client_id.device_id(),
        client_id_pub: client_id.public_bytes(),
        device_name: "TestPhone".into(),
        trust_secret: [0x11; 32],
        paired_at: 1,
        revoked: false,
    });

    let (client_hs, hello) = ClientAuthHandshake::start_with_preview(
        &client_id,
        "room-aes".into(),
        sample_caps(),
        Some(host_id.public_bytes()),
        false,
    )
    .unwrap();
    let expected_suite = preferred_cipher_suite();
    let (host_hs, challenge) =
        HostAuthHandshake::process_hello(&host_id, "room-aes", &store, &hello).unwrap();
    assert_eq!(
        challenge.use_aes256gcm,
        expected_suite == CipherSuite::Aes256Gcm
    );
    let hello_wire = Frame::new(1, 0, FramePayload::AuthHello(hello.clone()))
        .unwrap()
        .encode_plaintext()
        .unwrap();
    assert_eq!(
        (hello_wire[1] & FLAG_AUTH_HELLO_AES256GCM) != 0,
        expected_suite == CipherSuite::Aes256Gcm
    );
    let challenge_wire = Frame::new(2, 0, FramePayload::AuthChallenge(challenge.clone()))
        .unwrap()
        .encode_plaintext()
        .unwrap();
    assert_eq!(
        (challenge_wire[1] & FLAG_AUTH_CHALLENGE_AES256GCM) != 0,
        expected_suite == CipherSuite::Aes256Gcm
    );
    let (confirm, client_keys) = client_hs.process_challenge(&challenge, &[0x11; 32]).unwrap();
    let host_keys = host_hs.process_confirm(&confirm).unwrap();
    assert_eq!(client_keys.cipher_suite, expected_suite);
    assert_eq!(host_keys.cipher_suite, expected_suite);

    // (c) Legacy client (supports_aes256gcm = false) forces ChaCha20Poly1305.
    let mut legacy_hello = hello;
    legacy_hello.supports_aes256gcm = false;
    let (host_hs_leg, ch_leg) =
        HostAuthHandshake::process_hello(&host_id, "room-aes", &store, &legacy_hello).unwrap();
    assert!(!ch_leg.use_aes256gcm);
    assert_eq!(ch_leg.e_h_pub.len(), 32);
    drop(host_hs_leg);
}
