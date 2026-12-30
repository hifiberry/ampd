//! Addresses of HTTP servers, as much of them as music needs.

use std::io::{Error, Result};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Url {
    pub tls: bool,
    /// Without brackets, for connecting.
    pub host: String,
    pub port: u16,
    /// `user:password`, still percent-encoded.
    pub login: Option<String>,
    /// The path and what follows it.
    pub target: String,
}

impl Url {
    pub fn parse(text: &str) -> Result<Url> {
        let bad = || Error::other(format!("not an address ampd can play: {text}"));
        let (scheme, rest) = text.split_once("://").ok_or_else(bad)?;
        let tls = match scheme.to_ascii_lowercase().as_str() {
            "http" => false,
            "https" => true,
            _ => return Err(bad()),
        };
        // A line break would add lines to the request.
        if text.chars().any(char::is_control) {
            return Err(bad());
        }
        let rest = rest.split('#').next().unwrap_or_default();
        let (place, target) = rest.split_at(rest.find(['/', '?']).unwrap_or(rest.len()));
        let (login, place) = place.rsplit_once('@').map_or((None, place), |(l, p)| (Some(l.to_string()), p));
        let (host, port) = match place.strip_prefix('[').and_then(|p| p.split_once(']')) {
            Some((host, port)) => (host, port.strip_prefix(':')),
            None => place.rsplit_once(':').map_or((place, None), |(h, p)| (h, Some(p))),
        };
        let port = match port {
            None | Some("") => if tls { 443 } else { 80 },
            Some(p) => p.parse().map_err(|_| bad())?,
        };
        if host.is_empty() || host.contains([' ', '\\']) {
            return Err(bad());
        }
        let slash = if target.starts_with('/') { "" } else { "/" };
        Ok(Url { tls, host: host.into(), port, login, target: format!("{slash}{}", encode(target)) })
    }

    pub fn path(&self) -> &str {
        self.target.split('?').next().unwrap_or_default()
    }

    /// For the Host header.
    pub fn authority(&self) -> String {
        let host = if self.host.contains(':') { format!("[{}]", self.host) } else { self.host.clone() };
        if self.port == if self.tls { 443 } else { 80 } { host } else { format!("{host}:{}", self.port) }
    }

    /// An address as found in a document that came from this one.
    pub fn join(&self, reference: &str) -> Result<Url> {
        let reference = reference.trim();
        if reference.split_once("://").is_some_and(|(s, _)| s.chars().all(|c| c.is_ascii_alphanumeric())) {
            return Url::parse(reference);
        }
        if let Some(rest) = reference.strip_prefix("//") {
            return Url::parse(&format!("{}://{rest}", if self.tls { "https" } else { "http" }));
        }
        if reference.chars().any(char::is_control) {
            return Err(Error::other("not an address"));
        }
        let (path, query) = reference.split_at(reference.find('?').unwrap_or(reference.len()));
        let full = match path {
            "" => self.path().to_string(),
            p if p.starts_with('/') => p.to_string(),
            p => format!("{}/{p}", self.path().rsplit_once('/').map_or("", |(d, _)| d)),
        };
        let mut parts: Vec<&str> = Vec::new();
        for part in full.split('/').skip(1) {
            match part {
                ".." => drop(parts.pop()),
                "." => {}
                p => parts.push(p),
            }
        }
        Ok(Url { target: encode(&format!("/{}{query}", parts.join("/"))), ..self.clone() })
    }
}

/// Encode what may not be in a request. What is encoded already stays so.
fn encode(s: &str) -> String {
    s.bytes().map(|b| if b > b' ' && b < 0x7f { char::from(b).to_string() } else { format!("%{b:02X}") }).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn addresses() {
        let u = Url::parse("HTTP://user:p%40ss@Example.org:8000/a b/ü.mp3?x=1#frag").unwrap();
        assert_eq!((u.host.as_str(), u.port, u.target.as_str()), ("Example.org", 8000, "/a%20b/%C3%BC.mp3?x=1"));
        assert_eq!(u.login.as_deref(), Some("user:p%40ss"));
        let u = Url::parse("https://[::1]?q").unwrap();
        assert_eq!((u.host.as_str(), u.port, u.target.as_str(), u.authority().as_str()), ("::1", 443, "/?q", "[::1]"));
        for bad in ["file:///etc/passwd", "ftp://x/", "http://", "http://x:99999/", "x.mp3", "http://a/\r\nX: y", "http://a b/"] {
            assert!(Url::parse(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn references_are_seen_from_the_document() {
        let u = Url::parse("https://h/a/b/list.m3u8?token=1").unwrap();
        for (reference, want) in [("x.ts", "/a/b/x.ts"), ("../x.ts?y=2", "/a/x.ts?y=2"), ("/x", "/x"), ("./c/../x", "/a/b/x"),
            ("../../../x", "/x"), ("x?u=http://z/", "/a/b/x?u=http://z/")] {
            assert_eq!(u.join(reference).unwrap().target, want, "{reference}");
        }
        assert_eq!(u.join("//other/x").unwrap(), Url::parse("https://other/x").unwrap());
        assert!(u.join("file:///etc/passwd").is_err());
    }
}
