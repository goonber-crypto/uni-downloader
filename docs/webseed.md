# Web seeds (BEP 19): design for an upstream librqbit change

Status: librqbit 9.1 has no web seed support, so Uni Downloader cannot use web seeds yet. This page is the design for a pull request to librqbit (github.com/ikatson/rqbit). Opening that pull request is the owner's call (PLAN.md Task 2.5).

## Why
A web seed is an HTTP server that holds the torrent's files. It needs no incoming port, so it works through WARP and the built-in VPN, and many large legal torrents (Linux ISOs) list one. A torrent with a web seed can finish at full HTTP speed with 0 peers.

## What librqbit 9.1 lacks (checked in the source, 2026-12-14)
- `TorrentMetaV1` (librqbit-core `torrent_metainfo.rs`) has no `url-list` field. Serde drops the key, so the URLs are lost when a `.torrent` is read. A search for `url-list`, `url_list`, `webseed` and `httpseed` in librqbit, librqbit-core, librqbit-peer-protocol and librqbit-tracker-comms finds nothing.
- Magnet parsing (`magnet.rs`) ignores `ws=`.
- Pieces are only requested from BitTorrent peers. There is no other kind of source.

## Proposed change (smallest useful pull request)
1. **Parse.** Add `url_list: Vec<BufType>` to `TorrentMetaV1` with `#[serde(rename = "url-list", default)]`. A custom deserializer must accept a single string as well as a list (both appear in the wild). Add `ws=` to `Magnet` and carry the URLs to the torrent. Skip URLs that are not `http` or `https`.
2. **A web seed source in the live torrent.** Run one task per URL next to the peer tasks in `TorrentStateLive`:
   - Ask the piece tracker for the next needed piece, through the same call peers use, so web seeds and peers never fetch the same piece twice (except in endgame, as for peers).
   - Map the piece to `(file, offset, length)` ranges. The storage write path already does this mapping.
   - URL per BEP 19: single-file torrent: the URL itself (or `URL/name` if the URL ends with `/`). Multi-file torrent: `URL/name/path/to/file`, with each path part percent-encoded.
   - Fetch each range with `GET` and `Range: bytes=a-b`. Require `206` and a matching `Content-Range`. A `200` means the server ignored the range: give up on this URL for the session.
   - Write each block through the existing chunk-write path, then run the normal piece hash check. A failed check marks the URL bad after 3 failures, as a bad peer is marked.
   - Errors: timeouts and `5xx` back off 1, 2, 4 ... 60 s. On `503` with `Retry-After`, wait that long. On `404`, drop the URL.
3. **Limits and stats.** Count web seed bytes in the download stats and in the session rate limiter. Add `live_webseeds` to `AggregatePeerStats`, so clients can show "2 peers + 1 web seed".
4. **Options.** Add `AddTorrentOptions::disable_web_seeds` (default false). On route `Tunnel`, web seeds go through the same SOCKS proxy as peers: use the session's `reqwest` client, built with that proxy.

## Tests for the pull request
- A unit test that parses `url-list` given as a string and as a list.
- An integration test with a local HTTP server that has range support and a torrent with 0 peers: the download completes and the hash matches.
- A test with a server that ignores `Range` (answers `200`): the URL is dropped and nothing on disk is corrupted.

## Size
About 400 lines plus tests, mostly the source task. The retry and range handling can follow Uni Downloader's segmented HTTP engine (`core/src/engine/http.rs`, Task 1.2). librqbit cannot depend on our crate, so the code is written again there, not imported.

## Until it lands
A torrent whose only source is a web seed waits with "No peers yet". No workaround is built: re-implementing piece selection outside librqbit would mean forking it.
