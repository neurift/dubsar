//! Turns text into searchable words. Compound identifiers are indexed whole and in parts;
//! Turkish letters are folded so "ışığı" and "isigi" are the same word.

pub fn fold(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            'ç' | 'Ç' => out.push('c'),
            'ğ' | 'Ğ' => out.push('g'),
            'ı' | 'I' | 'İ' | 'î' | 'Î' => out.push('i'),
            'ö' | 'Ö' => out.push('o'),
            'ş' | 'Ş' => out.push('s'),
            'ü' | 'Ü' | 'û' | 'Û' => out.push('u'),
            'â' | 'Â' => out.push('a'),
            '\u{307}' => {}
            _ => out.extend(c.to_lowercase()),
        }
    }
    out
}

/// Splits an identifier into its parts: `my_httpServerCS` -> my, http, Server, CS
fn split_identifier(name: &str) -> Vec<&str> {
    let chars: Vec<(usize, char)> = name.char_indices().collect();
    let mut parts = Vec::new();
    let mut start = 0;
    for i in 0..chars.len() {
        let (at, c) = chars[i];
        if c == '_' {
            if start < at {
                parts.push(&name[start..at]);
            }
            start = at + 1;
        } else if i > 0 && c.is_uppercase() && at > start {
            let prev = chars[i - 1].1;
            let next_is_lower = chars.get(i + 1).is_some_and(|x| x.1.is_lowercase());
            if prev.is_lowercase()
                || prev.is_ascii_digit()
                || (prev.is_uppercase() && next_is_lower)
            {
                parts.push(&name[start..at]);
                start = at;
            }
        }
    }
    if start < name.len() {
        parts.push(&name[start..]);
    }
    parts
}

pub fn identifiers(text: &str) -> impl Iterator<Item = &str> {
    text.split(|c: char| !(c.is_alphanumeric() || c == '_' || c == '\u{307}'))
        .filter(|s| !s.is_empty())
}

/// Calls `emit(word, is_compound)` for every word.
pub fn words(text: &str, mut emit: impl FnMut(String, bool)) {
    for name in identifiers(text) {
        let parts = split_identifier(name);
        if parts.len() > 1 {
            emit(fold(name.trim_matches('_')), true);
        }
        for part in parts {
            if part.chars().count() >= 2 {
                emit(fold(part), false);
            }
        }
    }
}

/// The same in every run and every version, unlike the hashes of the standard library.
pub fn plain_hash(text: &str) -> u64 {
    text.bytes().fold(0xcbf2_9ce4_8422_2325, |h, b| {
        (h ^ u64::from(b)).wrapping_mul(0x100_0000_01b3)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn all(s: &str) -> Vec<String> {
        let mut out = vec![];
        words(s, |w, _| out.push(w));
        out
    }

    #[test]
    fn compound_is_indexed_whole_and_in_parts() {
        assert_eq!(
            all("my_skyVolumeCS"),
            ["my_skyvolumecs", "my", "sky", "volume", "cs"]
        );
        assert_eq!(all("GameInput"), ["gameinput", "game", "input"]);
        assert_eq!(all("HTTPServer"), ["httpserver", "http", "server"]);
    }

    #[test]
    fn turkish_letters_are_folded() {
        assert_eq!(all("Kâhya ışığı İĞNE"), ["kahya", "isigi", "igne"]);
    }
}
