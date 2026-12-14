//! Works out what kind of download the user pasted (Task 1.1).

use std::path::PathBuf;

use serde::Serialize;
use url::Url;

/// Where a download comes from.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "type", content = "value", rename_all = "snake_case")]
pub enum Source {
    Http(Url),
    Magnet(String),
    TorrentFile(PathBuf),
}

/// Why an input is not something the app can download. The text is shown to the user.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum SourceError {
    #[error("Nothing to download: the box is empty.")]
    Empty,
    #[error("This magnet link has no torrent hash (xt=urn:btih:...).")]
    MagnetWithoutHash,
    #[error("Links that start with \"{0}:\" are not supported yet.")]
    UnsupportedScheme(String),
    #[error("This is not a web link, a magnet link or a .torrent file.")]
    Unrecognized,
}

/// Classifies pasted text as an HTTP(S) link, a magnet link or a `.torrent` file path.
/// Does not touch the disk or the network: the engine checks that the file exists.
pub fn detect_source(input: &str) -> Result<Source, SourceError> {
    // Windows "Copy as path" wraps the path in double quotes.
    let s = input.trim().trim_matches('"').trim();
    if s.is_empty() {
        return Err(SourceError::Empty);
    }

    let url = Url::parse(s).ok();
    if let Some(url) = &url {
        match url.scheme() {
            "http" | "https" => return Ok(Source::Http(url.clone())),
            "magnet" => {
                let has_hash = url.query_pairs().any(|(k, v)| {
                    let v = v.to_ascii_lowercase();
                    k == "xt" && (v.starts_with("urn:btih:") || v.starts_with("urn:btmh:"))
                });
                return if has_hash {
                    Ok(Source::Magnet(s.to_string()))
                } else {
                    Err(SourceError::MagnetWithoutHash)
                };
            }
            _ => {}
        }
    }

    if s.to_ascii_lowercase().ends_with(".torrent") {
        return Ok(Source::TorrentFile(PathBuf::from(s)));
    }

    match url {
        // A one-letter "scheme" is a Windows drive letter (C:\...), not a link.
        Some(url) if url.scheme().len() > 1 => {
            Err(SourceError::UnsupportedScheme(url.scheme().to_string()))
        }
        _ => Err(SourceError::Unrecognized),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const HASH: &str = "dd8255ecdc7ca55fb0bbf81323d87062db1f6d1c";

    #[test]
    fn http_and_https() {
        for link in ["http://example.com/a.iso", "https://example.com/a.iso?x=1"] {
            assert_eq!(
                detect_source(link),
                Ok(Source::Http(Url::parse(link).unwrap()))
            );
        }
        // Uppercase scheme and surrounding spaces still work.
        assert!(matches!(
            detect_source("  HTTPS://example.com/a  "),
            Ok(Source::Http(_))
        ));
        // A link to a .torrent file is still an HTTP download.
        assert!(matches!(
            detect_source("https://example.com/x.torrent"),
            Ok(Source::Http(_))
        ));
    }

    #[test]
    fn magnet() {
        let link = format!("magnet:?xt=urn:btih:{HASH}&dn=debian");
        assert_eq!(detect_source(&link), Ok(Source::Magnet(link.clone())));
        let v2 = "magnet:?xt=urn:btmh:1220abcd";
        assert_eq!(detect_source(v2), Ok(Source::Magnet(v2.to_string())));
        assert_eq!(
            detect_source("magnet:?dn=no-hash"),
            Err(SourceError::MagnetWithoutHash)
        );
    }

    #[test]
    fn torrent_paths() {
        for path in [
            r"C:\Users\me\Downloads\debian.torrent",
            "/home/me/debian.TORRENT",
            "debian.torrent",
        ] {
            assert_eq!(
                detect_source(path),
                Ok(Source::TorrentFile(PathBuf::from(path)))
            );
        }
        assert_eq!(
            detect_source(r#""C:\My Files\a.torrent""#),
            Ok(Source::TorrentFile(PathBuf::from(r"C:\My Files\a.torrent")))
        );
    }

    #[test]
    fn garbage() {
        assert_eq!(detect_source(""), Err(SourceError::Empty));
        assert_eq!(detect_source("  \"\"  "), Err(SourceError::Empty));
        assert_eq!(detect_source("hello world"), Err(SourceError::Unrecognized));
        assert_eq!(detect_source(r"C:\a\b.zip"), Err(SourceError::Unrecognized));
        assert_eq!(
            detect_source("ftp://example.com/a.iso"),
            Err(SourceError::UnsupportedScheme("ftp".into()))
        );
    }
}
