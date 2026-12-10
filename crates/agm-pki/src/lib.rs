//! Offline PKI for the mirror's offline side (DESIGN §5.1).
//!
//! The crate builds a root CA, issues TLS server certificates for the mirrored
//! hostnames, and prints the trust setup for clients. Everything runs offline:
//! keys are generated locally, and no network is used.
//!
//! # Certificates
//!
//! [`Ca::generate`] creates a self signed CA with `basicConstraints CA:TRUE`,
//! a `keyUsage` of `keyCertSign` and `cRLSign`, the given common name, an
//! optional `nameConstraints` extension limited to DNS names, and a validity
//! of `validity_days` days. [`Ca::issue`] creates a leaf for one DNS name with
//! a `dNSName` subject alternative name, the `serverAuth` extended key usage,
//! and a signature from the CA.
//!
//! [`Ca::trust_setup`] prints the CA certificate PEM plus single line instructions
//! for the common trust stores and for the `PIP_CERT`,
//! `REQUESTS_CA_BUNDLE`, and `NODE_EXTRA_CA_CERTS` environment variables.
//! [`Ca::fingerprint_sha256`] prints the lowercase hex `SHA-256` of the CA
//! certificate DER.
//!
//! # What [`verify_leaf`] checks
//!
//! `verify_leaf` is a structural check, not a path validation. It returns
//! `Ok(())` when both inputs are PEM files holding exactly one certificate
//! that parses as `X.509`, the leaf's issuer name equals the CA's subject name,
//! the CA has `basicConstraints CA:TRUE`, and the leaf has a non empty
//! `subjectAltName` list.
//!
//! It does not check the certificate signature, the CA key, or the
//! `authorityKeyIdentifier`: a different key with the same subject name would
//! pass. It also does not check validity dates, the chain beyond the single CA
//! (no intermediates, no revocation), name constraints, key usage, the leaf's
//! extended key usage, or that a SAN is a DNS name or matches any hostname.
//! rcgen cannot verify signatures, so the crate stops at the structure above;
//! use `rustls` or `OpenSSL` when a trust decision matters.

#![deny(missing_docs)]
#![forbid(unsafe_code)]

use std::fmt;

use pem::PemError;
use rcgen::{
    BasicConstraints, CertificateParams, DnType, ExtendedKeyUsagePurpose, GeneralSubtree, IsCa,
    Issuer, KeyPair, KeyUsagePurpose, NameConstraints, SanType,
};
use sha2::{Digest, Sha256};
use time::{Duration, OffsetDateTime};

/// The error type of this crate.
#[derive(Debug)]
pub enum Error {
    /// rcgen failed to generate, parse, or sign a certificate or key.
    Rcgen(rcgen::Error),
    /// A PEM block was malformed, missing, or not the expected object.
    Pem(PemError),
    /// An X.509 certificate or extension could not be decoded.
    X509(x509_parser::error::X509Error),
    /// The input is not the single certificate or private key expected.
    InvalidInput,
    /// The leaf failed the structural checks in [`verify_leaf`].
    InvalidLeaf,
    /// The requested validity period is not representable.
    Validity,
}

impl From<rcgen::Error> for Error {
    fn from(error: rcgen::Error) -> Self {
        Self::Rcgen(error)
    }
}

impl From<PemError> for Error {
    fn from(error: PemError) -> Self {
        Self::Pem(error)
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Rcgen(error) => write!(f, "certificate error: {error}"),
            Self::Pem(error) => write!(f, "PEM error: {error}"),
            Self::X509(error) => write!(f, "X.509 error: {error}"),
            Self::InvalidInput => write!(f, "unexpected PEM object or input"),
            Self::InvalidLeaf => write!(f, "the leaf is not trusted by this CA"),
            Self::Validity => write!(f, "the validity period is not representable"),
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Rcgen(error) => Some(error),
            Self::Pem(error) => Some(error),
            Self::X509(error) => Some(error),
            Self::InvalidInput | Self::InvalidLeaf | Self::Validity => None,
        }
    }
}

/// An offline root CA: its certificate and the matching private key.
///
/// The private key never leaves the value that owns it. [`Ca::key_pem`] returns
/// it, so keep the value, and any copy of its key PEM, as secret as the key
/// itself.
pub struct Ca {
    /// The CA certificate in DER encoding.
    cert_der: Vec<u8>,
    /// The CA certificate in PEM encoding, exactly as generated or loaded.
    cert_pem: String,
    /// The CA private key in PEM encoding, exactly as generated or loaded.
    key_pem: String,
}

impl fmt::Debug for Ca {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Ca")
            .field("cert_der", &format!("[{} bytes]", self.cert_der.len()))
            .field("cert_pem", &self.cert_pem)
            .field("key_pem", &"[redacted]")
            .finish()
    }
}

impl Ca {
    /// Generates a self signed CA certificate and key.
    ///
    /// The certificate has `basicConstraints CA:TRUE`, a `keyUsage` with
    /// `keyCertSign` and `cRLSign`, the given common name, and a validity of
    /// `validity_days` days. When `name_constraints` is `Some` and non empty,
    /// every entry becomes a permitted DNS name subtree in a critical
    /// `nameConstraints` extension; an empty list means no constraints.
    ///
    /// # Errors
    /// Returns an error if the key or certificate cannot be generated, the
    /// common name cannot be encoded, the name constraints cannot be encoded,
    /// or the validity period is not representable.
    pub fn generate(
        common_name: &str,
        validity_days: u32,
        name_constraints: Option<&[String]>,
    ) -> Result<Self, Error> {
        let mut params = CertificateParams::default();
        params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
        params
            .distinguished_name
            .push(DnType::CommonName, common_name);
        params.key_usages.push(KeyUsagePurpose::KeyCertSign);
        params.key_usages.push(KeyUsagePurpose::CrlSign);
        if let Some(names) = name_constraints.filter(|names| !names.is_empty()) {
            params.name_constraints = Some(NameConstraints {
                permitted_subtrees: names
                    .iter()
                    .map(|name| GeneralSubtree::DnsName(name.clone()))
                    .collect(),
                excluded_subtrees: Vec::new(),
            });
        }
        let (not_before, not_after) = validity_window(validity_days)?;
        params.not_before = not_before;
        params.not_after = not_after;

        let key = KeyPair::generate()?;
        let cert = params.self_signed(&key)?;
        Ok(Self {
            cert_der: cert.der().to_vec(),
            cert_pem: cert.pem(),
            key_pem: key.serialize_pem(),
        })
    }

    /// The CA certificate in PEM format.
    ///
    /// # Returns
    /// The certificate exactly as generated or passed to [`Ca::from_pem`].
    #[must_use]
    pub fn certificate_pem(&self) -> String {
        self.cert_pem.clone()
    }

    /// The CA private key in PEM format (`PKCS#8` for generated keys).
    ///
    /// # Returns
    /// The key exactly as generated or passed to [`Ca::from_pem`].
    ///
    /// # Security
    /// The result is the CA's signing key. Keep it secret.
    #[must_use]
    pub fn key_pem(&self) -> String {
        self.key_pem.clone()
    }

    /// Loads a CA from its certificate and private key PEMs.
    ///
    /// The certificate must be one PEM block tagged `CERTIFICATE` that parses
    /// as X.509, and the key must be one PEM block holding a private key that
    /// rcgen can parse. The inputs are stored verbatim, so the accessors return
    /// them unchanged.
    ///
    /// # Errors
    /// Returns an error if a PEM block is malformed or missing, if the
    /// certificate is not a single `CERTIFICATE` block, or if the key is not a
    /// single private-key block that rcgen can parse.
    pub fn from_pem(cert: &str, key: &str) -> Result<Self, Error> {
        let cert_der = single_certificate(cert)?;
        parse_certificate(&cert_der)?;
        let key_der = single_private_key(key)?;
        KeyPair::try_from(key_der.as_slice()).map_err(Error::Rcgen)?;
        Ok(Self {
            cert_der,
            cert_pem: cert.to_string(),
            key_pem: key.to_string(),
        })
    }

    /// Issues a server certificate for `host`, valid for `validity_days` days.
    ///
    /// The leaf has a `dNSName` subject alternative name for `host`, the
    /// `serverAuth` extended key usage, and a signature from this CA. Its
    /// `not_after` is the certificate's `notAfter` formatted as an RFC 3339
    /// UTC timestamp (`YYYY-MM-DDTHH:MM:SSZ`).
    ///
    /// # Errors
    /// Returns an error if `host` is not a valid DNS name, the key or
    /// certificate cannot be generated or parsed, the CA cannot be used as an
    /// issuer, or the validity period is not representable.
    pub fn issue(&self, host: &str, validity_days: u32) -> Result<Leaf, Error> {
        let mut params = CertificateParams::default();
        params.is_ca = IsCa::ExplicitNoCa;
        params.distinguished_name.push(DnType::CommonName, host);
        params
            .subject_alt_names
            .push(SanType::DnsName(host.try_into()?));
        params.key_usages.push(KeyUsagePurpose::DigitalSignature);
        params
            .extended_key_usages
            .push(ExtendedKeyUsagePurpose::ServerAuth);
        let (not_before, not_after) = validity_window(validity_days)?;
        params.not_before = not_before;
        params.not_after = not_after;

        let key = KeyPair::generate()?;
        let issuer = Issuer::from_ca_cert_pem(&self.cert_pem, KeyPair::from_pem(&self.key_pem)?)?;
        let cert = params.signed_by(&key, &issuer)?;
        let not_after = format_rfc3339_utc(certificate_not_after_unix(cert.der())?);

        Ok(Leaf {
            host: host.to_string(),
            certificate_pem: cert.pem(),
            key_pem: key.serialize_pem(),
            not_after,
        })
    }

    /// The CA certificate PEM plus single line client trust setup instructions.
    ///
    /// The instructions cover `update-ca-certificates`, the macOS keychain, the
    /// Windows certificate store, Firefox, and the `PIP_CERT`,
    /// `REQUESTS_CA_BUNDLE`, and `NODE_EXTRA_CA_CERTS` environment variables.
    ///
    /// # Returns
    /// A multi-line report beginning with the CA certificate PEM.
    #[must_use]
    pub fn trust_setup(&self) -> String {
        let mut setup = String::new();
        setup.push_str(&self.cert_pem);
        if !self.cert_pem.ends_with('\n') {
            setup.push('\n');
        }
        setup.push_str("\nOffline CA trust setup (SHA-256 fingerprint: ");
        setup.push_str(&self.fingerprint_sha256());
        setup.push_str(").\n");
        setup.push_str("Save it as agm-ca.crt, then run one of these:\n\n");
        setup.push_str("Debian/Ubuntu: sudo cp agm-ca.crt /usr/local/share/ca-certificates/ && sudo update-ca-certificates\n");
        setup.push_str("macOS: sudo security add-trusted-cert -d -r trustRoot -k /Library/Keychains/System.keychain agm-ca.crt\n");
        setup.push_str("Windows: certutil -addstore -f Root agm-ca.crt, or import agm-ca.crt into the Trusted Root Certification Authorities store\n");
        setup.push_str("Firefox: Settings > Privacy & Security > Certificates > View Certificates > Authorities > Import, and check \"Trust this CA to identify websites\"\n");
        setup.push_str("Environment: export PIP_CERT=/path/to/agm-ca.crt; export REQUESTS_CA_BUNDLE=/path/to/agm-ca.crt; export NODE_EXTRA_CA_CERTS=/path/to/agm-ca.crt\n");
        setup
    }

    /// The SHA-256 of the CA certificate DER, as lowercase hexadecimal.
    ///
    /// # Returns
    /// Exactly 64 characters from `0-9` and `a-f`.
    #[must_use]
    pub fn fingerprint_sha256(&self) -> String {
        const HEX: [char; 16] = [
            '0', '1', '2', '3', '4', '5', '6', '7', '8', '9', 'a', 'b', 'c', 'd', 'e', 'f',
        ];
        let digest = Sha256::digest(self.cert_der.as_slice());
        let mut hex = String::with_capacity(64);
        for byte in &digest {
            hex.push(HEX[usize::from(*byte >> 4)]);
            hex.push(HEX[usize::from(*byte & 0x0f)]);
        }
        hex
    }
}

/// A certificate issued by a [`Ca`] for one DNS name.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Leaf {
    /// The DNS name the certificate is valid for (its common name and SAN).
    pub host: String,
    /// The leaf certificate in PEM format.
    pub certificate_pem: String,
    /// The leaf private key in PEM format (`PKCS#8`); treat as secret.
    pub key_pem: String,
    /// The certificate's `notAfter` as an RFC 3339 UTC timestamp (`...Z`).
    pub not_after: String,
}

/// Checks a leaf against a CA without verifying signatures.
///
/// Both inputs must be PEM files holding exactly one certificate that parses
/// as `X.509`. The leaf's issuer name must equal the CA's subject name, the CA
/// must have `basicConstraints CA:TRUE`, and the leaf must have a non empty
/// `subjectAltName` list.
///
/// The signature, the CA key, the `authorityKeyIdentifier`, validity dates,
/// the rest of the chain, revocation, name constraints, key usage, the leaf's
/// extended key usage, and whether a SAN is a DNS name or matches a hostname
/// are not checked; see the module documentation for the full list.
///
/// # Errors
/// Returns [`Error::InvalidInput`] when a PEM block is malformed or missing,
/// [`Error::X509`] when a certificate or extension cannot be decoded, or
/// [`Error::InvalidLeaf`] when one of the structural checks above fails.
pub fn verify_leaf(leaf_pem: &str, ca_pem: &str) -> Result<(), Error> {
    let leaf_der = single_certificate(leaf_pem)?;
    let ca_der = single_certificate(ca_pem)?;
    let leaf = parse_certificate(&leaf_der)?;
    let ca = parse_certificate(&ca_der)?;

    if leaf.issuer().as_raw() != ca.subject().as_raw() {
        return Err(Error::InvalidLeaf);
    }
    let ca_is_ca = ca
        .basic_constraints()
        .map_err(Error::X509)?
        .is_some_and(|extension| extension.value.ca);
    if !ca_is_ca {
        return Err(Error::InvalidLeaf);
    }
    let has_san = leaf
        .subject_alternative_name()
        .map_err(Error::X509)?
        .is_some_and(|extension| !extension.value.general_names.is_empty());
    if !has_san {
        return Err(Error::InvalidLeaf);
    }
    Ok(())
}

/// The `[not_before, not_after]` pair for a validity length in days.
fn validity_window(validity_days: u32) -> Result<(OffsetDateTime, OffsetDateTime), Error> {
    let now = OffsetDateTime::now_utc();
    let days = i64::from(validity_days);
    let not_after = now
        .checked_add(Duration::days(days))
        .ok_or(Error::Validity)?;
    Ok((now, not_after))
}

/// The `notAfter` of a certificate, as Unix seconds.
fn certificate_not_after_unix(cert_der: &[u8]) -> Result<i64, Error> {
    let cert = parse_certificate(cert_der)?;
    Ok(cert.validity().not_after.timestamp())
}

/// Parses one DER certificate.
fn parse_certificate(
    cert_der: &[u8],
) -> Result<x509_parser::certificate::X509Certificate<'_>, Error> {
    match x509_parser::parse_x509_certificate(cert_der) {
        Ok((_, cert)) => Ok(cert),
        Err(
            x509_parser::asn1_rs::Err::Error(error) | x509_parser::asn1_rs::Err::Failure(error),
        ) => Err(Error::X509(error)),
        Err(x509_parser::asn1_rs::Err::Incomplete(_)) => Err(Error::InvalidInput),
    }
}

/// The DER of the single `CERTIFICATE` PEM block in `pem_str`.
fn single_certificate(pem_str: &str) -> Result<Vec<u8>, Error> {
    let documents = pem::parse_many(pem_str)?;
    let [document] = documents.as_slice() else {
        return Err(Error::InvalidInput);
    };
    if document.tag() != "CERTIFICATE" {
        return Err(Error::InvalidInput);
    }
    Ok(document.contents().to_vec())
}

/// The DER of the single PEM block in `pem_str`, whatever its tag.
fn single_private_key(pem_str: &str) -> Result<Vec<u8>, Error> {
    let documents = pem::parse_many(pem_str)?;
    let [document] = documents.as_slice() else {
        return Err(Error::InvalidInput);
    };
    Ok(document.contents().to_vec())
}

/// The civil date (year, month, day) for days since `1970-01-01`.
const fn civil_from_days(days: i64) -> (i64, i64, i64) {
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let day_of_era = z - era * 146_097;
    let year_of_era =
        (day_of_era - day_of_era / 1_460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let year = year_of_era + era * 400;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let month_prime = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * month_prime + 2) / 5 + 1;
    let month = if month_prime < 10 {
        month_prime + 3
    } else {
        month_prime - 9
    };
    // Hinnant's algorithm: the year rolls over only for January and
    // February, which belong to the previous civil year.
    let year = if month <= 2 { year + 1 } else { year };
    (year, month, day)
}

/// Formats Unix seconds as an RFC 3339 UTC timestamp (`YYYY-MM-DDTHH:MM:SSZ`).
fn format_rfc3339_utc(unix_seconds: i64) -> String {
    let days = unix_seconds.div_euclid(86_400);
    let seconds_of_day = unix_seconds.rem_euclid(86_400);
    let (year, month, day) = civil_from_days(days);
    let hour = seconds_of_day / 3_600;
    let minute = (seconds_of_day % 3_600) / 60;
    let second = seconds_of_day % 60;
    format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}Z")
}

#[cfg(test)]
mod tests {
    use std::fmt::Write as _;
    use std::time::{SystemTime, UNIX_EPOCH};

    use x509_parser::extensions::GeneralName;

    use super::{Ca, format_rfc3339_utc, single_certificate, verify_leaf};
    use sha2::{Digest, Sha256};

    const HOST: &str = "pkg.example.test";

    fn certificate_not_after(pem_str: &str) -> i64 {
        let der = single_certificate(pem_str).expect("a single certificate PEM");
        let cert = super::parse_certificate(&der).expect("a valid certificate");
        cert.validity().not_after.timestamp()
    }

    const fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
        let year = if month <= 2 { year - 1 } else { year };
        let era = if year >= 0 { year } else { year - 399 } / 400;
        let year_of_era = year - era * 400;
        let day_of_year = (153 * if month > 2 { month - 3 } else { month + 9 } + 2) / 5 + day - 1;
        let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
        era * 146_097 + day_of_era - 719_468
    }

    fn parse_rfc3339(value: &str) -> Result<i64, ()> {
        let bytes = value.as_bytes();
        let shape_ok = bytes.len() == 20
            && bytes[4] == b'-'
            && bytes[7] == b'-'
            && bytes[10] == b'T'
            && bytes[13] == b':'
            && bytes[16] == b':'
            && bytes[19] == b'Z';
        if !shape_ok {
            return Err(());
        }
        let number = |range: std::ops::Range<usize>| value[range].parse::<i64>().map_err(|_| ());
        let year = number(0..4)?;
        let month = number(5..7)?;
        let day = number(8..10)?;
        let hour = number(11..13)?;
        let minute = number(14..16)?;
        let second = number(17..19)?;
        if !(1..=12).contains(&month)
            || !(1..=31).contains(&day)
            || hour > 23
            || minute > 59
            || second > 59
        {
            return Err(());
        }
        Ok(days_from_civil(year, month, day) * 86_400 + hour * 3_600 + minute * 60 + second)
    }

    fn assert_rfc3339_shape(value: &str) {
        let bytes = value.as_bytes();
        assert_eq!(bytes.len(), 20, "expected 20 characters in {value}");
        assert_eq!(bytes[4], b'-');
        assert_eq!(bytes[7], b'-');
        assert_eq!(bytes[10], b'T');
        assert_eq!(bytes[13], b':');
        assert_eq!(bytes[16], b':');
        assert_eq!(bytes[19], b'Z');
        for (index, byte) in bytes.iter().enumerate() {
            if matches!(index, 4 | 7 | 10 | 13 | 16 | 19) {
                continue;
            }
            assert!(
                byte.is_ascii_digit(),
                "expected a digit at byte {index} in {value}"
            );
        }
    }

    #[test]
    fn rfc3339_formatter_matches_known_epochs() {
        assert_eq!(format_rfc3339_utc(0), "1970-01-01T00:00:00Z");
        assert_eq!(format_rfc3339_utc(1_704_067_200), "2024-01-01T00:00:00Z");
        assert_eq!(format_rfc3339_utc(-1), "1969-12-31T23:59:59Z");
    }

    #[test]
    fn ca_is_self_signed_and_can_sign_certificates() {
        let ca = Ca::generate("agm test CA", 30, None).expect("generate a CA");
        let der = single_certificate(&ca.certificate_pem()).expect("a CA PEM");
        let (_, cert) = x509_parser::parse_x509_certificate(&der).expect("a CA certificate");
        assert_eq!(
            cert.subject().as_raw(),
            cert.issuer().as_raw(),
            "the CA must be self-signed"
        );
        let basic = cert
            .basic_constraints()
            .expect("basicConstraints")
            .expect("CA basicConstraints");
        assert!(basic.value.ca, "the CA must have CA:TRUE");
        let key_usage = cert.key_usage().expect("keyUsage").expect("CA keyUsage");
        assert!(
            key_usage.value.key_cert_sign(),
            "the CA must have keyCertSign"
        );
        assert!(key_usage.value.crl_sign(), "the CA must have cRLSign");
    }

    #[test]
    fn ca_name_constraints_are_emitted() {
        let constraints = vec!["pkg.example.test".to_string()];
        let ca = Ca::generate("constrained CA", 30, Some(&constraints)).expect("generate a CA");
        let der = single_certificate(&ca.certificate_pem()).expect("a CA PEM");
        let (_, cert) = x509_parser::parse_x509_certificate(&der).expect("a CA certificate");
        let permitted_extension = cert
            .name_constraints()
            .expect("nameConstraints")
            .expect("nameConstraints extension");
        let permitted = permitted_extension
            .value
            .permitted_subtrees
            .as_ref()
            .expect("permitted subtrees");
        assert!(permitted.iter().any(|subtree| {
            matches!(&subtree.base, GeneralName::DNSName(name) if *name == "pkg.example.test")
        }));
    }

    #[test]
    fn issued_leaf_has_the_host_san_and_server_auth() {
        let ca = Ca::generate("test CA", 30, None).expect("generate a CA");
        let leaf = ca.issue(HOST, 30).expect("issue a leaf");
        let der = single_certificate(&leaf.certificate_pem).expect("a leaf PEM");
        let (_, cert) = x509_parser::parse_x509_certificate(&der).expect("a leaf certificate");
        let sans_extension = cert
            .subject_alternative_name()
            .expect("subjectAltName")
            .expect("subjectAltName extension");
        let sans = &sans_extension.value.general_names;
        assert!(
            sans.iter()
                .any(|name| matches!(name, GeneralName::DNSName(host) if *host == HOST)),
            "the leaf must have a dNSName SAN for {HOST}"
        );
        let extended = cert
            .extended_key_usage()
            .expect("extendedKeyUsage")
            .expect("extendedKeyUsage extension")
            .value;
        assert!(
            extended.server_auth,
            "the leaf must have the serverAuth EKU"
        );
        assert!(!cert.is_ca(), "the leaf must not be a CA");
        assert!(verify_leaf(&leaf.certificate_pem, &ca.certificate_pem()).is_ok());
    }

    #[test]
    fn not_after_is_rfc3339_and_in_the_future() {
        let ca = Ca::generate("test CA", 30, None).expect("generate a CA");
        let now = i64::try_from(
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .expect("the system clock is after the epoch")
                .as_secs(),
        )
        .expect("seconds fit in an i64");

        for days in [1_u32, 90] {
            let leaf = ca.issue(HOST, days).expect("issue a leaf");
            assert_rfc3339_shape(&leaf.not_after);
            let cert_not_after = certificate_not_after(&leaf.certificate_pem);
            assert_eq!(leaf.not_after, format_rfc3339_utc(cert_not_after));
            let not_after = parse_rfc3339(&leaf.not_after).expect("an RFC 3339 timestamp");
            assert_eq!(
                not_after, cert_not_after,
                "notAfter must be the certificate's notAfter"
            );
            assert!(
                not_after > now,
                "notAfter must be in the future for {days} days"
            );
        }
    }

    #[test]
    fn from_pem_roundtrips_the_ca() {
        let ca = Ca::generate("roundtrip CA", 30, None).expect("generate a CA");
        let reloaded = Ca::from_pem(&ca.certificate_pem(), &ca.key_pem()).expect("load the CA");
        assert_eq!(reloaded.certificate_pem(), ca.certificate_pem());
        assert_eq!(reloaded.key_pem(), ca.key_pem());
        assert_eq!(reloaded.fingerprint_sha256(), ca.fingerprint_sha256());
        let leaf = reloaded
            .issue(HOST, 1)
            .expect("issue a leaf from the reloaded CA");
        assert!(verify_leaf(&leaf.certificate_pem, &reloaded.certificate_pem()).is_ok());
    }

    #[test]
    fn from_pem_rejects_garbage() {
        assert!(Ca::from_pem("not a certificate", "not a key").is_err());
    }

    #[test]
    fn verify_leaf_accepts_a_ca_leaf_and_rejects_another_ca() {
        let ca = Ca::generate("first CA", 30, None).expect("generate a CA");
        let other = Ca::generate("second CA", 30, None).expect("generate a CA");
        let leaf = ca.issue(HOST, 30).expect("issue a leaf");
        assert!(verify_leaf(&leaf.certificate_pem, &ca.certificate_pem()).is_ok());
        assert!(verify_leaf(&leaf.certificate_pem, &other.certificate_pem()).is_err());
    }

    #[test]
    fn trust_setup_contains_the_ca_pem_and_the_instructions() {
        let ca = Ca::generate("trust CA", 30, None).expect("generate a CA");
        let setup = ca.trust_setup();
        assert!(
            setup.contains(&ca.certificate_pem()),
            "trust_setup must contain the CA PEM"
        );
        for instruction in [
            "update-ca-certificates",
            "security add-trusted-cert",
            "certutil -addstore",
            "Firefox",
            "PIP_CERT",
            "REQUESTS_CA_BUNDLE",
            "NODE_EXTRA_CA_CERTS",
        ] {
            assert!(
                setup.contains(instruction),
                "trust_setup is missing {instruction}"
            );
        }
    }

    #[test]
    fn fingerprint_sha256_is_the_lowercase_hex_digest_of_the_certificate_der() {
        let ca = Ca::generate("fingerprint CA", 30, None).expect("generate a CA");
        let der = single_certificate(&ca.certificate_pem()).expect("a CA PEM");
        let mut expected = String::new();
        for byte in &Sha256::digest(der.as_slice()) {
            write!(&mut expected, "{byte:02x}").expect("writing to a string cannot fail");
        }
        assert_eq!(ca.fingerprint_sha256(), expected);
        assert_eq!(ca.fingerprint_sha256().len(), 64);
        assert!(
            ca.fingerprint_sha256()
                .bytes()
                .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
        );
    }
}
