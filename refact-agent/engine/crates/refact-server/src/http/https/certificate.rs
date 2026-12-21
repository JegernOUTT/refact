use std::fs;
use std::io::{self, Write};
use std::path::Path;
use std::sync::Arc;

use axum::body::Bytes;
use rcgen::{
    BasicConstraints, CertificateParams, CidrSubnet, DnType, ExtendedKeyUsagePurpose,
    GeneralSubtree, IsCa, Issuer, KeyPair, KeyUsagePurpose, NameConstraints, PublicKeyData,
};
use sha2::{Digest, Sha256};
use time::{Duration, OffsetDateTime};
use tokio_rustls::rustls::{self, pki_types::PrivatePkcs8KeyDer};
use tokio_rustls::TlsAcceptor;

use crate::host::lock;

const CA: &str = "ca.der";
const KEY: &str = "ca.key";
const PASSWORD: &str = "owner-password";

type Result<T> = std::result::Result<T, Box<dyn std::error::Error + Send + Sync>>;

pub(super) fn private_file(path: &Path) -> io::Result<bool> {
    let metadata = match path.symlink_metadata() {
        Ok(metadata) => metadata,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(e),
    };
    if !metadata.is_file() {
        return Err(io::Error::other(format!(
            "expected a regular file: {}",
            path.display()
        )));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if metadata.uid() != unsafe { libc::geteuid() }
            || metadata.mode() & 0o077 != 0
            || metadata.nlink() != 1
        {
            return Err(io::Error::other(format!(
                "expected a private, single-link file (0600): {}",
                path.display()
            )));
        }
    }
    Ok(true)
}

fn write_new(dir: &Path, name: &str, bytes: &[u8]) -> Result<()> {
    let mut temp = tempfile::NamedTempFile::new_in(dir)?;
    temp.write_all(bytes)?;
    temp.as_file().sync_all()?;
    temp.persist_noclobber(dir.join(name))?;
    Ok(())
}

fn create_ca(dir: &Path) -> Result<()> {
    let key = KeyPair::generate()?;
    let mut params = CertificateParams::default();
    params
        .distinguished_name
        .push(DnType::CommonName, "Refact Local CA");
    params.is_ca = IsCa::Ca(BasicConstraints::Constrained(0));
    params.key_usages = vec![KeyUsagePurpose::KeyCertSign, KeyUsagePurpose::CrlSign];
    params.name_constraints = Some(NameConstraints {
        permitted_subtrees: vec![
            GeneralSubtree::DnsName("local".into()),
            GeneralSubtree::DnsName("localhost".into()),
            GeneralSubtree::IpAddress(CidrSubnet::from_addr_prefix(
                std::net::Ipv4Addr::LOCALHOST.into(),
                32,
            )),
            GeneralSubtree::IpAddress(CidrSubnet::from_addr_prefix(
                std::net::Ipv6Addr::LOCALHOST.into(),
                128,
            )),
        ],
        excluded_subtrees: vec![],
    });
    let now = OffsetDateTime::now_utc();
    params.not_before = now - Duration::days(1);
    params.not_after = now + Duration::days(3650);
    let cert = params.self_signed(&key)?;
    write_new(dir, KEY, key.serialized_der())?;
    write_new(dir, CA, cert.der())
}

pub(super) struct Material {
    pub acceptor: TlsAcceptor,
    pub ca: Bytes,
    pub password: Option<Arc<str>>,
    pub expires_at_ms: u64,
}

pub(super) fn load(dir: &Path, hostname: &str, standalone: bool) -> Result<Material> {
    let mut builder = fs::DirBuilder::new();
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    builder.recursive(true).create(dir)?;
    let meta = dir.symlink_metadata()?;
    if !meta.is_dir() {
        return Err("TLS storage must be a real directory".into());
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if meta.uid() != unsafe { libc::geteuid() } || meta.mode() & 0o077 != 0 {
            return Err("TLS storage must be private (0700) and owned by the current user".into());
        }
    }
    let mut file = lock::open_lock(&dir.join("init.lock"))?;
    let _guard = lock::lock_blocking(&mut file)?;
    match (private_file(&dir.join(KEY))?, private_file(&dir.join(CA))?) {
        (false, false) => create_ca(dir)?,
        (true, true) => (),
        _ => return Err("incomplete local CA; restore the original ca.der and ca.key".into()),
    }
    let der = fs::read(dir.join(CA))?;
    let key = KeyPair::try_from(fs::read(dir.join(KEY))?)?;
    let (rest, ca) = x509_parser::parse_x509_certificate(&der)?;
    if !rest.is_empty()
        || !ca.is_ca()
        || !ca.validity().is_valid()
        || ca.public_key().raw != key.subject_public_key_info()
    {
        return Err("invalid, expired or mismatched local CA".into());
    }
    ca.verify_signature(None)?;
    let issuer = Issuer::from_ca_cert_der(&der.as_slice().into(), key)?;
    let mut leaf = CertificateParams::new(vec![
        hostname.into(),
        "localhost".into(),
        "127.0.0.1".into(),
        "::1".into(),
    ])?;
    let now = OffsetDateTime::now_utc();
    leaf.not_before = now - Duration::hours(1);
    leaf.not_after = (now + Duration::days(180)).min(ca.validity().not_after.to_datetime());
    leaf.distinguished_name.push(DnType::CommonName, "Refact");
    leaf.key_usages = vec![KeyUsagePurpose::DigitalSignature];
    leaf.extended_key_usages = vec![ExtendedKeyUsagePurpose::ServerAuth];
    leaf.use_authority_key_identifier_extension = true;
    let server_key = KeyPair::generate()?;
    let expires_at_ms = u64::try_from(leaf.not_after.unix_timestamp())? * 1000;
    let cert = leaf.signed_by(&server_key, &issuer)?;
    let mut config = rustls::ServerConfig::builder_with_provider(Arc::new(
        rustls::crypto::aws_lc_rs::default_provider(),
    ))
    .with_safe_default_protocol_versions()?
    .with_no_client_auth()
    .with_single_cert(
        vec![cert.into()],
        PrivatePkcs8KeyDer::from(server_key.serialize_der()).into(),
    )?;
    config.alpn_protocols = vec![b"h2".to_vec(), b"http/1.1".to_vec()];
    let password = if standalone {
        let path = dir.join(PASSWORD);
        if !private_file(&path)? {
            write_new(
                dir,
                PASSWORD,
                uuid::Uuid::new_v4().simple().to_string().as_bytes(),
            )?;
        }
        let value = fs::read_to_string(&path)?;
        if value.len() != 32 || !value.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err("invalid standalone HTTPS owner-password".into());
        }
        tracing::info!(
            "Standalone HTTPS username: refact; password file: {}",
            path.display()
        );
        Some(Arc::from(value))
    } else {
        None
    };
    tracing::info!(
        "Refact CA: {} (SHA-256 {})",
        dir.join(CA).display(),
        hex::encode(Sha256::digest(&der))
    );
    Ok(Material {
        acceptor: TlsAcceptor::from(Arc::new(config)),
        ca: Bytes::from(der),
        password,
        expires_at_ms,
    })
}
