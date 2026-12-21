// TwinDesk v4 — GPL-3.0-only, see LICENSE.
// Verifies byte-for-byte compatibility with TwinDesk v3.x inputlane-vectors.json
// using zero-alloc ring in-place AEAD, plus PAD=5, SAS, KVM FSM, and Mesh pool.

use twindesk_proto::kvm::{EdgeZone, KvmFsm, KvmPhase, key_swap_needed, map_key_from_other_platform};
use twindesk_proto::lane::*;
use twindesk_proto::mesh::{PoolDedupe, should_dial};
use twindesk_proto::sas::{commit_of, hex_decode, hex_encode, sas_code, token_matches};
use twindesk_proto::v2::{EdgeSide, OsKind, PoolStamp};

#[test]
fn v1_tdfast_golden_vectors_zero_alloc_ring() {
    let raw = include_str!("../../../../shared/test/inputlane-vectors.json");
    let v: serde_json::Value = serde_json::from_str(raw).unwrap();
    let key = hex32(v["key"].as_str().unwrap()).unwrap();
    let host = LaneKeys::derive(&key, Role::Host);
    let guest = LaneKeys::derive(&key, Role::Guest);

    assert_eq!(hex_encode(host.tx_raw()), v["hostTx"].as_str().unwrap());
    assert_eq!(hex_encode(guest.tx_raw()), v["guestTx"].as_str().unwrap());
    assert_eq!(host.rx_raw(), guest.tx_raw());

    let packets = v["packets"].as_array().unwrap();
    assert!(packets.len() >= 4);

    let mut wire_buf = [0u8; MAX_PACKET];
    let mut ev_buf = [0u8; MAX_PACKET];

    for p in packets {
        let role = p["role"].as_str().unwrap();
        let (me, them) = if role == "host" {
            (&host, &guest)
        } else {
            (&guest, &host)
        };
        let typ = p["type"].as_u64().unwrap() as u8;
        let seq = p["seq"].as_u64().unwrap();
        let body = hex_decode(p["body"].as_str().unwrap()).unwrap();

        if let Some(m) = p.get("move") {
            let mv = Move {
                route: m["route"].as_u64().unwrap() as u32,
                mn: m["mn"].as_u64().unwrap() as u32,
                es: m["es"].as_u64().unwrap() as u32,
                cx: m["cx"].as_f64().unwrap(),
                cy: m["cy"].as_f64().unwrap(),
            };
            assert_eq!(encode_move(&mv).as_slice(), body.as_slice());
            assert_eq!(decode_move(&body), Some(mv));
        }

        if let Some(evs) = p.get("events") {
            let owned: Vec<(u32, Vec<u8>)> = evs
                .as_array()
                .unwrap()
                .iter()
                .map(|e| {
                    (
                        e["es"].as_u64().unwrap() as u32,
                        e["json"].as_str().unwrap().as_bytes().to_vec(),
                    )
                })
                .collect();
            let refs: Vec<(u32, &[u8])> = owned.iter().map(|(e, b)| (*e, b.as_slice())).collect();
            let n = encode_events_into(&refs, &mut ev_buf).unwrap();
            assert_eq!(&ev_buf[..n], body.as_slice());
            assert_eq!(decode_events(&body), owned);
        }

        let n = me.seal_into(typ, seq, &body, &mut wire_buf).unwrap();
        assert_eq!(hex_encode(&wire_buf[..n]), p["wire"].as_str().unwrap());

        let mut recv = wire_buf[..n].to_vec();
        let (t, s, plain) = them.open_in_place(&mut recv).unwrap();
        assert_eq!((t, s, plain), (typ, seq, body.as_slice()));

        let mut wrong_key = wire_buf[..n].to_vec();
        assert!(me.open_in_place(&mut wrong_key).is_err());

        let mut tampered_tag = wire_buf[..n].to_vec();
        *tampered_tag.last_mut().unwrap() ^= 1;
        assert!(them.open_in_place(&mut tampered_tag).is_err());

        let mut tampered_hdr = wire_buf[..n].to_vec();
        tampered_hdr[3] ^= 7;
        assert!(them.open_in_place(&mut tampered_hdr).is_err());
    }
}

#[test]
fn pad_packet_roundtrip_over_in_place_aead() {
    let key = [0x42u8; 32];
    let host = LaneKeys::derive(&key, Role::Host);
    let guest = LaneKeys::derive(&key, Role::Guest);
    let pad = PadPacket {
        seq: 77,
        bytes: [1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12],
    };
    let body = encode_pad(&pad);
    let mut wire = [0u8; MAX_PACKET];
    let n = host.seal_into(PAD, 9, &body, &mut wire).unwrap();
    let (typ, seq, plain) = guest.open_in_place(&mut wire[..n]).unwrap();
    assert_eq!((typ, seq), (PAD, 9));
    assert_eq!(decode_pad(plain), Some(pad));
}

#[test]
fn sas_and_token_helpers() {
    let fp = "AA:BB:CC:DD:EE:FF";
    let nw = "00112233445566778899aabbccddeeff";
    let nm = "ffeeddccbbaa99887766554433221100";
    let code = sas_code(fp, nw, nm).unwrap();
    assert_eq!(code.len(), 6);
    assert!(code.chars().all(|c| c.is_ascii_digit()));
    assert_eq!(commit_of(nw).unwrap().len(), 64);

    let token = "secret-pairing-token";
    let hash = twindesk_proto::sas::sha256_hex(token.as_bytes());
    assert!(token_matches(token, &hash));
    assert!(!token_matches("wrong-token", &hash));
}

#[test]
fn kvm_unified_edge_fsm_and_key_swap() {
    let mut fsm = KvmFsm::new();
    fsm.set_zones(vec![EdgeZone::full(1, EdgeSide::Right, "peer-mac")]);
    assert!(fsm.cross_edge(EdgeSide::Left, 0.5).is_none());
    let (peer, route) = fsm.cross_edge(EdgeSide::Right, 0.5).unwrap();
    assert_eq!(peer, "peer-mac");
    assert_eq!(route, 1);
    assert!(matches!(fsm.phase(), KvmPhase::Driving { .. }));
    assert!(fsm.on_peer_disconnected("peer-mac"));
    assert_eq!(fsm.phase(), &KvmPhase::Home);

    assert!(key_swap_needed(OsKind::Linux, OsKind::Mac));
    assert!(!key_swap_needed(OsKind::Linux, OsKind::Windows));
    assert_eq!(map_key_from_other_platform("ControlLeft"), "MetaLeft");
    assert_eq!(map_key_from_other_platform("MetaRight"), "ControlRight");
}

#[test]
fn mesh_pool_dedupe_and_dial_tiebreak() {
    assert!(should_dial("aaa", "bbb"));
    assert!(!should_dial("bbb", "aaa"));

    let mut pool = PoolDedupe::new();
    let s1 = PoolStamp {
        origin: "dev-a".into(),
        seq: 1,
        hops: 0,
    };
    assert!(pool.accept(&s1));
    assert!(!pool.accept(&s1));
    let hop = PoolDedupe::next_hop(&s1).unwrap();
    assert_eq!(hop.hops, 1);
}
