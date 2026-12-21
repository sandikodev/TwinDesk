// TwinDesk v4 — GPL-3.0-only, see LICENSE.
//! Unified QUIC v2 transport (`quinn` + `rustls` + `ring`, ALPN `twindesk/2`).
//! - Unreliable QUIC datagrams (RFC 9221): cumulative mouse moves, gamepad, Opus audio
//! - Reliable bi-dir stream: length-prefixed `postcard` `ControlMsg`
//! - Bulk reliable streams: zero-base64 binary files & clipboard images

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use quinn::crypto::rustls::{QuicClientConfig, QuicServerConfig};
use quinn::{ClientConfig, ServerConfig, TransportConfig};
pub use quinn::{Connection, Endpoint, Incoming, RecvStream, SendStream};
use thiserror::Error;
use twindesk_proto::ALPN_V2;
use twindesk_proto::v2::{
    ControlMsg, Datagram, MAX_CONTROL_FRAME, ProtoError, decode_control, decode_datagram,
    encode_control, encode_datagram,
};

use crate::identity::{NodeIdentity, PinnedCertVerifier, ring_provider};

#[derive(Debug, Error)]
pub enum NetError {
    #[error("TLS config error: {0}")]
    Tls(#[from] rustls::Error),
    #[error("QUIC config error: {0}")]
    QuicConfig(#[from] quinn::crypto::rustls::NoInitialCipherSuite),
    #[error("QUIC connect error: {0}")]
    Connect(#[from] quinn::ConnectError),
    #[error("QUIC connection error: {0}")]
    Connection(#[from] quinn::ConnectionError),
    #[error("QUIC write error: {0}")]
    Write(#[from] quinn::WriteError),
    #[error("QUIC read error: {0}")]
    Read(#[from] quinn::ReadExactError),
    #[error("QUIC datagram error: {0}")]
    Datagram(#[from] quinn::SendDatagramError),
    #[error("protocol error: {0}")]
    Proto(#[from] ProtoError),
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
}

fn transport_config() -> Arc<TransportConfig> {
    let mut t = TransportConfig::default();
    t.keep_alive_interval(Some(Duration::from_secs(3)));
    t.max_idle_timeout(Some(Duration::from_secs(15).try_into().expect("valid timeout")));
    t.datagram_receive_buffer_size(Some(64 * 1024));
    t.datagram_send_buffer_size(64 * 1024);
    Arc::new(t)
}

pub fn build_server_config(identity: &NodeIdentity) -> Result<ServerConfig, NetError> {
    let mut tls = rustls::ServerConfig::builder_with_provider(ring_provider())
        .with_safe_default_protocol_versions()?
        .with_no_client_auth()
        .with_single_cert(identity.cert_chain(), identity.private_key())?;
    tls.alpn_protocols = vec![ALPN_V2.to_vec()];
    let quic_tls = QuicServerConfig::try_from(tls)?;
    let mut cfg = ServerConfig::with_crypto(Arc::new(quic_tls));
    cfg.transport_config(transport_config());
    Ok(cfg)
}

pub fn build_client_config(expected_fingerprint: Option<&str>) -> Result<ClientConfig, NetError> {
    let verifier = match expected_fingerprint {
        Some(fp) => PinnedCertVerifier::pinned(fp),
        None => PinnedCertVerifier::pairing_unpinned(),
    };
    let mut tls = rustls::ClientConfig::builder_with_provider(ring_provider())
        .with_safe_default_protocol_versions()?
        .dangerous()
        .with_custom_certificate_verifier(verifier)
        .with_no_client_auth();
    tls.alpn_protocols = vec![ALPN_V2.to_vec()];
    let quic_tls = QuicClientConfig::try_from(tls)?;
    let mut cfg = ClientConfig::new(Arc::new(quic_tls));
    cfg.transport_config(transport_config());
    Ok(cfg)
}

pub fn bind_endpoint(addr: SocketAddr, identity: &NodeIdentity) -> Result<Endpoint, NetError> {
    let server_cfg = build_server_config(identity)?;
    Ok(Endpoint::server(server_cfg, addr)?)
}

pub async fn dial_pinned(
    endpoint: &Endpoint,
    addr: SocketAddr,
    expected_fp: &str,
) -> Result<Connection, NetError> {
    let cfg = build_client_config(Some(expected_fp))?;
    let connecting = endpoint.connect_with(cfg, addr, "twindesk.local")?;
    Ok(connecting.await?)
}

pub async fn send_control(stream: &mut SendStream, msg: &ControlMsg) -> Result<(), NetError> {
    let bytes = encode_control(msg)?;
    stream.write_all(&bytes).await?;
    Ok(())
}

pub async fn recv_control(stream: &mut RecvStream) -> Result<ControlMsg, NetError> {
    let mut len_buf = [0u8; 4];
    stream.read_exact(&mut len_buf).await?;
    let len = u32::from_be_bytes(len_buf) as usize;
    if len > MAX_CONTROL_FRAME {
        return Err(ProtoError::FrameTooLarge(len).into());
    }
    let mut body = vec![0u8; len];
    stream.read_exact(&mut body).await?;
    Ok(decode_control(&body)?)
}

pub fn send_datagram(conn: &Connection, dg: &Datagram) -> Result<(), NetError> {
    let bytes = encode_datagram(dg)?;
    conn.send_datagram(Bytes::from(bytes))?;
    Ok(())
}

pub async fn recv_datagram(conn: &Connection) -> Result<Datagram, NetError> {
    let raw = conn.read_datagram().await?;
    Ok(decode_datagram(&raw)?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use twindesk_proto::v2::{Capabilities, OsKind};

    #[tokio::test]
    async fn quic_v2_pinned_control_and_datagram_roundtrip() {
        let host_id = NodeIdentity::generate("host").unwrap();
        let guest_id = NodeIdentity::generate("guest").unwrap();

        let server = bind_endpoint("127.0.0.1:0".parse().unwrap(), &host_id).unwrap();
        let addr = server.local_addr().unwrap();
        let client = bind_endpoint("127.0.0.1:0".parse().unwrap(), &guest_id).unwrap();

        let server_task = tokio::spawn(async move {
            let conn = loop {
                let incoming = server.accept().await.unwrap();
                if let Ok(c) = incoming.await {
                    break c;
                }
            };
            let (mut tx, mut rx) = conn.accept_bi().await.unwrap();
            let hello = recv_control(&mut rx).await.unwrap();
            assert!(matches!(hello, ControlMsg::Hello { .. }));
            send_control(
                &mut tx,
                &ControlMsg::Welcome {
                    protocol: 2,
                    device_id: "host-1".into(),
                    name: "Arch Box".into(),
                    os: OsKind::Linux,
                    caps: Capabilities {
                        quic_v2: true,
                        mesh: true,
                        gamepad_udp: true,
                        raw_binary_clip: true,
                        crossing_modifier_v1: true,
                    },
                },
            )
            .await
            .unwrap();
            let dg = recv_datagram(&conn).await.unwrap();
            assert_eq!(
                dg,
                Datagram::Move {
                    route: 1,
                    mn: 42,
                    es: 3,
                    cx: 120.5,
                    cy: -44.0
                }
            );
            conn
        });

        // Wrong fingerprint must fail TLS verification.
        let bad_fp = "0".repeat(64);
        assert!(dial_pinned(&client, addr, &bad_fp).await.is_err());

        // Exact pinned fingerprint connects cleanly.
        let conn = dial_pinned(&client, addr, &host_id.fingerprint)
            .await
            .unwrap();
        let (mut tx, mut rx) = conn.open_bi().await.unwrap();
        send_control(
            &mut tx,
            &ControlMsg::Hello {
                protocol: 2,
                device_id: "guest-1".into(),
                name: "Laptop".into(),
                os: OsKind::Linux,
                caps: Capabilities::default(),
            },
        )
        .await
        .unwrap();
        let welcome = recv_control(&mut rx).await.unwrap();
        assert!(matches!(welcome, ControlMsg::Welcome { protocol: 2, .. }));

        send_datagram(
            &conn,
            &Datagram::Move {
                route: 1,
                mn: 42,
                es: 3,
                cx: 120.5,
                cy: -44.0,
            },
        )
        .unwrap();

        let _server_conn = server_task.await.unwrap();
    }
}
