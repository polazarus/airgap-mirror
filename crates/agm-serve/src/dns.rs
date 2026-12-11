//! Name resolution for an existing DNS server (DESIGN §5.2, "External").
//!
//! [`snippet`] writes the names a site serves, pointed at the mirror's
//! address, in one of the forms a resolver reads: a hosts file, dnsmasq,
//! unbound, or BIND (the `named.conf` zones and the one zone file they
//! share). Only names that are DNS host names go in, so a name from a tree
//! can never inject resolver configuration; the others are returned to be
//! reported.

use std::fmt::Write as _;
use std::net::IpAddr;

/// The forms [`snippet`] writes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DnsFormat {
    /// `/etc/hosts` lines.
    Hosts,
    /// dnsmasq `address=` lines.
    Dnsmasq,
    /// unbound `local-zone` and `local-data` lines, for a `server:` block.
    Unbound,
    /// BIND: one `zone` per name in `named.conf`, and the zone file
    /// `agm-mirror.db` they all load.
    Bind,
}

impl std::str::FromStr for DnsFormat {
    type Err = String;

    fn from_str(text: &str) -> Result<Self, String> {
        match text {
            "hosts" => Ok(Self::Hosts),
            "dnsmasq" => Ok(Self::Dnsmasq),
            "unbound" => Ok(Self::Unbound),
            "bind" => Ok(Self::Bind),
            _ => Err(format!(
                "{text:?} is not one of hosts, dnsmasq, unbound, bind"
            )),
        }
    }
}

/// The BIND zone file every zone of [`DnsFormat::Bind`] loads.
pub const BIND_ZONE_FILE: &str = "agm-mirror.db";

/// The configuration that resolves every host name of `hosts` to
/// `address`, and the names left out because they are not DNS host names.
#[must_use]
pub fn snippet(format: DnsFormat, hosts: &[String], address: IpAddr) -> (String, Vec<String>) {
    let (names, skipped): (Vec<&String>, Vec<&String>) =
        hosts.iter().partition(|name| is_host_name(name));
    let record = if address.is_ipv4() { "A" } else { "AAAA" };
    let mut out = String::new();
    let comment = if format == DnsFormat::Bind { "//" } else { "#" };
    let _ = writeln!(
        out,
        "{comment} Written by agm: the names this mirror serves."
    );
    match format {
        DnsFormat::Hosts => {
            for name in &names {
                let _ = writeln!(out, "{address}\t{name}");
            }
        }
        DnsFormat::Dnsmasq => {
            for name in &names {
                let _ = writeln!(out, "address=/{name}/{address}");
            }
        }
        DnsFormat::Unbound => {
            for name in &names {
                let _ = writeln!(out, "local-zone: \"{name}.\" static");
                let _ = writeln!(out, "local-data: \"{name}. IN {record} {address}\"");
            }
        }
        DnsFormat::Bind => {
            for name in &names {
                let _ = writeln!(
                    out,
                    "zone \"{name}\" {{ type master; file \"{BIND_ZONE_FILE}\"; }};"
                );
            }
            let _ = writeln!(out, "\n// {BIND_ZONE_FILE}:");
            for line in [
                "$TTL 3600".to_string(),
                "@ IN SOA localhost. hostmaster.localhost. (1 3600 600 86400 3600)".to_string(),
                "@ IN NS localhost.".to_string(),
                format!("@ IN {record} {address}"),
            ] {
                let _ = writeln!(out, "// {line}");
            }
        }
    }
    (out, skipped.into_iter().cloned().collect())
}

/// Whether `name` is a DNS host name: dot-separated labels of letters,
/// digits and inner hyphens, 1 to 63 bytes each and 253 in all.
#[must_use]
pub fn is_host_name(name: &str) -> bool {
    name.len() <= 253
        && name.split('.').all(|label| {
            !label.is_empty()
                && label.len() <= 63
                && !label.starts_with('-')
                && !label.ends_with('-')
                && label
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hosts() -> Vec<String> {
        [
            "deb.debian.org",
            "static.rust-lang.org",
            "bad\"name",
            "x.org\nevil",
        ]
        .map(String::from)
        .to_vec()
    }

    #[test]
    fn each_form_lists_the_host_names_only() {
        let address: IpAddr = "10.0.0.5".parse().unwrap();
        let (text, skipped) = snippet(DnsFormat::Hosts, &hosts(), address);
        assert!(text.ends_with("10.0.0.5\tdeb.debian.org\n10.0.0.5\tstatic.rust-lang.org\n"));
        assert_eq!(
            skipped,
            vec!["bad\"name".to_string(), "x.org\nevil".to_string()]
        );
        let (text, _) = snippet(DnsFormat::Dnsmasq, &hosts(), address);
        assert!(text.contains("address=/deb.debian.org/10.0.0.5\n"));
        let (text, _) = snippet(DnsFormat::Unbound, &hosts(), address);
        assert!(text.contains("local-zone: \"deb.debian.org.\" static\n"));
        assert!(text.contains("local-data: \"deb.debian.org. IN A 10.0.0.5\"\n"));
        let (text, _) = snippet(DnsFormat::Bind, &hosts(), address);
        assert!(
            text.contains(
                "zone \"static.rust-lang.org\" { type master; file \"agm-mirror.db\"; };\n"
            )
        );
        assert!(text.contains("// @ IN A 10.0.0.5\n"));
        for format in [
            DnsFormat::Hosts,
            DnsFormat::Dnsmasq,
            DnsFormat::Unbound,
            DnsFormat::Bind,
        ] {
            let (text, _) = snippet(format, &hosts(), address);
            assert!(
                !text.contains("evil") && !text.contains("bad"),
                "{format:?}"
            );
        }
    }

    #[test]
    fn an_ipv6_address_gives_aaaa_records() {
        let address: IpAddr = "fd00::5".parse().unwrap();
        let (text, _) = snippet(DnsFormat::Unbound, &hosts(), address);
        assert!(text.contains("local-data: \"deb.debian.org. IN AAAA fd00::5\"\n"));
    }

    #[test]
    fn host_names_are_checked() {
        for good in ["a", "deb.debian.org", "x-1.example", "1.2.3.4"] {
            assert!(is_host_name(good), "{good}");
        }
        for bad in [
            "", ".", "a..b", "-a.org", "a-.org", "a_b.org", "a b", "a.org.", "é.org",
        ] {
            assert!(!is_host_name(bad), "{bad}");
        }
        assert!(!is_host_name(&"a".repeat(64)));
    }
}
