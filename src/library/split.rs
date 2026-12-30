//! Splitting an album artist that names several artists.
//!
//! The rules are audiocontrol's, so that both name the same artists.

pub const DEFAULT_SEPARATORS: &[&str] =
    &[",", "&", " feat ", " feat.", " featuring ", " with "];

const MAX_PARTS: usize = 32;
const MAX_NAME_BYTES: usize = 256;

/// Split at the separators alone. Wrong for "Emerson, Lake & Palmer", which
/// nothing in the name can tell; enrichment corrects it later.
pub fn split(name: &str, separators: &[String]) -> Vec<String> {
    let mut parts = vec![name];
    for sep in separators.iter().filter(|s| !s.is_empty()) {
        parts = parts.iter().flat_map(|p| p.split(sep.as_str())).collect();
    }
    let mut out: Vec<String> = Vec::new();
    for part in parts.iter().map(|p| p.trim()) {
        if !part.is_empty()
            && !part.to_lowercase().starts_with("feat.")
            && !out.iter().any(|o| o == part)
        {
            out.push(part.to_string());
        }
    }
    out
}

/// A claimed split, trimmed and without repeats. A claim with anything wrong
/// in it is refused whole: half of one is worse than none.
pub fn normalise_claim(parts: &[String]) -> Option<Vec<String>> {
    if parts.is_empty() || parts.len() > MAX_PARTS {
        return None;
    }
    let mut out: Vec<String> = Vec::new();
    for part in parts.iter().map(|p| p.trim()) {
        if part.is_empty() || part.len() > MAX_NAME_BYTES {
            return None;
        }
        if !out.iter().any(|o| o == part) {
            out.push(part.to_string());
        }
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splits_like_audiocontrol() {
        let seps: Vec<String> = DEFAULT_SEPARATORS.iter().map(|s| s.to_string()).collect();
        for (name, want) in [
            ("A", &["A"][..]),
            ("A, B & C", &["A", "B", "C"]),
            ("A feat. B", &["A", "B"]),
            ("A featuring B with C", &["A", "B", "C"]),
            ("Witherspoon", &["Witherspoon"]),
            ("A, A", &["A"]),
        ] {
            assert_eq!(split(name, &seps), want, "{name}");
        }
        assert_eq!(split("A, B", &[String::new()]), ["A, B"]);
    }
}
