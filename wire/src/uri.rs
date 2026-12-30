//! IETF STD 66 (RFC 3986), Appendix A. Validate the transmitted octets
//! without normalization, percent decoding, allocation or network access.

use std::net::Ipv6Addr;

/// Generic URI syntax, including an optional fragment. A scheme is mandatory.
/// Scheme-specific rules and whether a resource exists are outside this check.
pub fn is_uri(value: &str) -> bool {
    UriValidator::new().accepts(value)
}

/// An RFC 3986 §3.2 authority with a non-empty host, for transports that
/// require one. The port, if present, is a string of zero or more digits.
pub fn is_authority_with_host(value: &str) -> bool {
    let host_port = value.rsplit('@').next().unwrap_or_default();
    !host_port.is_empty()
        && !host_port.starts_with(':')
        && !value.contains(['/', '?', '#'])
        && UriValidator::from_part(Part::Authority(Authority::default())).accepts(value)
}

/// A §3.3 path-abempty followed by an optional §3.4 query.
pub fn is_path_abempty_with_query(value: &str) -> bool {
    (value.is_empty() || value.starts_with(['/', '?']))
        && !value.contains('#')
        && UriValidator::from_part(Part::Path).accepts(value)
}

/// Incremental validation for NUL-terminated or fragmented fields. A caller
/// can discard the text while checking it, even if no length was signalled.
#[derive(Default)]
pub struct UriValidator {
    part: Part,
    escape: u8,
}

#[derive(Default)]
enum Part {
    #[default]
    Start,
    TagScheme(&'static [u8]),
    Scheme,
    Hierarchy,
    FirstSlash,
    Authority(Authority),
    Path,
    Query,
    Fragment,
    Invalid,
}

impl UriValidator {
    pub fn new() -> Self {
        Self::default()
    }

    /// A tag URI (RFC 4151). Check the scheme and the generic URI
    /// components. Section 3 requires readers to accept future tagging
    /// syntax, so do not enforce today's authority or date grammar.
    pub fn tag() -> Self {
        Self::from_part(Part::TagScheme(b"tag:"))
    }

    fn from_part(part: Part) -> Self {
        Self { part, escape: 0 }
    }

    fn accepts(mut self, value: &str) -> bool {
        value.bytes().all(|b| self.push(b)) && self.finish()
    }

    /// Consume one byte excluding any field terminator. False is permanent.
    pub fn push(&mut self, byte: u8) -> bool {
        if self.escape != 0 {
            if byte.is_ascii_hexdigit() {
                self.escape -= 1;
                return true;
            }
        } else if self.advance(byte) {
            // '%' stands for a single pct-encoded token in the grammar.
            // Both hex digits must arrive before the next transition.
            if byte == b'%' {
                self.escape = 2;
            }
            return true;
        }
        self.escape = 0;
        self.part = Part::Invalid;
        false
    }

    fn advance(&mut self, b: u8) -> bool {
        use Part::*;
        match &mut self.part {
            TagScheme(expected) => {
                let Some((first, rest)) = expected.split_first() else {
                    return false;
                };
                if !b.eq_ignore_ascii_case(first) {
                    return false;
                }
                self.part = if rest.is_empty() {
                    Hierarchy
                } else {
                    TagScheme(rest)
                };
            }
            Start if b.is_ascii_alphabetic() => self.part = Scheme,
            Scheme if b == b':' => self.part = Hierarchy,
            Scheme if b.is_ascii_alphanumeric() || matches!(b, b'+' | b'-' | b'.') => {}
            Hierarchy if b == b'/' => self.part = FirstSlash,
            FirstSlash if b == b'/' => self.part = Authority(Default::default()),
            Start | Scheme | Invalid => return false,
            Authority(a) if !matches!(b, b'/' | b'?' | b'#') => return a.push(b),
            Authority(a) if !a.complete() => return false,
            Fragment if b == b'#' => return false,
            _ if b == b'#' => self.part = Fragment,
            Query | Fragment => return b == b'?' || path_byte(b),
            _ if b == b'?' => self.part = Query,
            _ if path_byte(b) => self.part = Path,
            _ => return false,
        }
        true
    }

    /// Check the final component and any unfinished percent escape.
    pub fn finish(self) -> bool {
        self.escape == 0
            && match self.part {
                Part::Start | Part::TagScheme(_) | Part::Scheme | Part::Invalid => false,
                Part::Authority(a) => a.complete(),
                _ => true,
            }
    }
}

fn plain(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b"-._~!$&'()*+,;=".contains(&b)
}

fn path_byte(b: u8) -> bool {
    plain(b) || matches!(b, b'%' | b':' | b'@' | b'/')
}

#[derive(Default)]
struct Authority {
    host: Host,
    // Prior to '@', a colon can introduce either a port or more userinfo.
    committed: bool,
}

const MAX_IPV6_BYTES: usize = 6 * 5 + 15;

#[derive(Default)]
enum Host {
    #[default]
    Empty,
    Name,
    Port,
    UserInfoOnly,
    Literal,
    // Six h16 groups and a dotted-decimal ls32 is the longest IPv6 form.
    V6 {
        bytes: [u8; MAX_IPV6_BYTES],
        n: usize,
    },
    VersionStart,
    Version,
    AddressStart,
    Address,
    Bracketed,
}

impl Authority {
    fn complete(&self) -> bool {
        matches!(
            self.host,
            Host::Empty | Host::Name | Host::Port | Host::Bracketed
        )
    }

    fn push(&mut self, b: u8) -> bool {
        use Host::*;
        match &mut self.host {
            Empty if b == b'[' => {
                self.committed = true;
                self.host = Literal;
            }
            Empty | Name | Port | UserInfoOnly if b == b'@' && !self.committed => {
                self.committed = true;
                self.host = Empty;
            }
            Empty | Name if plain(b) || b == b'%' => self.host = Name,
            Empty | Name | Bracketed if b == b':' => self.host = Port,
            Port if b.is_ascii_digit() => {}
            Port | UserInfoOnly if !self.committed && (b == b':' || b == b'%' || plain(b)) => {
                self.host = UserInfoOnly
            }
            Literal if matches!(b, b'v' | b'V') => self.host = VersionStart,
            VersionStart | Version if b.is_ascii_hexdigit() => self.host = Version,
            Version if b == b'.' => self.host = AddressStart,
            AddressStart | Address if b == b':' || plain(b) => self.host = Address,
            Address if b == b']' => self.host = Bracketed,
            Literal if b == b':' || b.is_ascii_hexdigit() => {
                let mut bytes = [0; MAX_IPV6_BYTES];
                bytes[0] = b;
                self.host = V6 { bytes, n: 1 };
            }
            V6 { bytes, n } if b == b']' => {
                if !str::from_utf8(&bytes[..*n]).is_ok_and(|s| s.parse::<Ipv6Addr>().is_ok()) {
                    return false;
                }
                self.host = Bracketed;
            }
            V6 { bytes, n } if b.is_ascii_hexdigit() || matches!(b, b':' | b'.') => {
                let Some(slot) = bytes.get_mut(*n) else {
                    return false;
                };
                *slot = b;
                *n += 1;
            }
            _ => return false,
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tag_scheme_is_case_insensitive_and_allows_future_names() {
        for uri in [
            "tag:sandro@w3.org,2004-05:Sandro",
            "TaG:other+name,2024:foo%20bar?x#y",
        ] {
            assert!(UriValidator::tag().accepts(uri));
        }
        for uri in [
            "",
            "t",
            "tag",
            "tagx:example",
            "data:tag:",
            "tag:x%",
            "tag:x#f#f",
        ] {
            assert!(!UriValidator::tag().accepts(uri));
        }
        let mut bad = UriValidator::tag();
        assert!(!bad.push(b'x'));
        assert!(!bad.push(b't'));
        assert!(!bad.finish());
    }

    #[test]
    fn uri_has_a_scheme_and_preserves_component_boundaries() {
        for valid in [
            "a:",
            "x:/",
            "x://",
            "x:///absolute",
            "x://:",
            "file:///tmp/a",
            "https://:pass%2Fword:a@host:8080/a/../b%23c?x=?/@#f?",
            "s+2.-://[ffff:ffff:ffff:ffff:ffff:ffff:255.255.255.255]:",
            "u://[V012a.A~:f]/",
            "tag:user@example.org,2024-10:abc#part",
            "data:text/plain;charset=utf-8,%F0%9F%92%9A",
        ] {
            assert!(is_uri(valid), "{valid}");
        }
        for invalid in [
            "",
            "1:",
            "bad_scheme:",
            "//a:b",
            "p",
            "a:b#c#d",
            "x://:abc",
            "a://x:1%32",
            "s://@[::%25eth0]",
            "x://[v1.]",
            "x://[V1.a%22]",
            "x://[::1]@host",
            "x://u@u@h",
            "x://a[b]",
            "x://[abc]",
            "x://[::1",
            "x://[::1]a",
            "x://[::1]:a@a",
            "x:/[",
            "x:/x\\y",
            "x:中",
            "x:%",
            "x://%2/",
            "x:#%0",
            "x:/foo bar",
            "x:a\0",
        ] {
            assert!(!is_uri(invalid), "{invalid:?}");
        }
    }

    #[test]
    fn streaming_does_not_depend_on_retained_text() {
        let mut parser = UriValidator::new();
        for b in b"urn:"
            .iter()
            .copied()
            .chain(std::iter::repeat_n(b'x', 1_000_000))
        {
            assert!(parser.push(b));
        }
        assert!(parser.finish());
        let mut bad = UriValidator::new();
        for b in b"x:%" {
            assert!(bad.push(*b));
        }
        assert!(!bad.push(b'z'));
        assert!(!bad.push(b'a'));
        assert!(!bad.finish());
    }

    #[test]
    fn transport_components_are_more_restricted_than_generic_uris() {
        for value in ["", "user@", ":80", "/p", "name?x", "name#f"] {
            assert!(!is_authority_with_host(value));
        }
        for value in ["user:pass@host:", "[::1]:81", "@%41", "[vA.a]"] {
            assert!(is_authority_with_host(value));
        }
        for value in ["", "//a", "?q", "/a@b:c?x#y%20"] {
            assert_eq!(is_path_abempty_with_query(value), !value.contains('#'));
        }
        assert!(!is_path_abempty_with_query("relative"));
    }
}
