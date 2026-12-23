//! `android.net.Uri`: the parts of a URI
//! string, parsed as `Uri.StringUri`, `OpaqueUri` and `HierarchicalUri`
//! parse it, and decoded as `UriCodec.decode` decodes them (sources at
//! `android-16.0.0_r1`, `frameworks/base/core/java/android/net`). A
//! parcelled `Uri` is its type and its string, whichever class wrote it.

/// A URI and the class it was parcelled as.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Uri {
    kind: Kind,
    string: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    /// `Uri.parse`'s: every part is parsed from the string.
    String,
    /// `Uri.fromParts`: a scheme, a scheme-specific part and a fragment.
    Opaque,
    /// `Uri.Builder`'s: the parts of a hierarchical URI, the path made
    /// absolute when there is a scheme or an authority.
    Hierarchical,
}

impl Uri {
    /// `Uri.parse`.
    pub fn parse(string: &str) -> Uri {
        Uri {
            kind: Kind::String,
            string: string.to_owned(),
        }
    }

    /// The string `toString` returns for a URI read from a parcel.
    pub fn as_str(&self) -> &str {
        &self.string
    }

    /// `findSchemeSeparator`.
    fn ssi(&self) -> Option<usize> {
        self.string.find(':')
    }

    /// `findFragmentSeparator`: the first `#` from the scheme separator on.
    fn fsi(&self) -> Option<usize> {
        let from = self.ssi().unwrap_or(0);
        self.string[from..].find('#').map(|i| from + i)
    }

    pub fn scheme(&self) -> Option<&str> {
        self.ssi().map(|ssi| &self.string[..ssi])
    }

    /// `StringUri.parseSsp`.
    fn encoded_ssp(&self) -> String {
        let start = self.ssi().map_or(0, |ssi| ssi + 1);
        match self.fsi() {
            Some(fsi) if fsi >= start => self.string[start..fsi].to_owned(),
            Some(_) => String::new(),
            None => self.string[start..].to_owned(),
        }
    }

    /// `StringUri.parseAuthority`: what follows `//` after the scheme
    /// separator, up to a path, query or fragment.
    pub fn encoded_authority(&self) -> Option<&str> {
        if self.kind == Kind::Opaque {
            return None;
        }
        let s = self.string.as_bytes();
        let start = self.ssi().map_or(0, |ssi| ssi + 1);
        if s.len() > start + 1 && s[start] == b'/' && s[start + 1] == b'/' {
            let from = start + 2;
            let end = s[from..]
                .iter()
                .position(|c| matches!(c, b'/' | b'\\' | b'?' | b'#'))
                .map_or(s.len(), |i| from + i);
            Some(&self.string[from..end])
        } else {
            None
        }
    }

    /// The decoded authority.
    pub fn authority(&self) -> Option<String> {
        self.encoded_authority().map(decode)
    }

    /// `StringUri.parsePath`, made absolute for a `HierarchicalUri`.
    fn encoded_path(&self) -> Option<String> {
        if self.kind == Kind::Opaque {
            return None;
        }
        let s = self.string.as_bytes();
        let ssi = self.ssi();
        let mut start = ssi.map_or(0, |ssi| ssi + 1);
        if ssi.is_some() && (start == s.len() || s[start] != b'/') {
            return None;
        }
        if s.len() > start + 1 && s[start] == b'/' && s[start + 1] == b'/' {
            start += 2;
            loop {
                match s.get(start) {
                    None | Some(b'/' | b'\\') => break,
                    Some(b'?' | b'#') => return Some(self.absolute(String::new())),
                    Some(_) => start += 1,
                }
            }
        }
        let end = s[start..]
            .iter()
            .position(|c| matches!(c, b'?' | b'#'))
            .map_or(s.len(), |i| start + i);
        Some(self.absolute(self.string[start..end].to_owned()))
    }

    /// `HierarchicalUri.generatePath`: a path without a leading `/` gets
    /// one when the URI has a scheme or an authority.
    fn absolute(&self, path: String) -> String {
        let has_scheme_or_authority = self.scheme().is_some_and(|s| !s.is_empty())
            || self.encoded_authority().is_some_and(|a| !a.is_empty());
        if matches!(self.kind, Kind::Hierarchical)
            && has_scheme_or_authority
            && !path.is_empty()
            && !path.starts_with('/')
        {
            format!("/{path}")
        } else {
            path
        }
    }

    /// `StringUri.parseQuery`.
    fn encoded_query(&self) -> Option<&str> {
        if self.kind == Kind::Opaque {
            return None;
        }
        let from = self.ssi().unwrap_or(0);
        let qsi = from + self.string[from..].find('?')?;
        match self.fsi() {
            None => Some(&self.string[qsi + 1..]),
            Some(fsi) if fsi < qsi => None,
            Some(fsi) => Some(&self.string[qsi + 1..fsi]),
        }
    }

    /// `isHierarchical`.
    fn is_hierarchical(&self) -> bool {
        match self.kind {
            Kind::Opaque => false,
            Kind::Hierarchical => true,
            Kind::String => self
                .ssi()
                .is_none_or(|ssi| self.string.as_bytes().get(ssi + 1) == Some(&b'/')),
        }
    }

    /// `getUserInfo`: the decoded part of the authority before its last
    /// `@`.
    pub fn user_info(&self) -> Option<String> {
        let authority = self.encoded_authority()?;
        authority.rfind('@').map(|end| decode(&authority[..end]))
    }

    /// `buildUpon().encodedAuthority(authority).build()`: a hierarchical
    /// URI with its authority replaced (none for null), its path made
    /// absolute and an empty query or fragment left out, as
    /// `HierarchicalUri` writes it; an opaque one as `OpaqueUri` writes it.
    pub fn with_encoded_authority(&self, authority: Option<&str>) -> Uri {
        let mut string = self.scheme().map(|s| format!("{s}:")).unwrap_or_default();
        let fragment = self
            .fsi()
            .map(|fsi| &self.string[fsi + 1..])
            .filter(|f| !f.is_empty());
        if !self.is_hierarchical() {
            string.push_str(&self.encoded_ssp());
            if let Some(fragment) = fragment {
                string.push('#');
                string.push_str(fragment);
            }
            return Uri {
                kind: Kind::Opaque,
                string,
            };
        }
        if let Some(authority) = authority {
            string.push_str("//");
            string.push_str(authority);
        }
        let path = self.encoded_path().unwrap_or_default();
        if !path.is_empty()
            && !path.starts_with('/')
            && (self.scheme().is_some() || authority.is_some())
        {
            string.push('/');
        }
        string.push_str(&path);
        if let Some(query) = self.encoded_query().filter(|q| !q.is_empty()) {
            string.push('?');
            string.push_str(query);
        }
        if let Some(fragment) = fragment {
            string.push('#');
            string.push_str(fragment);
        }
        Uri {
            kind: Kind::Hierarchical,
            string,
        }
    }
}

/// `Uri.encode`: what is not an unreserved character escaped.
pub fn encode(value: &str) -> String {
    let mut encoded = String::new();
    for &byte in value.as_bytes() {
        let character = char::from(byte);
        if byte.is_ascii_alphanumeric() || "_-!.~'()*".contains(character) {
            encoded.push(character);
        } else {
            encoded.push('%');
            encoded.push_str(&format!("{byte:02X}"));
        }
    }
    encoded
}

/// `Integer.parseInt`.
pub fn parse_int(s: &str) -> Option<i32> {
    let digits = s.strip_prefix(['-', '+']).unwrap_or(s);
    if digits.is_empty() || !digits.bytes().all(|c| c.is_ascii_digit()) {
        return None;
    }
    s.parse().ok()
}

/// `Uri.decode`: `UriCodec.decode(s, false, UTF_8, false)`. An invalid
/// escape becomes U+FFFD; as in the original, a `%` followed by a
/// non-hex digit still adds the (partial) byte it was decoding, and an
/// escape cut off by the end of the string ends the decoding.
pub fn decode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut bytes: Vec<u8> = Vec::new();
    let flush = |out: &mut String, bytes: &mut Vec<u8>| {
        if !bytes.is_empty() {
            out.push_str(&String::from_utf8_lossy(bytes));
            bytes.clear();
        }
    };
    let mut chars = s.chars();
    while let Some(c) = chars.next() {
        if c != '%' {
            flush(&mut out, &mut bytes);
            out.push(c);
            continue;
        }
        let mut value: u8 = 0;
        for _ in 0..2 {
            let Some(c) = chars.next() else {
                flush(&mut out, &mut bytes);
                out.push('\u{fffd}');
                return out;
            };
            match c.to_digit(16) {
                Some(d) => value = value.wrapping_mul(16).wrapping_add(d as u8),
                None => {
                    flush(&mut out, &mut bytes);
                    out.push('\u{fffd}');
                    break;
                }
            }
        }
        bytes.push(value);
    }
    flush(&mut out, &mut bytes);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_uris() {
        let uri = Uri::parse("https://user@Example.com:8080/a%20b/c?x=1&y=2#frag");
        assert_eq!(uri.scheme(), Some("https"));
        assert_eq!(uri.authority().as_deref(), Some("user@Example.com:8080"));
        assert_eq!(uri.encoded_path().as_deref(), Some("/a%20b/c"));
        assert_eq!(uri.encoded_query(), Some("x=1&y=2"));
        let uri = Uri::parse("mailto:someone@example.com#x");
        assert_eq!(uri.scheme(), Some("mailto"));
        assert_eq!(uri.authority(), None);
        assert_eq!(uri.encoded_path(), None);
        assert_eq!(uri.encoded_query(), None);
        assert_eq!(uri.encoded_ssp(), "someone@example.com");
    }

    #[test]
    fn parses_edge_cases() {
        // A scheme only, a relative URI, an authority with no path.
        let uri = Uri::parse("scheme1:");
        assert_eq!((uri.scheme(), uri.encoded_path()), (Some("scheme1"), None));
        assert_eq!(uri.encoded_ssp(), "");
        let uri = Uri::parse("a/b?c");
        assert_eq!(uri.scheme(), None);
        assert_eq!(uri.encoded_path().as_deref(), Some("a/b"));
        let uri = Uri::parse("http://host?q");
        assert_eq!(uri.encoded_authority(), Some("host"));
        assert_eq!(uri.encoded_path().as_deref(), Some(""));
        assert_eq!(Uri::parse("scheme1://").encoded_authority(), Some(""));
        let uri = Uri::parse("http://h\\p");
        assert_eq!(uri.encoded_path().as_deref(), Some("\\p"));
    }

    #[test]
    fn decodes_as_uri_codec() {
        assert_eq!(decode("a%41b"), "aAb");
        assert_eq!(decode("%E2%82%AC"), "\u{20ac}");
        assert_eq!(decode("+"), "+");
        assert_eq!(decode("%zz"), "\u{fffd}\0z");
        assert_eq!(decode("ab%4"), "ab\u{fffd}");
        assert_eq!(decode("%FF"), "\u{fffd}");
    }

    #[test]
    fn builds_upon_a_uri_with_another_authority() {
        let uri = Uri::parse("content://10@a.b/x%20y?q#f");
        assert_eq!(uri.user_info().as_deref(), Some("10"));
        let built = uri.with_encoded_authority(Some(&encode("a.b")));
        assert_eq!(
            (built.as_str(), built.kind),
            ("content://a.b/x%20y?q#f", Kind::Hierarchical)
        );
        assert_eq!(
            Uri::parse("content://a.b?#")
                .with_encoded_authority(Some("a.b"))
                .as_str(),
            "content://a.b"
        );
        assert_eq!(
            Uri::parse("content://a:1/x")
                .with_encoded_authority(Some(&encode("a:1")))
                .as_str(),
            "content://a%3A1/x"
        );
        assert_eq!(
            Uri::parse("content:x#")
                .with_encoded_authority(Some("y"))
                .as_str(),
            "content:x"
        );
        assert_eq!(Uri::parse("content://a.b/x").user_info(), None);
    }
}
