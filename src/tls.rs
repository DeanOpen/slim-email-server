//! The server's certificate. It makes its own at first start and keeps it for
//! good: links carry its fingerprint, and devices accept nothing else.

use crate::control::Control;
use anyhow::{Context, Result};
use comail_protocol::connect::Fingerprint;
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};
use std::path::PathBuf;
use std::sync::Arc;

pub struct Identity {
    chain: Vec<CertificateDer<'static>>,
    key: PrivateKeyDer<'static>,
    /// `None` for a certificate from an authority: those are replaced often.
    pub fingerprint: Option<Fingerprint>,
}

impl Identity {
    pub fn open(control: &Control, files: Option<&(PathBuf, PathBuf)>) -> Result<Identity> {
        if let Some((certificate, key)) = files {
            let chain: Vec<_> = CertificateDer::pem_file_iter(certificate)
                .and_then(Iterator::collect)
                .with_context(|| format!("can't read the certificate {}", certificate.display()))?;
            let key = PrivateKeyDer::from_pem_file(key)
                .with_context(|| format!("can't read the certificate's key {}", key.display()))?;
            return Ok(Identity { chain, key, fingerprint: None });
        }
        // Kept in the encrypted database, so a backup brings it along and
        // devices still know the server after a restore.
        let (certificate, key) = control.identity(|| {
            let key = rcgen::KeyPair::generate()?;
            let mut params = rcgen::CertificateParams::new(vec!["slim-email-server".to_string()])?;
            params.distinguished_name = rcgen::DistinguishedName::new();
            params.distinguished_name.push(rcgen::DnType::CommonName, "Slim Email server");
            Ok((params.self_signed(&key)?.der().to_vec(), key.serialize_der()))
        })?;
        Ok(Identity {
            fingerprint: Some(Fingerprint::from_digest(&crate::crypto::sha256(&certificate))),
            chain: vec![certificate.into()],
            key: PrivatePkcs8KeyDer::from(key).into(),
        })
    }

    pub fn acceptor(self) -> Result<tokio_rustls::TlsAcceptor> {
        let mut config = rustls::ServerConfig::builder_with_provider(provider())
            .with_protocol_versions(&[&rustls::version::TLS13])?
            .with_no_client_auth()
            .with_single_cert(self.chain, self.key)
            .context("the certificate and its key don't fit together")?;
        config.alpn_protocols = vec![b"http/1.1".to_vec()];
        Ok(Arc::new(config).into())
    }
}

fn provider() -> Arc<rustls::crypto::CryptoProvider> {
    Arc::new(rustls::crypto::ring::default_provider())
}

/// For public addresses: only certificates from `roots`.
pub fn client(roots: Arc<rustls::RootCertStore>) -> tokio_rustls::TlsConnector {
    let config = rustls::ClientConfig::builder_with_provider(provider())
        .with_safe_default_protocol_versions()
        .expect("the provider knows them")
        .with_root_certificates(roots)
        .with_no_client_auth();
    Arc::new(config).into()
}

/// The authorities that browsers and mail apps trust.
pub fn authorities() -> rustls::RootCertStore {
    rustls::RootCertStore { roots: webpki_roots::TLS_SERVER_ROOTS.to_vec() }
}

/// For the health check, which talks to this machine and sends no secret.
pub fn client_without_checks() -> Result<rustls::ClientConfig> {
    #[derive(Debug)]
    struct Anything(Arc<rustls::crypto::CryptoProvider>);

    use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
    use rustls::pki_types::{ServerName, UnixTime};
    use rustls::{DigitallySignedStruct, Error, SignatureScheme};

    impl ServerCertVerifier for Anything {
        fn verify_server_cert(
            &self,
            _: &CertificateDer,
            _: &[CertificateDer],
            _: &ServerName,
            _: &[u8],
            _: UnixTime,
        ) -> Result<ServerCertVerified, Error> {
            Ok(ServerCertVerified::assertion())
        }
        fn verify_tls12_signature(
            &self,
            _: &[u8],
            _: &CertificateDer,
            _: &DigitallySignedStruct,
        ) -> Result<HandshakeSignatureValid, Error> {
            Ok(HandshakeSignatureValid::assertion())
        }
        fn verify_tls13_signature(
            &self,
            _: &[u8],
            _: &CertificateDer,
            _: &DigitallySignedStruct,
        ) -> Result<HandshakeSignatureValid, Error> {
            Ok(HandshakeSignatureValid::assertion())
        }
        fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
            self.0.signature_verification_algorithms.supported_schemes()
        }
    }

    Ok(rustls::ClientConfig::builder_with_provider(provider())
        .with_protocol_versions(&[&rustls::version::TLS13])?
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(Anything(provider())))
        .with_no_client_auth())
}
