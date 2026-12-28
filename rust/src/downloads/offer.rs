//! What a bot's `DCC` line says, and the addresses that XG connects to.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, UdpSocket};
use std::sync::LazyLock;

use regex::Regex;

use crate::names;
use crate::tls::is_local;

/// `SEND` or `ACCEPT` and what follows it: bots send all kinds of broken offers, so nothing is sure to be
/// there.
pub struct Offer {
    /// the name as the bot says it
    pub name: Option<String>,
    /// the command, the name and the rest; in a quoted name blanks are `_` here
    fields: Vec<String>,
}

impl Offer {
    /// None for what is no DCC line.
    pub fn read(text: &str) -> Option<Offer> {
        static QUOTED: LazyLock<Regex> =
            LazyLock::new(|| Regex::new(r#"^(?s:(SEND|ACCEPT) "([^\n]+)"([^"]+))$"#).unwrap());
        let text = text.strip_prefix("\x01DCC ")?.trim_end_matches('\x01');
        if let Some(parts) = QUOTED.captures(text) {
            let name = parts[2].replace(' ', "_").replace('\'', "");
            let line = format!("{} {name}{}", &parts[1], &parts[3]);
            return Some(Offer {
                name: Some(parts[2].into()),
                fields: line.split(' ').map(Into::into).collect(),
            });
        }
        let fields: Vec<String> = text.split(' ').map(Into::into).collect();
        let named = matches!(&*fields[0], "SEND" | "ACCEPT") && !text[fields[0].len()..].starts_with(" \"");
        Some(Offer {
            name: fields.get(1).filter(|_| named).cloned(),
            fields,
        })
    }

    pub fn command(&self) -> &str {
        &self.fields[0]
    }

    pub fn field(&self, at: usize) -> &str {
        self.fields.get(at).map_or("", |field| field.as_str())
    }

    pub fn number(&self, at: usize) -> Option<i64> {
        self.field(at).trim().parse().ok()
    }
}

/// A number, or an address with dots or colons.
pub fn address(text: &str) -> Option<IpAddr> {
    let number = text.parse().map(|number: u32| Ipv4Addr::from(number).into());
    number
        .ok()
        .or_else(|| text.parse().ok())
        .map(|ip: IpAddr| ip.to_canonical())
}

/// Whether XG may connect there: an address of the internet. A stranger must not lead XG to what is in the
/// user's network; only a bot on a server that is there itself can be there too.
pub fn is_allowed(address: IpAddr, server_is_local: bool) -> bool {
    if is_local(address) {
        return server_is_local;
    }
    match address {
        IpAddr::V4(v4) => {
            // 0.0.0.0/8 is this computer, 100.64.0.0/10 the network of a provider; from 224.0.0.0 on
            // there is no single computer
            let [a, b, ..] = v4.octets();
            a != 0 && a < 224 && !(a == 100 && b & 0xc0 == 64)
        }
        // the public ones, without 6to4 and Teredo, which have an IPv4 address inside
        IpAddr::V6(v6) => match v6.segments() {
            [0x2002, ..] | [0x2001, 0, ..] => false,
            [first, ..] => first & 0xe000 == 0x2000,
        },
    }
}

/// Whether an address is one of this computer, or in an IPv6 network it is in. The networks of its public
/// IPv4 addresses also have the computers of others.
pub fn is_own(address: IpAddr) -> bool {
    match address {
        IpAddr::V4(_) => is_here(address),
        IpAddr::V6(v6) => {
            let networks = std::fs::read_to_string("/proc/net/if_inet6").unwrap_or_default();
            is_in(v6, &networks) || is_here(address)
        }
    }
}

/// Linux takes the address itself as the sender's only when it is one of this computer. Nothing is sent.
fn is_here(address: IpAddr) -> bool {
    let any: IpAddr = if address.is_ipv4() {
        Ipv4Addr::UNSPECIFIED.into()
    } else {
        Ipv6Addr::UNSPECIFIED.into()
    };
    let sender = UdpSocket::bind((any, 0)).and_then(|socket| {
        socket.connect((address, 9))?;
        socket.local_addr()
    });
    sender.is_ok_and(|sender| sender.ip() == address)
}

/// `networks` has a line for each address of this computer: the address, a number and the length of the
/// network's part, all in hexadecimal.
fn is_in(address: Ipv6Addr, networks: &str) -> bool {
    networks.lines().any(|line| {
        let mut words = line.split_whitespace();
        let own = words.next().and_then(|own| u128::from_str_radix(own, 16).ok());
        let length = words.nth(1).and_then(|length| u32::from_str_radix(length, 16).ok());
        let (Some(own), Some(length @ 1..=128)) = (own, length) else {
            return false;
        };
        (own ^ address.to_bits()) >> (128 - length) == 0
    })
}

/// Bots offer their files under the listed name, or nearly: one of the two is the end of the other, of the
/// letters and digits. `offered` is `shrunk()`: a bot has up to 100,000 packets to compare.
pub fn is_named(packet: &str, offered: &str) -> bool {
    let letters = packet
        .chars()
        .rev()
        .map(names::lower)
        .filter(char::is_ascii_alphanumeric);
    let mut offered = offered.chars().rev();
    let mut is_any = false;
    for letter in letters {
        match offered.next() {
            Some(other) if other == letter => is_any = true,
            Some(_) => return false,
            None => return is_any,
        }
    }
    is_any
}

/// Only the letters `a` to `z` and the digits.
pub fn shrunk(name: &str) -> String {
    let mut name = names::temporary_name(name, 0);
    name.truncate(name.len() - 2);
    name
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn addresses_of_the_internet_only() {
        for (text, allowed, in_a_lab) in [
            ("1203194610", true, true),
            ("71.183.74.242", true, true),
            ("2130706433", false, true),
            ("3232235777", false, true),
            ("10.0.0.1", false, true),
            ("172.20.1.1", false, true),
            ("169.254.169.254", false, true),
            ("::1", false, true),
            ("::ffff:192.168.0.1", false, true),
            ("fd12::1", false, true),
            ("0", false, false),
            ("0.0.0.0", false, false),
            ("100.100.100.200", false, false),
            ("224.0.0.1", false, false),
            ("4294967295", false, false),
            ("::", false, false),
            ("ff02::1", false, false),
            ("64:ff9b::a00:1", false, false),
            ("2002:a00:1::", false, false),
            ("2001::1", false, false),
            ("2a01:4f8::1", true, true),
        ] {
            let address = address(text).unwrap();
            assert_eq!(is_allowed(address, false), allowed, "{text}");
            assert_eq!(is_allowed(address, true), in_a_lab, "{text}");
        }
        for text in ["", "notanip", "-1", "4294967296", "1.2.3", "fe80::1%1", "example.org"] {
            assert_eq!(address(text), None, "{text}");
        }
    }

    #[test]
    fn own_addresses() {
        let networks = "20010db8000100020000000000000005 02 40 00 80     eth0\n\
                        00000000000000000000000000000001 01 80 10 80       lo\nbroken\n";
        for (address, own) in [
            ("2001:db8:1:2:ffff::1", true),
            ("2001:db8:1:2::5", true),
            ("2001:db8:1:3::5", false),
            ("::1", true),
            ("::2", false),
        ] {
            assert_eq!(is_in(address.parse().unwrap(), networks), own, "{address}");
        }
        assert!(is_own("127.0.0.1".parse().unwrap()));
        assert!(!is_own("71.183.74.242".parse().unwrap()));
        assert!(!is_own("2a01:4f8::1".parse().unwrap()));
    }

    #[test]
    fn a_line_with_and_without_quotes() {
        let read = |text: &str| Offer::read(text).map(|offer| (offer.name, offer.fields.join("|")));
        for (text, name, fields) in [
            ("\x01DCC SEND a.mkv 1 2 3\x01", Some("a.mkv"), "SEND|a.mkv|1|2|3"),
            (
                "\x01DCC SEND \"it's a b.mkv\" 1 2 3\x01",
                Some("it's a b.mkv"),
                "SEND|its_a_b.mkv|1|2|3",
            ),
            ("\x01DCC SEND \"a b.mkv 1 2 3\x01", None, "SEND|\"a|b.mkv|1|2|3"),
            ("\x01DCC TSEND a.mkv 1 2 3\x01", None, "TSEND|a.mkv|1|2|3"),
            ("\x01DCC SEND", None, "SEND"),
            ("\x01DCC ", None, ""),
        ] {
            assert_eq!(read(text), Some((name.map(Into::into), fields.into())), "{text}");
        }
        assert_eq!(read("DCC SEND a 1 2 3"), None);
    }

    #[test]
    fn names_that_are_the_same() {
        for (packet, offered, same) in [
            ("Some Show S01E01.mkv", "Some.Show.S01E01.mkv", true),
            ("[Group] Some Show S01E01.mkv", "Some.Show.S01E01.mkv", true),
            ("Some.Show.S01E01.mkv", "[Group] Some Show S01E01.mkv", true),
            ("SOME.SHOW.MKV", "some show mkv", true),
            ("Some.Show.S01E01.mkv", "Some.Show.S01E02.mkv", false),
            ("Some.Show.S01E01.mkv", "Same.Show.S01E01.mkv", false),
            ("Кино", "Some.Show.S01E02.mkv", false),
            ("Кино.mkv", "Show.mkv", true),
            ("Show.mkv", "Кино", false),
            // the Kelvin sign
            ("a.m\u{212A}v", "a.mkv", true),
            ("", "a.mkv", false),
            ("a.mkv", "", false),
            ("", "", false),
        ] {
            assert_eq!(is_named(packet, &shrunk(offered)), same, "{packet} {offered}");
            // what it stands for
            let (packet, offered) = (shrunk(packet), shrunk(offered));
            let is_end = packet.ends_with(&offered) || offered.ends_with(&packet);
            assert_eq!(!packet.is_empty() && !offered.is_empty() && is_end, same);
        }
    }
}
