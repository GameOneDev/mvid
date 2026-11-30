//! Persistent self-signed TLS identities and Mumble certificate hashes.
//!
//! Mumble identifies users (and the `getUserHash` plugin API reports) by the
//! lowercase hex SHA-1 of the full DER-encoded certificate. [`cert_hash`]
//! computes exactly that; [`Identity::hash`] applies it to our own certificate.
//!
//! Keys are ECDSA P-256 (generated with `rcgen` + `ring`), PKCS#8 PEM on disk.

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, PrivateKeyDer};
use sha1::{Digest, Sha1};

use crate::error::{Error, Result};

/// Lowercase hex SHA-1 over a DER certificate: Mumble's "certificate hash".
pub fn cert_hash(der: &[u8]) -> String {
    hex::encode(Sha1::digest(der))
}

/// Normalises a user-supplied SHA-1 hex fingerprint: strips `:`/whitespace,
/// lowercases, and checks that it is exactly 40 hex digits.
pub fn normalize_sha1_hex(s: &str) -> Result<String> {
    let cleaned: String = s
        .chars()
        .filter(|c| !c.is_whitespace() && *c != ':')
        .map(|c| c.to_ascii_lowercase())
        .collect();
    if cleaned.len() != 40 || !cleaned.chars().all(|c| c.is_ascii_hexdigit()) {
        return Err(Error::InvalidArgument(format!(
            "not a SHA-1 hex fingerprint (need 40 hex digits): {s:?}"
        )));
    }
    Ok(cleaned)
}

/// A certificate plus its private key, usable as a TLS client or server identity.
pub struct Identity {
    cert: CertificateDer<'static>,
    key: PrivateKeyDer<'static>,
}

impl Clone for Identity {
    fn clone(&self) -> Self {
        Self {
            cert: self.cert.clone(),
            key: self.key.clone_key(),
        }
    }
}

impl std::fmt::Debug for Identity {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // Never print key material.
        f.debug_struct("Identity")
            .field("hash", &self.hash())
            .finish_non_exhaustive()
    }
}

/// File names used by [`Identity::load_or_generate_in_dir`].
pub const CERT_FILE_NAME: &str = "cert.pem";
/// File names used by [`Identity::load_or_generate_in_dir`].
pub const KEY_FILE_NAME: &str = "key.pem";

impl Identity {
    /// Builds an identity from DER parts. The key must match the certificate.
    pub fn from_der(cert: CertificateDer<'static>, key: PrivateKeyDer<'static>) -> Self {
        Self { cert, key }
    }

    /// Generates a new self-signed certificate with the given common name.
    ///
    /// `subject_alt_names` become DNS (or IP, if they parse as one) SANs; pass an
    /// empty slice for a client identity. Validity spans rcgen's default (1975 to
    /// 4096), i.e. effectively forever, like Mumble's own client certificates.
    pub fn generate(common_name: &str, subject_alt_names: &[String]) -> Result<Self> {
        let mut params = rcgen::CertificateParams::new(subject_alt_names.to_vec())?;
        let mut dn = rcgen::DistinguishedName::new();
        dn.push(rcgen::DnType::CommonName, common_name);
        params.distinguished_name = dn;
        let key_pair = rcgen::KeyPair::generate()?;
        let cert = params.self_signed(&key_pair)?;
        let key = PrivateKeyDer::try_from(key_pair.serialize_der())
            .map_err(|e| Error::Pem(format!("generated key is not valid DER: {e}")))?;
        tracing::debug!(common_name, "generated self-signed certificate");
        Ok(Self {
            cert: cert.der().clone(),
            key,
        })
    }

    /// Parses an identity from PEM text (one certificate, one private key).
    pub fn from_pem(cert_pem: &[u8], key_pem: &[u8]) -> Result<Self> {
        let cert = CertificateDer::from_pem_slice(cert_pem)
            .map_err(|e| Error::Pem(format!("certificate: {e}")))?;
        let key = PrivateKeyDer::from_pem_slice(key_pem)
            .map_err(|e| Error::Pem(format!("private key: {e}")))?;
        Ok(Self { cert, key })
    }

    /// Loads an identity from a certificate PEM file and a key PEM file.
    pub fn load(cert_path: &Path, key_path: &Path) -> Result<Self> {
        let cert_pem = fs::read(cert_path)?;
        let key_pem = fs::read(key_path)?;
        Self::from_pem(&cert_pem, &key_pem)
    }

    /// Saves the certificate and key as PEM files.
    ///
    /// Parent directories are created. Files are written atomically (temp file +
    /// rename). On unix the key file gets mode `0600`.
    pub fn save(&self, cert_path: &Path, key_path: &Path) -> Result<()> {
        write_atomic(cert_path, self.cert_pem().as_bytes(), 0o644)?;
        write_atomic(key_path, self.key_pem().as_bytes(), 0o600)?;
        Ok(())
    }

    /// Loads the identity from `cert_path`/`key_path`, or generates and saves a
    /// new one if neither file exists.
    ///
    /// If only one of the two files exists this is an error: we never silently
    /// replace half of an identity (the hash is what servers and peers trust).
    pub fn load_or_generate(cert_path: &Path, key_path: &Path, common_name: &str) -> Result<Self> {
        match (cert_path.exists(), key_path.exists()) {
            (true, true) => {
                let id = Self::load(cert_path, key_path)?;
                tracing::info!(path = %cert_path.display(), hash = %id.hash(), "loaded TLS identity");
                Ok(id)
            }
            (false, false) => {
                let id = Self::generate(common_name, &[])?;
                id.save(cert_path, key_path)?;
                tracing::info!(path = %cert_path.display(), hash = %id.hash(), "generated new TLS identity");
                Ok(id)
            }
            _ => Err(Error::InvalidArgument(format!(
                "incomplete identity: exactly one of {} and {} exists",
                cert_path.display(),
                key_path.display()
            ))),
        }
    }

    /// [`Identity::load_or_generate`] with `dir/cert.pem` and `dir/key.pem`.
    pub fn load_or_generate_in_dir(dir: &Path, common_name: &str) -> Result<Self> {
        let (c, k) = Self::paths_in_dir(dir);
        Self::load_or_generate(&c, &k, common_name)
    }

    /// The `(cert, key)` paths used by [`Identity::load_or_generate_in_dir`].
    pub fn paths_in_dir(dir: &Path) -> (PathBuf, PathBuf) {
        (dir.join(CERT_FILE_NAME), dir.join(KEY_FILE_NAME))
    }

    /// The DER certificate.
    pub fn cert_der(&self) -> &CertificateDer<'static> {
        &self.cert
    }

    /// The DER private key.
    pub fn key_der(&self) -> &PrivateKeyDer<'static> {
        &self.key
    }

    /// Lowercase hex SHA-1 of the DER certificate (Mumble's user hash).
    pub fn hash(&self) -> String {
        cert_hash(&self.cert)
    }

    /// The certificate as PEM.
    pub fn cert_pem(&self) -> String {
        pem_encode("CERTIFICATE", &self.cert)
    }

    /// The private key as PEM.
    pub fn key_pem(&self) -> String {
        let label = match &self.key {
            PrivateKeyDer::Pkcs1(_) => "RSA PRIVATE KEY",
            PrivateKeyDer::Sec1(_) => "EC PRIVATE KEY",
            _ => "PRIVATE KEY",
        };
        pem_encode(label, self.key.secret_der())
    }
}

fn pem_encode(label: &str, der: &[u8]) -> String {
    const LINE: usize = 64;
    let b64 = base64_encode(der);
    let mut out = format!("-----BEGIN {label}-----\n");
    for chunk in b64.as_bytes().chunks(LINE) {
        // base64 output is ASCII.
        out.push_str(std::str::from_utf8(chunk).unwrap_or_default());
        out.push('\n');
    }
    out.push_str(&format!("-----END {label}-----\n"));
    out
}

fn base64_encode(data: &[u8]) -> String {
    const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(data.len().div_ceil(3) * 4);
    for c in data.chunks(3) {
        let b = [c[0], *c.get(1).unwrap_or(&0), *c.get(2).unwrap_or(&0)];
        let n = (u32::from(b[0]) << 16) | (u32::from(b[1]) << 8) | u32::from(b[2]);
        out.push(T[(n >> 18) as usize & 63] as char);
        out.push(T[(n >> 12) as usize & 63] as char);
        out.push(if c.len() > 1 {
            T[(n >> 6) as usize & 63] as char
        } else {
            '='
        });
        out.push(if c.len() > 2 {
            T[n as usize & 63] as char
        } else {
            '='
        });
    }
    out
}

fn write_atomic(path: &Path, contents: &[u8], mode: u32) -> Result<()> {
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        fs::create_dir_all(parent)?;
    }
    let file_name = path
        .file_name()
        .ok_or_else(|| Error::InvalidArgument(format!("not a file path: {}", path.display())))?;
    let mut tmp_name = std::ffi::OsString::from(".");
    tmp_name.push(file_name);
    tmp_name.push(format!(".tmp{}", std::process::id()));
    let tmp = path.with_file_name(tmp_name);

    let mut opts = fs::OpenOptions::new();
    opts.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(mode);
    }
    #[cfg(not(unix))]
    let _ = mode;
    let result = (|| -> std::io::Result<()> {
        let mut f = opts.open(&tmp)?;
        #[cfg(unix)]
        {
            // `mode` is masked by umask and ignored for existing files; force it.
            use std::os::unix::fs::PermissionsExt;
            f.set_permissions(fs::Permissions::from_mode(mode))?;
        }
        f.write_all(contents)?;
        f.sync_all()?;
        drop(f);
        fs::rename(&tmp, path)
    })();
    if result.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    Ok(result?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base64_matches_known_vectors() {
        assert_eq!(base64_encode(b""), "");
        assert_eq!(base64_encode(b"f"), "Zg==");
        assert_eq!(base64_encode(b"fo"), "Zm8=");
        assert_eq!(base64_encode(b"foo"), "Zm9v");
        assert_eq!(base64_encode(b"foobar"), "Zm9vYmFy");
    }

    #[test]
    fn hash_is_sha1_of_der() {
        // SHA-1("abc")
        assert_eq!(
            cert_hash(b"abc"),
            "a9993e364706816aba3e25717850c26c9cd0d89d"
        );
    }

    #[test]
    fn normalize_pin() {
        let h = "A9:99:3E:36:47:06:81:6A:BA:3E:25:71:78:50:C2:6C:9C:D0:D8:9D";
        assert_eq!(
            normalize_sha1_hex(h).unwrap(),
            "a9993e364706816aba3e25717850c26c9cd0d89d"
        );
        assert!(normalize_sha1_hex("abc").is_err());
        assert!(normalize_sha1_hex(&"z".repeat(40)).is_err());
    }

    #[test]
    fn save_load_same_hash() {
        let dir = tempfile::tempdir().unwrap();
        let (cert_path, key_path) = Identity::paths_in_dir(&dir.path().join("nested/id"));
        let id = Identity::generate("mvid-test", &[]).unwrap();
        assert_eq!(id.hash().len(), 40);
        id.save(&cert_path, &key_path).unwrap();
        let loaded = Identity::load(&cert_path, &key_path).unwrap();
        assert_eq!(loaded.hash(), id.hash());
        assert_eq!(loaded.key_der().secret_der(), id.key_der().secret_der());

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&key_path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }
    }

    #[test]
    fn load_or_generate_is_stable() {
        let dir = tempfile::tempdir().unwrap();
        let a = Identity::load_or_generate_in_dir(dir.path(), "bot").unwrap();
        let b = Identity::load_or_generate_in_dir(dir.path(), "bot").unwrap();
        assert_eq!(a.hash(), b.hash());

        // Half an identity is refused.
        let (_, key) = Identity::paths_in_dir(dir.path());
        fs::remove_file(key).unwrap();
        assert!(Identity::load_or_generate_in_dir(dir.path(), "bot").is_err());
    }

    #[test]
    fn distinct_identities_have_distinct_hashes() {
        let a = Identity::generate("a", &[]).unwrap();
        let b = Identity::generate("a", &[]).unwrap();
        assert_ne!(a.hash(), b.hash());
        assert!(!format!("{a:?}").contains("PRIVATE"));
    }
}
