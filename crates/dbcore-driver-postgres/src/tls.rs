//! rustls integration for tokio-postgres.
//!
//! The modes follow libpq's `sslmode`:
//!
//! | Mode          | TLS                      | Certificate check            |
//! |---------------|--------------------------|------------------------------|
//! | `disable`     | never                    | -                            |
//! | `prefer`      | when the server offers it | none                        |
//! | `require`     | always                   | none                         |
//! | `verify-ca`   | always                   | chain, not the host name     |
//! | `verify-full` | always                   | chain and host name          |
//!
//! Chains verify against the operating system's trust store through
//! `rustls-platform-verifier`, so corporate CAs work without setup, unless
//! the profile names a CA file, which then replaces it.

use std::fs;
use std::future::Future;
use std::io;
use std::path::Path;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::task::{Context, Poll};

use dbcore_domain::{DbError, ErrorCode, TlsConfig, TlsMode};
use rustls::client::WebPkiServerVerifier;
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::{CryptoProvider, WebPkiSupportedAlgorithms};
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, PrivateKeyDer, ServerName, UnixTime};
use rustls::{
    CertificateError, ClientConfig, DigitallySignedStruct, RootCertStore, SignatureScheme,
};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio_postgres::Socket;
use tokio_postgres::tls::{ChannelBinding, MakeTlsConnect, TlsConnect, TlsStream};

/// The ring provider, shared by every connection.
pub(crate) fn provider() -> Arc<CryptoProvider> {
    Arc::new(rustls::crypto::ring::default_provider())
}

/// Makes TLS connections for one profile. Cloned into cancel requests so
/// they use the same settings as the session.
#[derive(Clone)]
pub(crate) struct RustlsConnect {
    config: Arc<ClientConfig>,
    tls_active: Arc<AtomicBool>,
}

impl std::fmt::Debug for RustlsConnect {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RustlsConnect").finish_non_exhaustive()
    }
}

impl RustlsConnect {
    /// Builds the client configuration for `tls`. With `disable`,
    /// tokio-postgres never calls the connector, so any configuration works.
    pub(crate) fn try_new(tls: &TlsConfig) -> Result<Self, DbError> {
        let provider = provider();
        let verifier: Arc<dyn ServerCertVerifier> = match tls.mode {
            TlsMode::Disable | TlsMode::Prefer | TlsMode::Require => Arc::new(
                AcceptAnyCertificate(provider.signature_verification_algorithms),
            ),
            TlsMode::VerifyCa => Arc::new(IgnoreHostName(chain_verifier(tls, &provider)?)),
            TlsMode::VerifyFull => chain_verifier(tls, &provider)?,
        };
        let builder = ClientConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .map_err(tls_error)?
            .dangerous()
            .with_custom_certificate_verifier(verifier);
        let config = if tls.mode == TlsMode::Disable {
            builder.with_no_client_auth()
        } else {
            match (&tls.client_cert_file, &tls.client_key_file) {
                (Some(cert), Some(key)) => builder
                    .with_client_auth_cert(load_certs(cert)?, load_key(key)?)
                    .map_err(tls_error)?,
                (None, None) => builder.with_no_client_auth(),
                _ => {
                    return Err(DbError::new(
                        ErrorCode::Tls,
                        "a client certificate needs both a certificate file and a key file",
                    ));
                }
            }
        };
        Ok(Self {
            config: Arc::new(config),
            tls_active: Arc::new(AtomicBool::new(false)),
        })
    }

    pub(crate) fn is_tls_active(&self) -> bool {
        self.tls_active.load(Ordering::Acquire)
    }
}

/// Verifies the chain (and host name) against the CA file or the platform.
fn chain_verifier(
    tls: &TlsConfig,
    provider: &Arc<CryptoProvider>,
) -> Result<Arc<dyn ServerCertVerifier>, DbError> {
    match &tls.ca_file {
        Some(path) => {
            let mut roots = RootCertStore::empty();
            for cert in load_certs(path)? {
                roots.add(cert).map_err(tls_error)?;
            }
            let verifier =
                WebPkiServerVerifier::builder_with_provider(Arc::new(roots), provider.clone())
                    .build()
                    .map_err(|err| {
                        DbError::new(ErrorCode::Tls, format!("invalid CA file: {err}"))
                    })?;
            Ok(verifier)
        }
        None => Ok(Arc::new(
            rustls_platform_verifier::Verifier::new(provider.clone()).map_err(tls_error)?,
        )),
    }
}

fn load_certs(path: &Path) -> Result<Vec<CertificateDer<'static>>, DbError> {
    let bytes = read(path)?;
    let certs = CertificateDer::pem_slice_iter(&bytes)
        .collect::<Result<Vec<_>, _>>()
        .map_err(|err| {
            DbError::new(
                ErrorCode::Tls,
                format!("cannot read certificates from {}: {err}", path.display()),
            )
        })?;
    if certs.is_empty() {
        return Err(DbError::new(
            ErrorCode::Tls,
            format!("{} contains no PEM certificates", path.display()),
        ));
    }
    Ok(certs)
}

fn load_key(path: &Path) -> Result<PrivateKeyDer<'static>, DbError> {
    let bytes = read(path)?;
    // The error never includes key material, only the parse failure.
    PrivateKeyDer::from_pem_slice(&bytes).map_err(|err| {
        DbError::new(
            ErrorCode::Tls,
            format!("cannot read a private key from {}: {err}", path.display()),
        )
    })
}

fn read(path: &Path) -> Result<Vec<u8>, DbError> {
    fs::read(path).map_err(|err| {
        DbError::new(
            ErrorCode::Tls,
            format!("cannot read {}: {err}", path.display()),
        )
    })
}

fn tls_error(err: rustls::Error) -> DbError {
    DbError::new(ErrorCode::Tls, err.to_string())
}

/// `prefer` and `require`: encryption without authentication, as in libpq.
/// Handshake signatures are still checked so the session key is bound to the
/// presented certificate.
#[derive(Debug)]
struct AcceptAnyCertificate(WebPkiSupportedAlgorithms);

impl ServerCertVerifier for AcceptAnyCertificate {
    fn verify_server_cert(
        &self,
        _end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls12_signature(message, cert, dss, &self.0)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(message, cert, dss, &self.0)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.0.supported_schemes()
    }
}

/// `verify-ca`: the chain must verify; a host name mismatch is accepted.
#[derive(Debug)]
struct IgnoreHostName(Arc<dyn ServerCertVerifier>);

impl ServerCertVerifier for IgnoreHostName {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        intermediates: &[CertificateDer<'_>],
        server_name: &ServerName<'_>,
        ocsp_response: &[u8],
        now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        match self
            .0
            .verify_server_cert(end_entity, intermediates, server_name, ocsp_response, now)
        {
            Err(rustls::Error::InvalidCertificate(
                CertificateError::NotValidForName | CertificateError::NotValidForNameContext { .. },
            )) => Ok(ServerCertVerified::assertion()),
            other => other,
        }
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        self.0.verify_tls12_signature(message, cert, dss)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        self.0.verify_tls13_signature(message, cert, dss)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.0.supported_verify_schemes()
    }
}

impl MakeTlsConnect<Socket> for RustlsConnect {
    type Stream = RustlsStream;
    type TlsConnect = RustlsConnectOne;
    type Error = io::Error;

    fn make_tls_connect(&mut self, domain: &str) -> Result<Self::TlsConnect, Self::Error> {
        let name = ServerName::try_from(domain.to_owned())
            .map_err(|err| io::Error::new(io::ErrorKind::InvalidInput, err))?;
        Ok(RustlsConnectOne {
            config: self.config.clone(),
            name,
            tls_active: self.tls_active.clone(),
        })
    }
}

pub(crate) struct RustlsConnectOne {
    config: Arc<ClientConfig>,
    name: ServerName<'static>,
    tls_active: Arc<AtomicBool>,
}

impl TlsConnect<Socket> for RustlsConnectOne {
    type Stream = RustlsStream;
    type Error = io::Error;
    type Future = Pin<Box<dyn Future<Output = io::Result<RustlsStream>> + Send>>;

    fn connect(self, stream: Socket) -> Self::Future {
        Box::pin(async move {
            let stream = tokio_rustls::TlsConnector::from(self.config)
                .connect(self.name, stream)
                .await?;
            self.tls_active.store(true, Ordering::Release);
            Ok(RustlsStream(stream))
        })
    }
}

pub(crate) struct RustlsStream(tokio_rustls::client::TlsStream<Socket>);

impl TlsStream for RustlsStream {
    /// No channel binding: SCRAM then authenticates without `-PLUS`, as libpq
    /// does when binding is unavailable.
    fn channel_binding(&self) -> ChannelBinding {
        ChannelBinding::none()
    }
}

impl AsyncRead for RustlsStream {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.0).poll_read(cx, buf)
    }
}

impl AsyncWrite for RustlsStream {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.0).poll_write(cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.0).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.0).poll_shutdown(cx)
    }
}
