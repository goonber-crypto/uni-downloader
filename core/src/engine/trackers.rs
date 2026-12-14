//! Removes UDP trackers from magnet links and .torrent files. librqbit 9.1 sends UDP
//! tracker requests around its SOCKS proxy, so on route Tunnel they would show the real
//! IP to the tracker. HTTP(S) trackers go through the proxy and stay.

use std::path::Path;

use percent_encoding::percent_decode_str;

/// Nesting deeper than this is not a real torrent file (and would overflow the stack).
const MAX_DEPTH: usize = 64;

fn is_udp(url: &[u8]) -> bool {
    let url = String::from_utf8_lossy(url);
    url.trim_start().to_ascii_lowercase().starts_with("udp:")
}

/// The magnet link without its `udp://` trackers; everything else is kept as written.
pub(crate) fn strip_udp_magnet(magnet: &str) -> String {
    let Some((head, query)) = magnet.split_once('?') else {
        return magnet.to_owned();
    };
    let kept: Vec<&str> = query
        .split('&')
        .filter(|param| {
            let Some((key, value)) = param.split_once('=') else {
                return true;
            };
            // `tr.1=` is an old numbered form of `tr=`.
            let tracker = key == "tr" || key.starts_with("tr.");
            !(tracker && is_udp(&percent_decode_str(value).collect::<Vec<u8>>()))
        })
        .collect();
    format!("{head}?{}", kept.join("&"))
}

/// The .torrent file without its `udp://` trackers, or `None` if it is not bencoded.
/// Every other byte stays the same, so the info hash does not change.
pub(crate) fn strip_udp_torrent(data: &[u8]) -> Option<Vec<u8>> {
    if data.first() != Some(&b'd') {
        return None;
    }
    let mut out = vec![b'd'];
    let mut pos = 1;
    while *data.get(pos)? != b'e' {
        let key_end = skip(data, pos, 1)?;
        let value_end = skip(data, key_end, 1)?;
        match string_at(data, pos)? {
            b"announce" => {
                if !is_udp(string_at(data, key_end)?) {
                    out.extend_from_slice(&data[pos..value_end]);
                }
            }
            b"announce-list" => {
                if let Some(list) = strip_list(&data[key_end..value_end]) {
                    out.extend_from_slice(&data[pos..key_end]);
                    out.extend_from_slice(&list);
                }
            }
            _ => out.extend_from_slice(&data[pos..value_end]),
        }
        pos = value_end;
    }
    out.push(b'e');
    Some(out)
}

/// An `announce-list` (a list of tiers, each a list of URLs) without UDP URLs and empty
/// tiers; `None` when nothing is left.
fn strip_list(list: &[u8]) -> Option<Vec<u8>> {
    if list.first() != Some(&b'l') {
        return None;
    }
    let mut out = vec![b'l'];
    let mut pos = 1;
    while *list.get(pos)? != b'e' {
        let tier_end = skip(list, pos, 2)?;
        if list[pos] == b'l' {
            let mut tier = vec![b'l'];
            let mut p = pos + 1;
            while list[p] != b'e' {
                let end = skip(list, p, 3)?;
                if list[p].is_ascii_digit() && !is_udp(string_at(list, p)?) {
                    tier.extend_from_slice(&list[p..end]);
                }
                p = end;
            }
            if tier.len() > 1 {
                out.extend_from_slice(&tier);
                out.push(b'e');
            }
        }
        pos = tier_end;
    }
    (out.len() > 1).then(|| {
        out.push(b'e');
        out
    })
}

/// The end of the bencoded value that starts at `pos`.
fn skip(d: &[u8], pos: usize, depth: usize) -> Option<usize> {
    match *d.get(pos)? {
        b'i' => Some(pos + d[pos..].iter().position(|&c| c == b'e')? + 1),
        b'l' | b'd' if depth < MAX_DEPTH => {
            let mut p = pos + 1;
            while *d.get(p)? != b'e' {
                p = skip(d, p, depth + 1)?;
            }
            Some(p + 1)
        }
        b'0'..=b'9' => {
            let colon = pos + d[pos..].iter().position(|&c| c == b':')?;
            let len: usize = std::str::from_utf8(&d[pos..colon]).ok()?.parse().ok()?;
            let end = colon.checked_add(1)?.checked_add(len)?;
            (end <= d.len()).then_some(end)
        }
        _ => None,
    }
}

/// The bytes of the bencoded string at `pos`.
fn string_at(d: &[u8], pos: usize) -> Option<&[u8]> {
    if !d.get(pos)?.is_ascii_digit() {
        return None;
    }
    let colon = pos + d[pos..].iter().position(|&c| c == b':')?;
    Some(&d[colon + 1..skip(d, pos, 0)?])
}

/// Strips UDP trackers from the torrents the session restores at start: the saved
/// .torrent files and the tracker lists in `session.json` (used for magnets saved before
/// their file list arrived).
pub(crate) fn strip_saved(folder: &Path) -> std::io::Result<()> {
    let Ok(dir) = std::fs::read_dir(folder) else {
        return Ok(()); // first start: nothing saved yet
    };
    for entry in dir.flatten() {
        let path = entry.path();
        match path.extension().and_then(|e| e.to_str()) {
            Some("torrent") => {
                let data = std::fs::read(&path)?;
                if let Some(new) = strip_udp_torrent(&data)
                    && new != data
                {
                    std::fs::write(&path, new)?;
                }
            }
            Some("json") => {
                let text = std::fs::read_to_string(&path)?;
                let Ok(mut v) = serde_json::from_str::<serde_json::Value>(&text) else {
                    continue;
                };
                if strip_json(&mut v) {
                    std::fs::write(&path, v.to_string())?;
                }
            }
            _ => {}
        }
    }
    Ok(())
}

/// Public trackers added to every public torrent, so one whose own trackers are few or
/// dead still finds peers (Task 5.3). librqbit never adds them to private torrents.
// shortcut: a fixed list for the first start and when the daily refresh fails; the list
// at `public_list_url` replaces it once it has been downloaded.
pub const PUBLIC: &[&str] = &[
    "udp://tracker.opentrackr.org:1337/announce",
    "http://tracker.opentrackr.org:1337/announce",
    "udp://open.stealth.si:80/announce",
    "udp://tracker.torrent.eu.org:451/announce",
    "udp://exodus.desync.com:6969/announce",
];

/// Lists of public trackers that are tested every day (github.com/ngosang/trackerslist):
/// the best ones, or every HTTPS one for route Tunnel, where UDP trackers are off.
pub fn public_list_url(udp: bool) -> &'static str {
    match udp {
        true => "https://raw.githubusercontent.com/ngosang/trackerslist/master/trackers_best.txt",
        false => {
            "https://raw.githubusercontent.com/ngosang/trackerslist/master/trackers_all_https.txt"
        }
    }
}

/// The tracker URLs in a list (one per line; other lines are skipped), without UDP
/// ones unless `udp`.
pub fn parse_public(text: &str, udp: bool) -> Vec<String> {
    text.lines()
        .map(str::trim)
        .filter(|l| {
            url::Url::parse(l).is_ok_and(|u| match u.scheme() {
                "http" | "https" => true,
                "udp" => udp,
                _ => false,
            })
        })
        .map(str::to_owned)
        .collect()
}

/// Removes UDP URLs from every `trackers` array; true if anything changed.
fn strip_json(v: &mut serde_json::Value) -> bool {
    let mut changed = false;
    match v {
        serde_json::Value::Object(map) => {
            for (key, value) in map.iter_mut() {
                if key == "trackers"
                    && let serde_json::Value::Array(list) = value
                {
                    let before = list.len();
                    list.retain(|t| !t.as_str().is_some_and(|s| is_udp(s.as_bytes())));
                    changed |= list.len() != before;
                } else {
                    changed |= strip_json(value);
                }
            }
        }
        serde_json::Value::Array(list) => {
            for value in list {
                changed |= strip_json(value);
            }
        }
        _ => {}
    }
    changed
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(text: &str) -> String {
        format!("{}:{text}", text.len())
    }

    const INFO: &str =
        "d6:lengthi5e4:name5:a.txt12:piece lengthi16384e6:pieces20:aaaaaaaaaaaaaaaaaaaae";

    fn torrent(announce: &str, tiers: &[&[&str]]) -> Vec<u8> {
        let list: String = tiers
            .iter()
            .map(|t| format!("l{}e", t.iter().map(|u| s(u)).collect::<String>()))
            .collect();
        format!(
            "d{}{}{}l{list}e{}{INFO}e",
            s("announce"),
            s(announce),
            s("announce-list"),
            s("info")
        )
        .into_bytes()
    }

    fn info_hash(data: &[u8]) -> String {
        librqbit_core::torrent_metainfo::torrent_from_bytes(data)
            .unwrap()
            .info_hash
            .as_string()
    }

    #[test]
    fn magnet_keeps_http_trackers() {
        let m = "magnet:?xt=urn:btih:abc&dn=x&tr=udp%3A%2F%2Ft.one%3A80&tr=https%3A%2F%2Ft.two%2Fa&tr.1=udp://t.three:1";
        assert_eq!(
            strip_udp_magnet(m),
            "magnet:?xt=urn:btih:abc&dn=x&tr=https%3A%2F%2Ft.two%2Fa"
        );
        assert_eq!(
            strip_udp_magnet("magnet:?xt=urn:btih:abc"),
            "magnet:?xt=urn:btih:abc"
        );
    }

    #[test]
    fn torrent_loses_udp_and_keeps_its_hash() {
        let data = torrent(
            "udp://t.one:80",
            &[&["udp://t.one:80", "http://t.two/a"], &["udp://t.three:1"]],
        );
        let out = strip_udp_torrent(&data).unwrap();
        let text = String::from_utf8_lossy(&out);
        assert!(!text.contains("udp://"), "{text}");
        assert!(text.contains("http://t.two/a"));
        assert!(!text.contains("8:announce"), "announce key kept: {text}");
        assert_eq!(info_hash(&out), info_hash(&data));
    }

    #[test]
    fn all_udp_drops_the_list() {
        let data = torrent("udp://t.one:80", &[&["udp://t.one:80"]]);
        let out = strip_udp_torrent(&data).unwrap();
        assert_eq!(out, format!("d{}{INFO}e", s("info")).into_bytes());
    }

    #[test]
    fn http_only_is_unchanged() {
        let data = torrent("http://t.two/a", &[&["http://t.two/a"]]);
        assert_eq!(strip_udp_torrent(&data).unwrap(), data);
    }

    #[test]
    fn garbage_is_none() {
        assert!(strip_udp_torrent(b"").is_none());
        assert!(strip_udp_torrent(b"d8:announce").is_none());
        assert!(strip_udp_torrent(&[b'l'; 100_000]).is_none());
        assert!(strip_udp_torrent(b"d99999999999999999999999:xe").is_none());
    }

    #[test]
    fn saved_session_is_stripped() {
        let dir = std::env::temp_dir().join(format!("udl-trackers-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let data = torrent("udp://t.one:80", &[&["udp://t.one:80", "http://t.two/a"]]);
        std::fs::write(dir.join("aa.torrent"), &data).unwrap();
        std::fs::write(
            dir.join("session.json"),
            r#"{"torrents":{"0":{"trackers":["udp://t.one:80","https://t.two/a"]}}}"#,
        )
        .unwrap();
        strip_saved(&dir).unwrap();
        let t = std::fs::read(dir.join("aa.torrent")).unwrap();
        assert!(!String::from_utf8_lossy(&t).contains("udp://"));
        let j = std::fs::read_to_string(dir.join("session.json")).unwrap();
        assert_eq!(j, r#"{"torrents":{"0":{"trackers":["https://t.two/a"]}}}"#);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn public_list_parses_and_drops_udp_on_tunnel() {
        let text = "1734200000\nudp://a.example:1337/announce\n\nhttps://b.example/announce\n\
                    http://c.example:80/announce\nwss://d.example\nnot a url\n";
        assert_eq!(
            parse_public(text, true),
            [
                "udp://a.example:1337/announce",
                "https://b.example/announce",
                "http://c.example:80/announce"
            ]
        );
        assert_eq!(
            parse_public(text, false),
            ["https://b.example/announce", "http://c.example:80/announce"]
        );
        assert!(!parse_public(&PUBLIC.join("\n"), false).is_empty());
    }
}
