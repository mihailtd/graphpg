//! Connections to PostgreSQL: the connection string's `sslmode` and `sslrootcert`, with the
//! meaning they have for `psql`.
//!
//! | `sslmode` | |
//! | :--- | :--- |
//! | `disable` | never encrypted |
//! | `prefer` (default), `allow` | encrypted when the server offers it; the certificate is not checked |
//! | `require` | always encrypted; the certificate is checked only when `sslrootcert` is set |
//! | `verify-ca` | and the certificate comes from a trusted authority |
//! | `verify-full` | and is that of the host connected to |
//!
//! Trusted are the authorities in the file `sslrootcert`, else those of the system.
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::client::{verify_server_name, WebPkiServerVerifier};
use rustls::crypto::{aws_lc_rs, CryptoProvider};
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::server::ParsedCertificate;
use rustls::{
    CertificateError, ClientConfig, DigitallySignedStruct, Error as TlsError, RootCertStore,
    SignatureScheme,
};
use std::future::Future;
use std::io;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio_postgres::tls::{ChannelBinding, MakeTlsConnect, TlsConnect};
use tokio_postgres::Socket;

pub type Error = Box<dyn std::error::Error + Send + Sync>;

/// How the server's certificate is checked.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Check {
    Nothing,
    Authority,
    AuthorityAndHost,
}

/// A connection string without what tokio-postgres does not know, and how to encrypt.
pub(crate) struct Target {
    pub url: String,
    pub tls: Tls,
}

impl Target {
    pub fn parse(url: &str) -> Result<Self, Error> {
        let (rest, mut options) = take_options(url);
        let root = options.pop().flatten().filter(|file| !file.is_empty());
        let mode = options.pop().flatten();
        let system = root.as_deref() == Some("system");
        let root = root.filter(|_| !system);
        let (sslmode, check) = match mode.as_deref().unwrap_or("prefer") {
            // As in libpq: the system's authorities sign for anyone, so the host counts
            "require" | "verify-ca" | "verify-full" if system => {
                ("require", Check::AuthorityAndHost)
            }
            "disable" => ("disable", Check::Nothing),
            "prefer" | "allow" => ("prefer", Check::Nothing),
            "require" if root.is_none() => ("require", Check::Nothing),
            "require" | "verify-ca" => ("require", Check::Authority),
            "verify-full" => ("require", Check::AuthorityAndHost),
            other => {
                return Err(format!(
                    "sslmode `{other}`: use disable, prefer, require, verify-ca or verify-full"
                )
                .into())
            }
        };
        let config: tokio_postgres::Config = rest.parse()?;
        // An address without a name cannot be asked for TLS by tokio-postgres
        let nameless = config.get_hosts().is_empty() && !config.get_hostaddrs().is_empty();
        let sslmode = match sslmode {
            "prefer" if nameless => "disable",
            mode => mode,
        };
        Ok(Self {
            url: with_sslmode(&rest, sslmode),
            tls: Tls::new(check, root.as_deref())?,
        })
    }
}

/// Connects outside the pool, for the connections that listen.
pub async fn connect(
    url: &str,
) -> Result<
    (
        tokio_postgres::Client,
        tokio_postgres::Connection<Socket, TlsStream<Socket>>,
    ),
    Error,
> {
    let target = Target::parse(url)?;
    Ok(tokio_postgres::connect(&target.url, target.tls).await?)
}

/// Whether the string is a URL, not `key=value` pairs.
fn is_url(text: &str) -> bool {
    text.starts_with("postgres://") || text.starts_with("postgresql://")
}

/// `text` without its `sslmode` and `sslrootcert`, and their values.
fn take_options(text: &str) -> (String, Vec<Option<String>>) {
    const NAMES: [&str; 2] = ["sslmode", "sslrootcert"];
    let mut values = vec![None; NAMES.len()];
    if is_url(text) {
        let Some((base, query)) = text.split_once('?') else {
            return (text.to_string(), values);
        };
        let kept: Vec<&str> = query
            .split('&')
            .filter(|pair| {
                let (name, value) = pair.split_once('=').unwrap_or((pair, ""));
                let Some(at) = NAMES.iter().position(|known| *known == name) else {
                    return !pair.is_empty();
                };
                let value = percent_encoding::percent_decode_str(value).decode_utf8_lossy();
                values[at] = Some(value.into_owned());
                false
            })
            .collect();
        let rest = if kept.is_empty() {
            base.to_string()
        } else {
            format!("{base}?{}", kept.join("&"))
        };
        return (rest, values);
    }
    let pair = regex::Regex::new(r"(\w+)\s*=\s*('(?:[^'\\]|\\.)*'|(?:[^\s\\]|\\.)*)")
        .expect("a valid pattern");
    let mut kept = Vec::new();
    for found in pair.captures_iter(text) {
        match NAMES.iter().position(|known| *known == &found[1]) {
            Some(at) => {
                let value = found[2].trim_matches('\'');
                values[at] = Some(value.replace("\\'", "'").replace("\\\\", "\\"));
            }
            None => kept.push(found[0].to_string()),
        }
    }
    (kept.join(" "), values)
}

fn with_sslmode(text: &str, mode: &str) -> String {
    let separator = match (is_url(text), text.contains('?')) {
        (true, true) => "&",
        (true, false) => "?",
        (false, _) => " ",
    };
    format!("{text}{separator}sslmode={mode}")
}

/// TLS for tokio-postgres.
#[derive(Clone)]
pub struct Tls(Arc<ClientConfig>);

impl Tls {
    fn new(check: Check, root: Option<&str>) -> Result<Self, Error> {
        let provider = Arc::new(aws_lc_rs::default_provider());
        let verifier: Arc<dyn ServerCertVerifier> = if check == Check::Nothing {
            Arc::new(AnyCertificate(provider.clone()))
        } else {
            let (roots, pinned) = authorities(root)?;
            let roots = Arc::new(roots);
            Arc::new(Trusted {
                known: WebPkiServerVerifier::builder_with_provider(roots, provider.clone())
                    .build()?,
                pinned,
                host: check == Check::AuthorityAndHost,
            })
        };
        let config = ClientConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()?
            .dangerous()
            .with_custom_certificate_verifier(verifier)
            .with_no_client_auth();
        Ok(Self(Arc::new(config)))
    }
}

type Certificates = Vec<CertificateDer<'static>>;

/// The certificate authorities of `file` with its certificates, else those of the system.
fn authorities(file: Option<&str>) -> Result<(RootCertStore, Certificates), Error> {
    let mut pinned = Vec::new();
    let mut store = RootCertStore::empty();
    match file {
        Some(file) => {
            let wrong = |err: &dyn std::fmt::Display| format!("sslrootcert `{file}`: {err}");
            let certificates = CertificateDer::pem_file_iter(file).map_err(|err| wrong(&err))?;
            for certificate in certificates {
                let certificate = certificate.map_err(|err| wrong(&err))?;
                store.add(certificate.clone()).map_err(|err| wrong(&err))?;
                pinned.push(certificate);
            }
            if store.is_empty() {
                return Err(wrong(&"has no certificate").into());
            }
        }
        None => {
            store.add_parsable_certificates(rustls_native_certs::load_native_certs().certs);
            if store.is_empty() {
                return Err(
                    "the system has no certificate authorities: set sslrootcert to a file".into(),
                );
            }
        }
    }
    Ok((store, pinned))
}

/// Accepts every certificate: encryption alone, against who only listens.
#[derive(Debug)]
struct AnyCertificate(Arc<CryptoProvider>);

impl ServerCertVerifier for AnyCertificate {
    fn verify_server_cert(
        &self,
        _: &CertificateDer<'_>,
        _: &[CertificateDer<'_>],
        _: &ServerName<'_>,
        _: &[u8],
        _: UnixTime,
    ) -> Result<ServerCertVerified, TlsError> {
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, TlsError> {
        let known = &self.0.signature_verification_algorithms;
        rustls::crypto::verify_tls12_signature(message, cert, dss, known)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, TlsError> {
        let known = &self.0.signature_verification_algorithms;
        rustls::crypto::verify_tls13_signature(message, cert, dss, known)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.0.signature_verification_algorithms.supported_schemes()
    }
}

/// Accepts a certificate of a trusted authority, as libpq does.
#[derive(Debug)]
struct Trusted {
    known: Arc<WebPkiServerVerifier>,
    /// The certificates of `sslrootcert`. One that a server signed itself is its own authority,
    /// which rustls does not take.
    pinned: Certificates,
    /// Whether it must be for the host.
    host: bool,
}

impl ServerCertVerifier for Trusted {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        intermediates: &[CertificateDer<'_>],
        server_name: &ServerName<'_>,
        ocsp_response: &[u8],
        now: UnixTime,
    ) -> Result<ServerCertVerified, TlsError> {
        if self.pinned.iter().any(|known| known == end_entity) {
            if self.host {
                verify_server_name(&ParsedCertificate::try_from(end_entity)?, server_name)?;
            }
            return Ok(ServerCertVerified::assertion());
        }
        let result = self.known.verify_server_cert(
            end_entity,
            intermediates,
            server_name,
            ocsp_response,
            now,
        );
        match result {
            // The name is compared last, once the authority is known
            Err(TlsError::InvalidCertificate(
                CertificateError::NotValidForName | CertificateError::NotValidForNameContext { .. },
            )) if !self.host => Ok(ServerCertVerified::assertion()),
            result => result,
        }
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, TlsError> {
        self.known.verify_tls12_signature(message, cert, dss)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, TlsError> {
        self.known.verify_tls13_signature(message, cert, dss)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.known.supported_verify_schemes()
    }
}

/// TLS to one host.
pub struct TlsTo {
    config: Arc<ClientConfig>,
    host: ServerName<'static>,
}

impl<S> MakeTlsConnect<S> for Tls
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    type Stream = TlsStream<S>;
    type TlsConnect = TlsTo;
    type Error = Error;

    fn make_tls_connect(&mut self, host: &str) -> Result<TlsTo, Error> {
        // The path of a Unix socket is no name, and has no TLS either
        let host = ServerName::try_from(host.to_string()).unwrap_or(ServerName::IpAddress(
            std::net::Ipv4Addr::UNSPECIFIED.into(),
        ));
        Ok(TlsTo {
            config: self.0.clone(),
            host,
        })
    }
}

impl<S> TlsConnect<S> for TlsTo
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    type Stream = TlsStream<S>;
    type Error = io::Error;
    type Future = Pin<Box<dyn Future<Output = io::Result<TlsStream<S>>> + Send>>;

    fn connect(self, stream: S) -> Self::Future {
        let connector = tokio_rustls::TlsConnector::from(self.config);
        Box::pin(async move { Ok(TlsStream(connector.connect(self.host, stream).await?)) })
    }
}

/// An encrypted connection.
pub struct TlsStream<S>(tokio_rustls::client::TlsStream<S>);

impl<S: AsyncRead + AsyncWrite + Unpin> tokio_postgres::tls::TlsStream for TlsStream<S> {
    fn channel_binding(&self) -> ChannelBinding {
        ChannelBinding::none()
    }
}

impl<S: AsyncRead + AsyncWrite + Unpin> AsyncRead for TlsStream<S> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.0).poll_read(cx, buf)
    }
}

impl<S: AsyncRead + AsyncWrite + Unpin> AsyncWrite for TlsStream<S> {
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn options_of_tls_are_taken_out() {
        for (text, rest, mode, root) in [
            ("postgres://u:p@h/d", "postgres://u:p@h/d", None, None),
            (
                "postgres://u:p@h/d?sslmode=verify-full&sslrootcert=%2Fetc%2Fca.pem&connect_timeout=5",
                "postgres://u:p@h/d?connect_timeout=5",
                Some("verify-full"),
                Some("/etc/ca.pem"),
            ),
            (
                "host=h password='a sslmode=x' sslmode=verify-ca sslrootcert='/my certs/ca.pem' dbname=d",
                "host=h password='a sslmode=x' dbname=d",
                Some("verify-ca"),
                Some("/my certs/ca.pem"),
            ),
        ] {
            let (kept, values) = take_options(text);
            assert_eq!(kept, rest);
            assert_eq!(values, [mode.map(String::from), root.map(String::from)]);
        }
    }

    #[test]
    fn modes_are_those_of_libpq() {
        let mode = |url: &str| Target::parse(url).map(|t| t.url).map_err(|e| e.to_string());
        assert_eq!(
            mode("postgres://h/d").unwrap(),
            "postgres://h/d?sslmode=prefer"
        );
        assert_eq!(
            mode("host=h sslmode=allow").unwrap(),
            "host=h sslmode=prefer"
        );
        assert_eq!(
            mode("postgres://h/d?sslmode=require&connect_timeout=5").unwrap(),
            "postgres://h/d?connect_timeout=5&sslmode=require"
        );
        assert_eq!(
            mode("hostaddr=10.0.0.1").unwrap(),
            "hostaddr=10.0.0.1 sslmode=disable"
        );
        assert!(mode("postgres://h/d?sslmode=always")
            .unwrap_err()
            .contains("verify-full"));
        let missing = mode("postgres://h/d?sslmode=verify-ca&sslrootcert=/no/such.pem");
        assert!(missing.unwrap_err().contains("/no/such.pem"));
    }

    /// A server with TLS and a certificate for `db.test`, which hangs up once it is encrypted;
    /// `None` when the client did not get so far.
    async fn reached(url: &str, server: rustls::ServerConfig) -> Option<()> {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(server));
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut request = [0; 8];
            stream.read_exact(&mut request).await.unwrap();
            assert_eq!(request[4..], 80877103_u32.to_be_bytes(), "asks for TLS");
            stream.write_all(b"S").await.unwrap();
            let mut stream = acceptor.accept(stream).await.ok()?;
            // The startup message comes encrypted, once the client trusts the server
            let mut length = [0; 4];
            stream.read_exact(&mut length).await.ok().map(|_| ())
        });
        let url = url.replace("PORT", &port.to_string());
        assert!(connect(&url).await.is_err(), "the server hangs up");
        server.await.unwrap()
    }

    #[tokio::test]
    async fn certificates_are_checked_as_asked() {
        use rcgen::{BasicConstraints, CertificateParams, IsCa, Issuer, KeyPair};
        let authority = |name: &str| {
            let mut params = CertificateParams::new(vec![name.to_string()]).unwrap();
            params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
            let key = KeyPair::generate().unwrap();
            let certificate = params.self_signed(&key).unwrap();
            (certificate.pem(), Issuer::new(params, key))
        };
        let (known, issuer) = authority("known.test");
        let (other, _) = authority("other.test");
        let key = KeyPair::generate().unwrap();
        let certificate = CertificateParams::new(vec!["localhost".to_string()])
            .unwrap()
            .signed_by(&key, &issuer)
            .unwrap();
        let own_key = KeyPair::generate().unwrap();
        let mut own = CertificateParams::new(vec!["localhost".to_string()]).unwrap();
        own.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
        let own = own.self_signed(&own_key).unwrap();
        let server = |certificate: &rcgen::Certificate, key: &KeyPair| {
            rustls::ServerConfig::builder_with_provider(Arc::new(aws_lc_rs::default_provider()))
                .with_safe_default_protocol_versions()
                .unwrap()
                .with_no_client_auth()
                .with_single_cert(
                    vec![certificate.der().clone()],
                    rustls::pki_types::PrivateKeyDer::try_from(key.serialize_der()).unwrap(),
                )
                .unwrap()
        };
        let file = |name: &str, text: &str| {
            let name = format!("graphpg-{}-{name}.pem", std::process::id());
            let path = std::env::temp_dir().join(name);
            std::fs::write(&path, text).unwrap();
            path.display().to_string()
        };
        let (known, other) = (file("known", &known), file("other", &other));
        for (host, options, trusted) in [
            ("localhost", String::new(), true),
            ("localhost", "?sslmode=require".into(), true),
            (
                "localhost",
                format!("?sslmode=require&sslrootcert={other}"),
                false,
            ),
            (
                "localhost",
                format!("?sslmode=verify-ca&sslrootcert={known}"),
                true,
            ),
            (
                "127.0.0.1",
                format!("?sslmode=verify-ca&sslrootcert={known}"),
                true,
            ),
            (
                "localhost",
                format!("?sslmode=verify-ca&sslrootcert={other}"),
                false,
            ),
            (
                "localhost",
                format!("?sslmode=verify-full&sslrootcert={known}"),
                true,
            ),
            (
                "127.0.0.1",
                format!("?sslmode=verify-full&sslrootcert={known}"),
                false,
            ),
            ("localhost", "?sslmode=verify-full".into(), false),
        ] {
            let url = format!("postgres://u:p@{host}:PORT/d{options}");
            let reached = reached(&url, server(&certificate, &key)).await;
            assert_eq!(reached.is_some(), trusted, "{url}");
        }
        // A certificate that the server signed itself, as many have it
        let pinned = file("own", &own.pem());
        for (host, mode, root, trusted) in [
            ("localhost", "verify-full", &pinned, true),
            ("127.0.0.1", "verify-full", &pinned, false),
            ("127.0.0.1", "verify-ca", &pinned, true),
            ("localhost", "verify-ca", &known, false),
        ] {
            let url = format!("postgres://u:p@{host}:PORT/d?sslmode={mode}&sslrootcert={root}");
            let reached = reached(&url, server(&own, &own_key)).await;
            assert_eq!(reached.is_some(), trusted, "{url}");
        }
        let _ = std::fs::remove_file(pinned);
        let _ = (std::fs::remove_file(known), std::fs::remove_file(other));
    }
}
