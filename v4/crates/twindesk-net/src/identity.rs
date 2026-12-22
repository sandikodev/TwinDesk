// TwinDesk v4 — GPL-3.0-only, see LICENSE.
//! Pure-Rust self-signed X.509 identity (`rcgen` + `ring`) and pinned SHA-256 TLS verification.
//! Replaces `openssl` CLI on Linux/macOS and PowerShell PFX generation on Windows.

use std::fs;
use std::path::Path;
use std::sync::Arc;

use rcgen::{CertifiedKey, KeyPair};
use ring::digest::{SHA256, digest};
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::{CryptoProvider, verify_tls12_signature, verify_tls13_signature};
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer, ServerName, UnixTime};
use rustls::{DigitallySignedStruct, Error as TlsError, SignatureScheme};
use thiserror::Error;
use twindesk_proto::sas::{ct_eq, hex_encode, norm_fingerprint};
use zeroize::Zeroizing;

#[derive(Debug, Error)]
pub enum IdentityError {
    #[error("certificate generation failed: {0}")]
    Rcgen(#[from] rcgen::Error),
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("invalid PEM/DER key material")]
    InvalidKey,
}

#[derive(Clone)]
pub struct NodeIdentity {
    pub cert_der: Vec<u8>,
    key_der: Zeroizing<Vec<u8>>,
    pub fingerprint: String,
}

impl NodeIdentity {
    pub fn generate(common_name: &str) -> Result<Self, IdentityError> {
        let mut params = rcgen::CertificateParams::new(vec!["twindesk.local".to_string()])?;
        params
            .distinguished_name
            .push(rcgen::DnType::CommonName, common_name);
        params.key_usages = vec![rcgen::KeyUsagePurpose::DigitalSignature];
        params.extended_key_usages = vec![rcgen::ExtendedKeyUsagePurpose::ServerAuth];
        let key_pair = KeyPair::generate()?;
        let cert = params.self_signed(&key_pair)?;
        let cert_der = cert.der().to_vec();
        let key_der = Zeroizing::new(key_pair.serialize_der());
        let fingerprint = cert_fingerprint(&cert_der);
        Ok(Self {
            cert_der,
            key_der,
            fingerprint,
        })
    }

    pub fn load_or_generate(dir: &Path, common_name: &str) -> Result<Self, IdentityError> {
        let cert_path = dir.join("node.crt.der");
        let key_path = dir.join("node.key.der");
        if cert_path.exists() && key_path.exists() {
            let cert_der = fs::read(&cert_path)?;
            let key_der = Zeroizing::new(fs::read(&key_path)?);
            let fingerprint = cert_fingerprint(&cert_der);
            return Ok(Self {
                cert_der,
                key_der,
                fingerprint,
            });
        }
        fs::create_dir_all(dir)?;
        let id = Self::generate(common_name)?;
        write_private(&cert_path, &id.cert_der)?;
        write_private(&key_path, &id.key_der)?;
        Ok(id)
    }

    pub fn cert_chain(&self) -> Vec<CertificateDer<'static>> {
        vec![CertificateDer::from(self.cert_der.clone())]
    }

    pub fn private_key(&self) -> PrivateKeyDer<'static> {
        PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from((*self.key_der).clone()))
    }
}

pub fn cert_fingerprint(cert_der: &[u8]) -> String {
    let d = digest(&SHA256, cert_der);
    hex_encode(d.as_ref())
}

fn write_private(path: &Path, data: &[u8]) -> std::io::Result<()> {
    let tmp = path.with_extension("tmp");
    fs::write(&tmp, data)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&tmp, fs::Permissions::from_mode(0o600))?;
    }
    fs::rename(tmp, path)
}

/// Rustls `ServerCertVerifier` pinning the peer certificate to an exact SHA-256 fingerprint
/// (or accepting any valid self-signed cert during interactive SAS pairing when `expected_fp` is `None`).
#[derive(Debug)]
pub struct PinnedCertVerifier {
    expected_fp: Option<String>,
    provider: Arc<CryptoProvider>,
}

/// Centralized `ring` crypto provider (deliberately avoids `aws-lc-rs` CMake/NASM cross-build overhead).
#[allow(deprecated)]
pub fn ring_provider() -> Arc<CryptoProvider> {
    Arc::new(rustls::crypto::ring::default_provider())
}

impl PinnedCertVerifier {
    pub fn pinned(fp: &str) -> Arc<Self> {
        Arc::new(Self {
            expected_fp: Some(norm_fingerprint(fp)),
            provider: ring_provider(),
        })
    }

    pub fn pairing_unpinned() -> Arc<Self> {
        Arc::new(Self {
            expected_fp: None,
            provider: ring_provider(),
        })
    }
}

impl ServerCertVerifier for PinnedCertVerifier {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, TlsError> {
        if let Some(ref want) = self.expected_fp {
            let actual = cert_fingerprint(end_entity.as_ref());
            if !ct_eq(actual.as_bytes(), want.as_bytes()) {
                return Err(TlsError::General(format!(
                    "peer certificate fingerprint mismatch (got {actual})"
                )));
            }
        }
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, TlsError> {
        verify_tls12_signature(
            message,
            cert,
            dss,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, TlsError> {
        verify_tls13_signature(
            message,
            cert,
            dss,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.provider
            .signature_verification_algorithms
            .supported_schemes()
    }
}

#[allow(dead_code)]
fn _assert_certified_key_unused(_: Option<CertifiedKey>) {}
