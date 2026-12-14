//! The provider `default_crypto_provider` selects must also load the private
//! keys in `RustlsConfig`: an application-installed process default (a FIPS
//! or HSM-backed provider) supplies the key loader instead of the
//! compile-time backend.
//!
//! This test installs a process-wide default provider, which can only happen
//! once per process, so it lives in its own file (each integration-test file
//! is its own binary) apart from `tls_info.rs`, which asserts that no
//! process default is installed.
#![cfg(feature = "rustls")]
#![allow(clippy::unwrap_used)]

use std::fmt;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use rcgen::{CertificateParams, DnType, ExtendedKeyUsagePurpose, KeyPair, KeyUsagePurpose};
use rustls::Error;
use rustls::crypto::aws_lc_rs::sign::any_supported_type;
use rustls::crypto::{CryptoProvider, KeyProvider};
use rustls::pki_types::PrivateKeyDer;
use rustls::sign::SigningKey;
use salvo_core::conn::rustls::{Keycert, RustlsConfig};

/// Delegates to the aws-lc-rs default key provider and counts loads.
struct RecordingKeyProvider {
    loads: AtomicUsize,
}

impl fmt::Debug for RecordingKeyProvider {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RecordingKeyProvider")
            .field("loads", &self.loads)
            .finish()
    }
}

impl KeyProvider for RecordingKeyProvider {
    fn load_private_key(
        &self,
        key_der: PrivateKeyDer<'static>,
    ) -> Result<Arc<dyn SigningKey>, Error> {
        self.loads.fetch_add(1, Ordering::SeqCst);
        any_supported_type(&key_der)
    }
}

fn keycert() -> Keycert {
    let mut params = CertificateParams::new(vec!["localhost".to_owned()]).unwrap();
    params
        .distinguished_name
        .push(DnType::CommonName, "provider test");
    params.key_usages = vec![KeyUsagePurpose::DigitalSignature];
    params.extended_key_usages = vec![ExtendedKeyUsagePurpose::ServerAuth];
    let key = KeyPair::generate().unwrap();
    let cert = params.self_signed(&key).unwrap();
    Keycert::new().cert(cert.pem()).key(key.serialize_pem())
}

#[test]
fn certified_keys_load_through_the_installed_provider() {
    let aws = rustls::crypto::aws_lc_rs::default_provider();
    let recording: &'static RecordingKeyProvider = Box::leak(Box::new(RecordingKeyProvider {
        loads: AtomicUsize::new(0),
    }));
    let custom = CryptoProvider {
        cipher_suites: aws.cipher_suites.clone(),
        kx_groups: aws.kx_groups.clone(),
        signature_verification_algorithms: aws.signature_verification_algorithms,
        secure_random: aws.secure_random,
        key_provider: recording,
    };
    CryptoProvider::install_default(custom).unwrap();

    let _: rustls::ServerConfig = RustlsConfig::new(keycert()).try_into().unwrap();
    assert_eq!(recording.loads.load(Ordering::SeqCst), 1);
}
