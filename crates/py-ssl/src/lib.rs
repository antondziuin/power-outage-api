//! CPython's `ssl` contexts as httpx 0.28 makes them, over rustls, for the unit crates that
//! port provider clients (http-client-rs).
//!
//! Not a unit of the original: a support crate (rust/notes/unit-playbook.md, section 6). It holds
//! httpx's `create_ssl_context(verify, cert, trust_env)`: `ssl.create_default_context` with
//! certifi's bundle (webpki-roots here), `cafile` or `capath`, the `SSL_CERT_FILE` /
//! `SSL_CERT_DIR` environment, `verify=False`, `load_cert_chain`, what `cert_store_stats()`
//! reports, and CPython 3.13's error texts on Windows (`_ssl.c` line numbers included).
//!
//! `tests/fixtures/cpython.json` (`python rust/py-ssl/make_fixtures.py`) holds what httpx 0.28.1
//! on CPython 3.13 makes for each case; `tests/ssl.rs` compares.

#![forbid(unsafe_code)]

use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};

use py_value::PyError;
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, PrivateKeyDer};

/// Where a context reads the environment (`os.environ.get`).
pub type Env = Arc<dyn Fn(&str) -> Option<String> + Send + Sync>;

/// The process's environment.
pub fn process_env() -> Env {
    Arc::new(|name: &str| std::env::var(name).ok())
}

#[derive(Debug)]
struct NoVerify(Arc<rustls::crypto::CryptoProvider>);

impl rustls::client::danger::ServerCertVerifier for NoVerify {
    fn verify_server_cert(
        &self,
        _: &CertificateDer<'_>,
        _: &[CertificateDer<'_>],
        _: &rustls::pki_types::ServerName<'_>,
        _: &[u8],
        _: rustls::pki_types::UnixTime,
    ) -> Result<rustls::client::danger::ServerCertVerified, rustls::Error> {
        Ok(rustls::client::danger::ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        let algorithms = &self.0.signature_verification_algorithms;
        rustls::crypto::verify_tls12_signature(message, cert, dss, algorithms)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        let algorithms = &self.0.signature_verification_algorithms;
        rustls::crypto::verify_tls13_signature(message, cert, dss, algorithms)
    }

    fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
        self.0.signature_verification_algorithms.supported_schemes()
    }
}

/// `ssl.CERT_NONE` / `ssl.CERT_REQUIRED`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VerifyMode {
    None = 0,
    Required = 2,
}

/// Where the trusted certificates of a context come from.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Roots {
    /// certifi's bundle (`cafile=certifi.where()`): the Mozilla roots of webpki-roots here.
    Certifi,
    /// A `cafile`, with the number of its CA certificates (`cert_store_stats()["x509_ca"]`); every
    /// certificate of the file is trusted.
    File(usize),
    /// A `capath` folder, which OpenSSL reads lazily (its stats stay 0): the files named as
    /// `c_rehash` names them (`<8 hex digits>.<n>`) are read when the context is made.
    Directory(PathBuf),
    /// `verify=False`: nothing is trusted or checked.
    Nothing,
}

/// An `ssl.SSLContext` (`PROTOCOL_TLS_CLIENT`): rustls's `ClientConfig` (HTTP/1.1 ALPN, as
/// httpcore sets it) and what CPython's context reports.
#[derive(Clone)]
pub struct SslContext {
    pub verify_mode: VerifyMode,
    pub check_hostname: bool,
    pub roots: Roots,
    /// `load_cert_chain` was called.
    pub client_cert: bool,
    /// The certificates read for [`Roots::File`] and [`Roots::Directory`].
    trusted: Option<Arc<Vec<CertificateDer<'static>>>>,
    config: Arc<rustls::ClientConfig>,
}

impl SslContext {
    pub fn client_config(&self) -> Arc<rustls::ClientConfig> {
        self.config.clone()
    }

    /// `ssl.create_default_context(cafile=...)` with the certificates of `pem`.
    pub fn from_pem(pem: &[u8]) -> Result<SslContext, PyError> {
        let certs = pem_certs(pem)?;
        context(Roots::File(ca_count(&certs)), Some(certs), None)
    }
}

/// The `verify` argument.
#[derive(Clone)]
pub enum VerifyArg {
    /// `True` / `False`.
    Bool(bool),
    /// A CA bundle file or a `capath` folder (httpx's deprecated `verify=<str>`).
    Path(PathBuf),
    /// A prepared context.
    Context(SslContext),
}

/// The `cert` argument: `certfile`, or `(certfile, keyfile[, password])`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CertArg {
    pub certfile: PathBuf,
    pub keyfile: Option<PathBuf>,
    pub password: Option<String>,
}

fn file_not_found() -> PyError {
    PyError::new("FileNotFoundError", "[Errno 2] No such file or directory")
}

fn pem_lib(line: u32) -> PyError {
    PyError::new("SSLError", format!("[SSL] PEM lib (_ssl.c:{line})"))
}

fn read(path: &Path) -> Result<Vec<u8>, PyError> {
    std::fs::read(path).map_err(|e| match e.kind() {
        std::io::ErrorKind::NotFound => file_not_found(),
        _ => py_os_error(&e),
    })
}

fn py_os_error(e: &std::io::Error) -> PyError {
    let class = match e.kind() {
        std::io::ErrorKind::PermissionDenied => "PermissionError",
        _ => "OSError",
    };
    PyError::new(class, e.to_string())
}

fn pem_certs(pem: &[u8]) -> Result<Vec<CertificateDer<'static>>, PyError> {
    let certs: Vec<_> = CertificateDer::pem_slice_iter(pem)
        .filter_map(Result::ok)
        .collect();
    if certs.is_empty() {
        return Err(PyError::new(
            "SSLError",
            "[X509: NO_CERTIFICATE_OR_CRL_FOUND] no certificate or crl found (_ssl.c:4353)",
        ));
    }
    Ok(certs)
}

/// How many of `certs` are CA certificates: a basicConstraints extension with `cA` true.
fn ca_count(certs: &[CertificateDer<'_>]) -> usize {
    // id-ce-basicConstraints (2.5.29.19), then an optional `critical` BOOLEAN, then the OCTET
    // STRING holding `SEQUENCE { cA BOOLEAN, ... }`.
    const OID: [u8; 5] = [0x06, 0x03, 0x55, 0x1d, 0x13];
    let is_ca = |der: &[u8]| {
        let Some(at) = der.windows(OID.len()).position(|w| w == OID) else {
            return false;
        };
        let mut rest = &der[at + OID.len()..];
        if rest.starts_with(&[0x01, 0x01]) && rest.len() >= 3 {
            rest = &rest[3..];
        }
        matches!(rest, [0x04, _, 0x30, _, 0x01, 0x01, flag, ..] if *flag != 0)
    };
    certs.iter().filter(|c| is_ca(c.as_ref())).count()
}

/// The certificates of a `capath` folder, by the file names `c_rehash` writes.
fn directory_certs(path: &Path) -> Vec<CertificateDer<'static>> {
    let hashed = |name: &str| {
        name.split_once('.').is_some_and(|(hash, n)| {
            hash.len() == 8
                && hash.bytes().all(|b| b.is_ascii_hexdigit())
                && !n.is_empty()
                && n.bytes().all(|b| b.is_ascii_digit())
        })
    };
    let Ok(entries) = std::fs::read_dir(path) else {
        return Vec::new();
    };
    let mut certs = Vec::new();
    for entry in entries.flatten() {
        if entry.file_name().to_str().is_some_and(hashed)
            && let Ok(pem) = std::fs::read(entry.path())
        {
            certs.extend(CertificateDer::pem_slice_iter(&pem).filter_map(Result::ok));
        }
    }
    certs
}

type ClientAuth = (Vec<CertificateDer<'static>>, PrivateKeyDer<'static>);

/// `ctx.load_cert_chain(certfile, keyfile, password)`.
fn cert_chain(cert: &CertArg) -> Result<ClientAuth, PyError> {
    let pem = read(&cert.certfile)?;
    let chain: Vec<_> = CertificateDer::pem_slice_iter(&pem)
        .filter_map(Result::ok)
        .collect();
    if chain.is_empty() {
        return Err(pem_lib(4100));
    }
    let key_pem = match &cert.keyfile {
        Some(keyfile) => read(keyfile)?,
        None => pem,
    };
    // `password` only decrypts an encrypted key, which is not supported here (PEM lib error).
    let key = PrivateKeyDer::from_pem_slice(&key_pem).map_err(|_| pem_lib(4121))?;
    Ok((chain, key))
}

static DEFAULT_CERTIFI_CONFIG: OnceLock<Arc<rustls::ClientConfig>> = OnceLock::new();
static DEFAULT_INSECURE_CONFIG: OnceLock<Arc<rustls::ClientConfig>> = OnceLock::new();

fn build_client_config(
    verify: bool,
    trusted: Option<&[CertificateDer<'static>]>,
    client: Option<ClientAuth>,
) -> Result<Arc<rustls::ClientConfig>, PyError> {
    #[allow(deprecated)]
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let provider_for_verify = provider.clone();
    let tls_error = |e: rustls::Error| PyError::new("SSLError", e.to_string());
    let builder = rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(tls_error)?;
    let builder = if verify {
        let mut store = rustls::RootCertStore::empty();
        match trusted {
            Some(certs) => {
                store.add_parsable_certificates(certs.iter().cloned());
            }
            None => store.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned()),
        }
        builder.with_root_certificates(store)
    } else {
        builder
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(NoVerify(provider_for_verify)))
    };
    let mut config = match client {
        Some((chain, key)) => builder.with_client_auth_cert(chain, key).map_err(|_| {
            PyError::new(
                "SSLError",
                "[X509: KEY_VALUES_MISMATCH] key values mismatch (_ssl.c:4121)",
            )
        })?,
        None => builder.with_no_client_auth(),
    };
    config.alpn_protocols = vec![b"http/1.1".to_vec()];
    Ok(Arc::new(config))
}

fn context(
    roots: Roots,
    certs: Option<Vec<CertificateDer<'static>>>,
    client: Option<ClientAuth>,
) -> Result<SslContext, PyError> {
    let verify = roots != Roots::Nothing;
    let client_cert = client.is_some();
    let trusted = certs.map(Arc::new);
    let config = if client.is_none() && trusted.is_none() {
        match roots {
            Roots::Certifi => {
                if let Some(cached) = DEFAULT_CERTIFI_CONFIG.get() {
                    Arc::clone(cached)
                } else {
                    let built = build_client_config(true, None, None)?;
                    Arc::clone(DEFAULT_CERTIFI_CONFIG.get_or_init(|| built))
                }
            }
            Roots::Nothing => {
                if let Some(cached) = DEFAULT_INSECURE_CONFIG.get() {
                    Arc::clone(cached)
                } else {
                    let built = build_client_config(false, None, None)?;
                    Arc::clone(DEFAULT_INSECURE_CONFIG.get_or_init(|| built))
                }
            }
            _ => build_client_config(verify, trusted.as_deref().map(Vec::as_slice), client)?,
        }
    } else {
        build_client_config(verify, trusted.as_deref().map(Vec::as_slice), client)?
    };
    Ok(SslContext {
        verify_mode: if verify {
            VerifyMode::Required
        } else {
            VerifyMode::None
        },
        check_hostname: verify,
        roots,
        client_cert,
        trusted,
        config,
    })
}

/// `ssl.create_default_context(cafile=...)` / `(capath=...)`.
pub fn default_context(
    cafile: Option<&Path>,
    capath: Option<&Path>,
) -> Result<SslContext, PyError> {
    if let Some(cafile) = cafile {
        let certs = pem_certs(&read(cafile)?)?;
        return context(Roots::File(ca_count(&certs)), Some(certs), None);
    }
    if let Some(capath) = capath {
        let certs = directory_certs(capath);
        return context(Roots::Directory(capath.to_path_buf()), Some(certs), None);
    }
    context(Roots::Certifi, None, None)
}

/// httpx's `create_ssl_context(verify, cert, trust_env)`, the environment read through `env`.
pub fn create_ssl_context(
    verify: VerifyArg,
    cert: Option<&CertArg>,
    trust_env: bool,
    env: &dyn Fn(&str) -> Option<String>,
) -> Result<SslContext, PyError> {
    let set = |name: &str| env(name).filter(|v| !v.is_empty()).map(PathBuf::from);
    let ctx = match verify {
        VerifyArg::Bool(true) => {
            if let Some(file) = set("SSL_CERT_FILE").filter(|_| trust_env) {
                default_context(Some(&file), None)?
            } else if let Some(dir) = set("SSL_CERT_DIR").filter(|_| trust_env) {
                default_context(None, Some(&dir))?
            } else {
                default_context(None, None)?
            }
        }
        VerifyArg::Bool(false) => context(Roots::Nothing, None, None)?,
        VerifyArg::Path(path) => {
            if path.is_dir() {
                default_context(None, Some(&path))?
            } else {
                default_context(Some(&path), None)?
            }
        }
        VerifyArg::Context(ctx) => ctx,
    };
    let Some(cert) = cert else {
        return Ok(ctx);
    };
    let client = cert_chain(cert)?;
    let certs = ctx.trusted.as_deref().cloned();
    context(ctx.roots.clone(), certs, Some(client))
}
