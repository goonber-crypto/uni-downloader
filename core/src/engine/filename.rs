//! File names for HTTP downloads: from the server's Content-Disposition header or the
//! URL, made safe for every OS and unique in the destination folder.

use std::path::{Path, PathBuf};

use percent_encoding::percent_decode_str;
use url::Url;

/// Longest name we create, in bytes. Most file systems allow 255.
const MAX_NAME_BYTES: usize = 200;

/// File name from a `Content-Disposition` header value, if it has one.
/// Prefers RFC 5987 `filename*=UTF-8''...` over plain `filename=`.
pub fn from_content_disposition(value: &str) -> Option<String> {
    let mut plain = None;
    for part in split_params(value) {
        let Some((key, val)) = part.split_once('=') else {
            continue;
        };
        let key = key.trim().to_ascii_lowercase();
        let val = val.trim();
        if key == "filename*" {
            // charset'language'percent-encoded
            let mut it = val.splitn(3, '\'');
            if let (Some(charset), Some(_lang), Some(encoded)) = (it.next(), it.next(), it.next()) {
                let bytes: Vec<u8> = percent_decode_str(encoded).collect();
                let name = if charset.eq_ignore_ascii_case("utf-8") {
                    String::from_utf8_lossy(&bytes).into_owned()
                } else {
                    // ISO-8859-1: each byte is one code point.
                    bytes.iter().map(|&b| b as char).collect()
                };
                if !name.trim().is_empty() {
                    return Some(name);
                }
            }
        } else if key == "filename" && plain.is_none() {
            let v = val.trim_matches('"').replace("\\\"", "\"");
            if !v.trim().is_empty() {
                plain = Some(v);
            }
        }
    }
    plain
}

/// Splits header parameters on `;`, ignoring semicolons inside quotes.
fn split_params(value: &str) -> Vec<&str> {
    let mut parts = Vec::new();
    let (mut start, mut quoted) = (0, false);
    for (i, c) in value.char_indices() {
        match c {
            '"' => quoted = !quoted,
            ';' if !quoted => {
                parts.push(&value[start..i]);
                start = i + 1;
            }
            _ => {}
        }
    }
    parts.push(&value[start..]);
    parts
}

/// Last non-empty path segment of a URL, percent-decoded.
pub fn from_url(url: &Url) -> Option<String> {
    let seg = url.path_segments()?.rev().find(|s| !s.is_empty())?;
    let name = percent_decode_str(seg).decode_utf8_lossy().into_owned();
    (!name.trim().is_empty()).then_some(name)
}

/// Makes a name safe on Windows, macOS and Linux: no path separators, no characters
/// Windows forbids, no reserved device names, no trailing dots or spaces, bounded length.
pub fn sanitize(name: &str) -> String {
    let mut s: String = name
        .chars()
        .map(|c| match c {
            '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*' => '_',
            c if c.is_control() => '_',
            c => c,
        })
        .collect();
    s = s.trim().trim_end_matches(['.', ' ']).to_string();
    if s.is_empty() || s == "." || s == ".." {
        s = "download".into();
    }
    let stem = s
        .split('.')
        .next()
        .unwrap_or("")
        .trim_end()
        .to_ascii_uppercase();
    let reserved = matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL")
        || ((stem.starts_with("COM") || stem.starts_with("LPT"))
            && stem.len() == 4
            && stem.as_bytes()[3].is_ascii_digit());
    if reserved {
        s.insert(0, '_');
    }
    truncate_keeping_extension(s)
}

fn truncate_keeping_extension(s: String) -> String {
    if s.len() <= MAX_NAME_BYTES {
        return s;
    }
    let (stem, ext) = match s.rfind('.') {
        Some(i) if s.len() - i <= 16 => (&s[..i], &s[i..]),
        _ => (s.as_str(), ""),
    };
    let mut cut = MAX_NAME_BYTES - ext.len();
    while !stem.is_char_boundary(cut) {
        cut -= 1;
    }
    format!("{}{}", &stem[..cut], ext)
}

/// `name`, or `name (1).ext`, `name (2).ext`... : the first for which `taken` is false.
pub fn unique(dir: &Path, name: &str, taken: impl Fn(&Path) -> bool) -> PathBuf {
    let (stem, ext) = match name.rfind('.') {
        Some(i) if i > 0 => (&name[..i], &name[i..]),
        _ => (name, ""),
    };
    (0..)
        .map(|n| match n {
            0 => dir.join(name),
            n => dir.join(format!("{stem} ({n}){ext}")),
        })
        .find(|p| !taken(p))
        .expect("unbounded range")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn content_disposition() {
        let cd = |v| from_content_disposition(v);
        assert_eq!(
            cd("attachment; filename=\"a b.zip\""),
            Some("a b.zip".into())
        );
        assert_eq!(
            cd("attachment; filename=plain.iso"),
            Some("plain.iso".into())
        );
        assert_eq!(
            cd("attachment; filename=\"fallback.txt\"; filename*=UTF-8''%E2%82%AC%20rates.txt"),
            Some("€ rates.txt".into())
        );
        assert_eq!(
            cd("attachment; filename=\"semi;colon.txt\""),
            Some("semi;colon.txt".into())
        );
        assert_eq!(cd("inline"), None);
        assert_eq!(cd("attachment; filename=\"\""), None);
    }

    #[test]
    fn url_names() {
        let u = |s| from_url(&Url::parse(s).unwrap());
        assert_eq!(
            u("https://x.org/dir/My%20File.iso?x=1"),
            Some("My File.iso".into())
        );
        assert_eq!(u("https://x.org/dir/"), Some("dir".into()));
        assert_eq!(u("https://x.org/"), None);
    }

    #[test]
    fn sanitizes_for_windows() {
        assert_eq!(
            sanitize("a<b>c:d\"e/f\\g|h?i*j.txt"),
            "a_b_c_d_e_f_g_h_i_j.txt"
        );
        assert_eq!(sanitize("CON"), "_CON");
        assert_eq!(sanitize("com1.txt"), "_com1.txt");
        assert_eq!(sanitize("COMPUTER.txt"), "COMPUTER.txt");
        assert_eq!(sanitize("name. . "), "name");
        assert_eq!(sanitize("../.."), ".._");
        assert_eq!(sanitize(""), "download");
        assert_eq!(sanitize("tab\there"), "tab_here");
        let long = format!("{}.iso", "x".repeat(300));
        let s = sanitize(&long);
        assert!(s.len() <= MAX_NAME_BYTES && s.ends_with(".iso"));
        let wide = "é".repeat(150); // 300 bytes, 2 per char
        assert!(sanitize(&wide).len() <= MAX_NAME_BYTES);
    }

    #[test]
    fn unique_names() {
        let dir = Path::new("d");
        let taken = |p: &Path| p == Path::new("d/a.zip") || p == Path::new("d/a (1).zip");
        assert_eq!(unique(dir, "a.zip", taken), Path::new("d/a (2).zip"));
        assert_eq!(unique(dir, "b", taken), Path::new("d/b"));
        assert_eq!(
            unique(dir, ".hidden", |p| p == Path::new("d/.hidden")),
            Path::new("d/.hidden (1)")
        );
    }
}
