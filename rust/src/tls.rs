//! TLS, and which certificates XG takes: the valid ones, and what Certificate Validation lets through.

use std::collections::hash_map::Entry;
use std::collections::{HashMap, HashSet};
use std::net::IpAddr;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use tokio_rustls::TlsConnector;
use tokio_rustls::rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use tokio_rustls::rustls::client::{Resumption, WebPkiServerVerifier};
use tokio_rustls::rustls::crypto::{CryptoProvider, aws_lc_rs, verify_tls12_signature, verify_tls13_signature};
use tokio_rustls::rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use tokio_rustls::rustls::{ClientConfig, DigitallySignedStruct, Error, RootCertStore, SignatureScheme};

use crate::environment::certificate_mode;
use crate::log::{Level, log};
use crate::settings::Settings;

/// The same failure is logged once in this time.
const FAILURE_LOG_INTERVAL: Duration = Duration::from_secs(3600);

/// The setting, and what was said about the certificates of which hosts.
#[derive(Debug)]
pub struct Certificates {
    mode: &'static str,
    provider: Arc<CryptoProvider>,
    refused: Mutex<HashMap<String, Instant>>,
    accepted: Mutex<HashSet<String>>,
}

impl Certificates {
    pub fn new(settings: &Settings) -> Arc<Certificates> {
        Arc::new(Certificates {
            mode: certificate_mode(settings).unwrap_or("Enabled"),
            provider: Arc::new(aws_lc_rs::default_provider()),
            refused: Mutex::default(),
            accepted: Mutex::default(),
        })
    }

    /// For one connection to `host`, which is at `address`.
    pub fn connector(self: &Arc<Self>, host: &str, address: IpAddr) -> Result<TlsConnector, Error> {
        let mut config = ClientConfig::builder_with_provider(self.provider.clone())
            .with_safe_default_protocol_versions()?
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(Verifier {
                certificates: self.clone(),
                host: host.into(),
                address,
            }))
            .with_no_client_auth();
        config.resumption = Resumption::disabled();
        Ok(TlsConnector::from(Arc::new(config)))
    }

    /// Whether a certificate that is not valid is taken all the same.
    fn lets_through(&self, host: &str, address: IpAddr, error: &Error) -> bool {
        let label = match self.mode {
            "DisabledForLocalAddresses" => "Disabled for Local Addresses",
            mode => mode,
        };
        let setting = format!("Certificate Validation is {label} (Settings › General › Security)");
        if self.mode == "Disabled" || self.mode == "DisabledForLocalAddresses" && is_local(address) {
            if self.accepted.lock().unwrap().insert(host.to_lowercase()) {
                let message = format!("Validate() the certificate of {host} is not valid; taken, as {setting}");
                log(Level::Info, "CertificateValidation", &message);
            }
            return true;
        }
        let failure = format!("Certificate validation for {host} ({address}) failed: {error}");
        let mut refused = self.refused.lock().unwrap();
        refused.retain(|_, at| at.elapsed() < FAILURE_LOG_INTERVAL);
        if let Entry::Vacant(place) = refused.entry(failure) {
            let message = format!("Validate() {}; {setting}", place.key());
            log(Level::Error, "CertificateValidation", &message);
            place.insert(Instant::now());
        }
        false
    }
}

/// Loopback, private and link-local addresses, as Certificate Validation and the login mean them. IPv4
/// written as IPv6 is IPv4.
pub fn is_local(address: IpAddr) -> bool {
    match address.to_canonical() {
        IpAddr::V4(v4) => v4.is_loopback() || v4.is_private() || v4.is_link_local(),
        IpAddr::V6(v6) => {
            // fec0::/10: site-local, no longer in use
            v6.is_loopback()
                || v6.is_unicast_link_local()
                || v6.is_unique_local()
                || v6.segments()[0] & 0xffc0 == 0xfec0
        }
    }
}

#[derive(Debug)]
struct Verifier {
    certificates: Arc<Certificates>,
    host: String,
    address: IpAddr,
}

impl ServerCertVerifier for Verifier {
    fn verify_server_cert(
        &self,
        certificate: &CertificateDer,
        intermediates: &[CertificateDer],
        name: &ServerName,
        ocsp: &[u8],
        now: UnixTime,
    ) -> Result<ServerCertVerified, Error> {
        // these two names, not all of loopback
        if self.host == "localhost" || self.host == "127.0.0.1" {
            return Ok(ServerCertVerified::assertion());
        }
        // the system's certificates, read for each handshake: they would stay in memory for nothing
        let mut roots = RootCertStore::empty();
        roots.add_parsable_certificates(rustls_native_certs::load_native_certs().certs);
        let provider = self.certificates.provider.clone();
        let valid = WebPkiServerVerifier::builder_with_provider(Arc::new(roots), provider)
            .build()
            .map_err(|error| Error::General(error.to_string()))
            .and_then(|system| system.verify_server_cert(certificate, intermediates, name, ocsp, now));
        match valid {
            Err(error) if self.certificates.lets_through(&self.host, self.address, &error) => {
                Ok(ServerCertVerified::assertion())
            }
            valid => valid,
        }
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        certificate: &CertificateDer,
        signature: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, Error> {
        let algorithms = &self.certificates.provider.signature_verification_algorithms;
        verify_tls12_signature(message, certificate, signature, algorithms)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        certificate: &CertificateDer,
        signature: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, Error> {
        let algorithms = &self.certificates.provider.signature_verification_algorithms;
        verify_tls13_signature(message, certificate, signature, algorithms)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        let algorithms = &self.certificates.provider.signature_verification_algorithms;
        algorithms.supported_schemes()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn local_addresses() {
        for (address, local) in [
            ("127.0.0.2", true),
            ("10.1.2.3", true),
            ("172.31.0.1", true),
            ("172.32.0.1", false),
            ("192.168.0.1", true),
            ("169.254.1.1", true),
            ("192.0.2.1", false),
            ("::1", true),
            ("::ffff:10.0.0.1", true),
            ("::ffff:192.0.2.1", false),
            ("fe80::1", true),
            ("fd00::1", true),
            ("fec0::1", true),
            ("2001:db8::1", false),
        ] {
            assert_eq!(is_local(address.parse().unwrap()), local, "{address}");
        }
    }
}
