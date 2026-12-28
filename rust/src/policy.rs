//! Who sends a request, which proxies XG believes about that, the names XG answers under, and who needs
//! no login.

use std::net::IpAddr;

use crate::environment::{Security, address, allowed_hosts, network, one_of, trusted_networks};
use crate::log::{Level, log};
use crate::settings::Settings;

pub const METHODS: [&str; 3] = ["Forms", "Basic", "External"];
pub const REQUIRED: [&str; 3] = ["Enabled", "DisabledForLocalAddresses", "DisabledForLocalhost"];

pub struct Policy {
    /// one of METHODS
    pub method: &'static str,
    /// one of REQUIRED
    pub required: &'static str,
    pub trust_cgnat: bool,
    /// the reverse proxies, beside this host itself
    trusted: Vec<(IpAddr, u8)>,
    pub allowed_hosts: Vec<String>,
}

/// Who sends a request, through which proxies.
#[derive(Clone, Debug, PartialEq)]
pub struct Caller {
    pub client: IpAddr,
    /// whether every address before it is of a proxy XG believes
    known: bool,
    /// the one XG got the request from, when it named the client
    pub proxy: Option<IpAddr>,
    /// for the log
    pub text: String,
}

impl Policy {
    /// The settings, under what the environment sets. What is wrong falls to the safe side.
    pub fn new(settings: &Settings, environment: &Security) -> Policy {
        let error = |message: String| log(Level::Error, "SecuritySettings", &format!("PolicyFrom() {message}"));
        let choice = |name: &str, names: [&'static str; 3]| {
            let value = settings.text(name);
            one_of(&names, value).unwrap_or_else(|| {
                let [safe, second, third] = names;
                error(format!("{name} '{value}' is not {safe}, {second} or {third}: {safe}"));
                safe
            })
        };
        let method = choice("AuthenticationMethod", METHODS);
        let required = choice("AuthenticationRequired", REQUIRED);
        let (trusted, wrong) = trusted_networks(settings.text("TrustedNetworks"));
        if !wrong.is_empty() {
            error(format!("TrustedNetworks without what is wrong: {}", wrong.join("; ")));
        }
        let (mut hosts, wrong) = allowed_hosts(settings.text("AllowedHosts"));
        if !wrong.is_empty() {
            error(format!("AllowedHosts without what is no host: {}", wrong.join(", ")));
            if hosts.is_empty() {
                error("no allowed host is left: only localhost may be used".into());
                hosts = ["localhost", "127.0.0.1", "::1"].map(String::from).into();
            }
        }
        let trusted = environment.trusted_networks.as_ref().unwrap_or(&trusted);
        Policy {
            method: environment.method.unwrap_or(method),
            required: environment.required.unwrap_or(required),
            trust_cgnat: environment
                .trust_cgnat
                .unwrap_or(settings.flag("TrustCgnatIpAddresses")),
            trusted: trusted.iter().filter_map(|text| network(text)).collect(),
            allowed_hosts: environment.allowed_hosts.clone().unwrap_or(hosts),
        }
    }

    /// This one with what a change of the settings holds, already checked.
    pub fn changed(
        &self,
        method: Option<&'static str>,
        required: Option<&'static str>,
        trusted: Option<&[String]>,
        hosts: Option<&[String]>,
    ) -> Policy {
        let networks = |networks: &[String]| networks.iter().filter_map(|text| network(text)).collect();
        Policy {
            method: method.unwrap_or(self.method),
            required: required.unwrap_or(self.required),
            trust_cgnat: self.trust_cgnat,
            trusted: trusted.map_or_else(|| self.trusted.clone(), networks),
            allowed_hosts: hosts.unwrap_or(&self.allowed_hosts).to_vec(),
        }
    }

    /// Into the settings, but for what the environment sets.
    pub fn write_to(&self, settings: &mut Settings, environment: &Security) {
        if environment.method.is_none() {
            settings.set("AuthenticationMethod", self.method);
        }
        if environment.required.is_none() {
            settings.set("AuthenticationRequired", self.required);
        }
        if environment.trusted_networks.is_none() {
            settings.set("TrustedNetworks", self.trusted_networks().join(","));
        }
        if environment.allowed_hosts.is_none() {
            settings.set("AllowedHosts", self.allowed_hosts.join(","));
        }
    }

    pub fn allows_any_host(&self) -> bool {
        self.allowed_hosts.is_empty() || self.allowed_hosts.iter().any(|entry| entry == "*")
    }

    /// Whether some requests need no login, and a page of any name can send them.
    pub fn is_open(&self) -> bool {
        self.required != REQUIRED[0] && self.allows_any_host()
    }

    /// Whether XG answers a request with this Host header. A program that sends none is no browser.
    pub fn allows_host(&self, host: &str) -> bool {
        if self.allows_any_host() || host.is_empty() {
            return true;
        }
        let Some(host) = name_of(host) else { return false };
        self.allowed_hosts.iter().any(|entry| match entry.strip_prefix('*') {
            Some(below) => host.len() > below.len() && host.ends_with(below),
            None => *entry == host,
        })
    }

    /// Whether another one asks others for the login, or in another way.
    pub fn asks_as(&self, other: &Policy) -> bool {
        let networks = |policy: &Policy| {
            let mut networks = policy.trusted.clone();
            networks.sort_unstable();
            networks.dedup();
            networks
        };
        (self.method, self.required) == (other.method, other.required) && networks(self) == networks(other)
    }

    pub fn trusted_networks(&self) -> Vec<String> {
        let networks = self.trusted.iter();
        networks.map(|(first, length)| format!("{first}/{length}")).collect()
    }

    fn is_proxy(&self, address: IpAddr) -> bool {
        address.is_loopback() || self.trusted.iter().any(|&network| contains(network, address))
    }

    /// Each proxy adds whom it got the request from: from the right, while the address before an entry is
    /// of a proxy XG believes. An entry that is left was written by someone else.
    pub fn caller(&self, peer: IpAddr, forwarded_for: &str) -> Caller {
        let mut client = peer;
        let mut entries: Vec<&str> = forwarded_for
            .split(',')
            .map(str::trim)
            .filter(|entry| !entry.is_empty())
            .collect();
        let all = entries.len();
        while let Some(address) = entries
            .last()
            .filter(|_| self.is_proxy(client))
            .and_then(|e| forwarded_address(e))
        {
            client = address;
            entries.pop();
        }
        let text = match entries.last() {
            Some(entry) => format!("unknown ({}), from {client}", clipped(entry)),
            None => client.to_string(),
        };
        Caller {
            client,
            known: entries.is_empty(),
            proxy: (entries.len() < all).then_some(peer),
            text: if entries.len() < all {
                format!("{text} via {peer}")
            } else {
                text
            },
        }
    }

    /// Whether the settings let a caller in without the login.
    pub fn login_bypassed(&self, caller: &Caller) -> bool {
        if self.method == "External" {
            return true;
        }
        caller.known
            && match self.required {
                "DisabledForLocalAddresses" => {
                    is_local(caller.client)
                        || self.trust_cgnat && contains((IpAddr::from([100, 64, 0, 0]), 10), caller.client)
                }
                "DisabledForLocalhost" => caller.client.is_loopback(),
                _ => false,
            }
    }
}

fn contains((first, length): (IpAddr, u8), address: IpAddr) -> bool {
    match (first, address) {
        (IpAddr::V4(first), IpAddr::V4(address)) => {
            (first.to_bits() ^ address.to_bits()).leading_zeros() >= length.into()
        }
        (IpAddr::V6(first), IpAddr::V6(address)) => {
            (first.to_bits() ^ address.to_bits()).leading_zeros() >= length.into()
        }
        _ => false,
    }
}

fn is_local(address: IpAddr) -> bool {
    match address {
        IpAddr::V4(address) => address.is_loopback() || address.is_private() || address.is_link_local(),
        IpAddr::V6(address) => {
            address.is_loopback()
                || address.is_unique_local()
                || address.is_unicast_link_local()
                // site-local, the unique-local of before
                || address.segments()[0] & 0xffc0 == 0xfec0
        }
    }
}

fn is_port(text: &str) -> bool {
    text.strip_prefix(':')
        .is_some_and(|digits| !digits.is_empty() && digits.bytes().all(|c| c.is_ascii_digit()))
}

/// An entry of X-Forwarded-For: an address, also with a port, IPv6 then in brackets.
fn forwarded_address(entry: &str) -> Option<IpAddr> {
    let port = |text: &str| text.is_empty() || (text.len() <= 6 && is_port(text));
    if let Some(end) = entry.find(']') {
        return address(&entry[..=end]).filter(|_| port(&entry[end + 1..]));
    }
    match entry.split_once(':') {
        Some((start, rest)) if !rest.contains(':') => address(start).filter(|_| port(&entry[start.len()..])),
        _ => address(entry),
    }
}

/// The name or address of a Host header as the Allowed Hosts keep it, without its port.
pub fn name_of(host: &str) -> Option<String> {
    let name = match host.find(']') {
        Some(end) if host.starts_with('[') => {
            let port = &host[end + 1..];
            if !port.is_empty() && !is_port(port) {
                return None;
            }
            &host[..=end]
        }
        _ => host
            .rsplit_once(':')
            .map_or(host, |(name, _)| name)
            .trim_end_matches('.'),
    };
    let name = name.to_lowercase();
    match address(&name) {
        Some(address) => Some(address.to_string()),
        None => Some(name).filter(|name| !name.is_empty()),
    }
}

/// What someone else wrote, short enough for a line of the log.
pub fn clipped(text: &str) -> String {
    let text: String = text.chars().filter(|c| !c.is_control()).collect();
    match text.char_indices().nth(64) {
        Some((end, _)) => format!("{}…", &text[..end]),
        None => text,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn policy(settings: &[(&str, &str)]) -> Policy {
        let mut all = Settings::load("/nonexistent/");
        for (name, value) in settings {
            all.set(name, *value);
        }
        Policy::new(&all, &Security::default())
    }

    fn ip(text: &str) -> IpAddr {
        address(text).unwrap()
    }

    #[test]
    fn only_known_proxies_name_the_client() {
        let policy = policy(&[
            ("AuthenticationRequired", "DisabledForLocalAddresses"),
            ("TrustedNetworks", "172.18.0.0/16,fd00::/8"),
        ]);
        for (peer, forwarded, client, bypassed) in [
            ("192.168.1.5", "", "192.168.1.5", true),
            ("8.8.8.8", "", "8.8.8.8", false),
            // a stranger names a local address
            ("8.8.8.8", "192.168.1.5", "8.8.8.8", false),
            // a local client that is no proxy names one: whoever it is, XG does not know
            ("192.168.1.5", "8.8.8.8", "192.168.1.5", false),
            ("127.0.0.1", "192.168.1.5", "192.168.1.5", true),
            ("127.0.0.1", "8.8.8.8", "8.8.8.8", false),
            ("172.18.0.2", "192.168.1.5", "192.168.1.5", true),
            // the client wrote the first one itself
            ("172.18.0.2", "192.168.1.5, 8.8.8.8", "8.8.8.8", false),
            ("172.18.0.2", "192.168.1.5, 172.18.0.3", "192.168.1.5", true),
            ("172.18.0.2", "10.0.0.1, nonsense, 172.18.0.3", "172.18.0.3", false),
            ("::1", "[fd00::5]:443, 127.0.0.1:80", "fd00::5", true),
            ("172.18.0.2", "192.168.1.5:x", "172.18.0.2", false),
            ("172.18.0.2", " , ", "172.18.0.2", true),
            ("::ffff:172.18.0.2", "::ffff:192.168.1.5", "192.168.1.5", true),
        ] {
            let caller = policy.caller(ip(peer), forwarded);
            assert_eq!(caller.client, ip(client), "{peer} {forwarded}");
            assert_eq!(policy.login_bypassed(&caller), bypassed, "{peer} {forwarded}");
        }
        let text = |peer, forwarded| policy.caller(ip(peer), forwarded).text;
        assert_eq!(text("172.18.0.2", "8.8.8.8"), "8.8.8.8 via 172.18.0.2");
        assert_eq!(text("8.8.8.8", "1.1.1.1"), "unknown (1.1.1.1), from 8.8.8.8");
    }

    #[test]
    fn who_needs_no_login() {
        let bypassed = |policy: &Policy, client: &str| policy.login_bypassed(&policy.caller(ip(client), ""));
        let local = [
            "127.0.0.5",
            "10.1.2.3",
            "172.31.0.1",
            "192.168.0.1",
            "169.254.1.1",
            "::1",
            "fe80::1",
            "fd12::1",
            "fec0::1",
        ];
        let others = [
            "172.32.0.1",
            "11.0.0.1",
            "192.169.0.1",
            "100.64.0.1",
            "2001:db8::1",
            "::2",
            "0.0.0.0",
        ];
        let of = |required| policy(&[("AuthenticationRequired", required)]);
        for (addresses, is_local) in [(&local[..], true), (&others[..], false)] {
            for address in addresses {
                assert_eq!(
                    bypassed(&of("DisabledForLocalAddresses"), address),
                    is_local,
                    "{address}"
                );
                assert!(!bypassed(&of("Enabled"), address));
                assert!(!bypassed(&of("1"), address));
                assert!(!bypassed(&of("DisabledForTrustedNetworks"), address));
                let loopback = ip(address).is_loopback();
                assert_eq!(bypassed(&of("DisabledForLocalhost"), address), loopback, "{address}");
                assert!(bypassed(&policy(&[("AuthenticationMethod", "external")]), address));
            }
        }
        let cgnat = policy(&[
            ("AuthenticationRequired", "DisabledForLocalAddresses"),
            ("TrustCgnatIpAddresses", "True"),
        ]);
        assert!(bypassed(&cgnat, "100.64.0.1") && bypassed(&cgnat, "100.127.255.255"));
        assert!(!bypassed(&cgnat, "100.128.0.1") && !bypassed(&cgnat, "100.63.0.1"));
    }

    #[test]
    fn only_allowed_hosts() {
        let of = |hosts| policy(&[("AllowedHosts", hosts)]);
        let listed = of("xg, *.Example.com, 192.0.2.4, ::1");
        for (host, allowed) in [
            ("xg", true),
            ("XG.:5556", true),
            ("a.example.com", true),
            ("a.b.example.com:80", true),
            ("example.com", false),
            ("badexample.com", false),
            ("xg.evil.example", false),
            ("192.0.2.4:5556", true),
            ("[::1]:5556", true),
            ("[0:0::1]", true),
            ("[::1]x", false),
            ("[::ffff:192.0.2.4]", true),
            ("localhost", false),
            (".", false),
            // a program without a Host is no browser
            ("", true),
        ] {
            assert_eq!(listed.allows_host(host), allowed, "{host}");
        }
        assert!(of("").allows_host("evil.example") && of("xg,*").allows_host("evil.example"));
        // nothing right in the list: this host only, not any
        assert!(!of("http://xg").allows_host("xg") && of("http://xg").allows_host("localhost:1"));
    }
}
