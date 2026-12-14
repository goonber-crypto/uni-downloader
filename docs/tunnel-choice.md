# WireGuard library for the built-in VPN (Task 4.1)

**Pick: `boringtun` 0.7.1.** Both libraries are fast enough by a wide margin; boringtun wins
on a simpler API for our design (bytes in, bytes out) and a permissive license.

| | boringtun | gotatun |
|---|---|---|
| Last release | 0.7.1, 2026-05-01 (0.7.0 on 2026-01-14; 0.6.0 was 2023-07) | 0.11.0, 2026-12-08 (releases about monthly) |
| License | BSD-3-Clause | MPL-2.0 (file-level copyleft; can be combined with our GPL-3.0) |
| Windows build | Builds with MSVC here; crypto from `ring` and RustCrypto crates | Builds with MSVC here (`ring` feature; default `aws-lc-rs` also builds) |
| API for "UDP bytes in, IP packets out" | `noise::Tunn`: `encapsulate(&[u8], &mut [u8])`, `decapsulate(src, &[u8], &mut [u8])`, `update_timers(&mut [u8])`; plain slices | `gotatun_noise::Tunn`: `handle_outgoing_packet(Packet)`, `handle_incoming_packet(WgKind)`; typed `Packet` buffers from `gotatun-packet` 0.1 |
| Data path speed (spike below) | about 1,030 MB/s | about 860 MB/s |

Sources: [boringtun repo](https://github.com/cloudflare/boringtun),
[boringtun on crates.io](https://crates.io/crates/boringtun/0.7.1),
[gotatun repo](https://github.com/mullvad/gotatun),
[gotatun on crates.io](https://crates.io/crates/gotatun/0.11.0). Release dates and licenses
are from the crates.io API (2026-12-14). API facts are from each crate's source
(`boringtun/src/noise/mod.rs`, `gotatun-noise/src/lib.rs`).

## Speed spike

One process, one thread, Windows 11, release build: two peers complete a handshake, then
200,000 IPv4 packets of 1,280 bytes (WARP's inner packet size) are encrypted by one peer and
decrypted by the other. The gotatun run copies each datagram once more (to model the UDP
socket), so part of its gap is the harness. Either library moves far more than the 5 MB/s
floor on one core, so the userspace TCP stack (smoltcp), not WireGuard, decides the tunnel's
speed (Task 3.1 run 6).

The plan's iperf3 test through a local WireGuard server was not run: this PC has no
WireGuard server. Task 4.3's integration test measures the whole tunnel instead.

## Why boringtun

- The slice API is the one onetun (boringtun + smoltcp, no TUN driver) is built on, so the
  glue in `net/tunnel/wg.rs` stays small.
- BSD-3 keeps licensing simple; nothing changes for forks.
- Risk: slower releases than gotatun. The WireGuard protocol is fixed, so this matters only
  for security fixes; switching later touches only `wg.rs`.

## The whole tunnel (Task 4.3)

`core/src/net/tunnel/tests.rs` runs a second WireGuard peer in the same process and sends
HTTP through the SOCKS port, boringtun and smoltcp to it. Release build on this PC:
about 116 MB/s through the tunnel (about 23 MB/s in a debug build). A dead far end shows
as down after about 3.5 s, and the queue holds every download within 4 s.

## DHT on route Tunnel (Task 4.7): off for now

librqbit 9.1 makes its DHT bind its own UDP socket (`librqbit-dht`), and there is no way to
hand it a socket that lives on the tunnel's smoltcp stack. Its UDP trackers have the same
problem. Sending either outside the tunnel would show the PC's real address to the swarm,
which is the leak the built-in VPN exists to prevent. So on route Tunnel:

- DHT, UDP trackers, local service discovery, UPnP and the listening port are off
  (`TorrentConfig::for_route`).
- UDP trackers are removed from every magnet link and `.torrent` file before librqbit sees
  them, also from torrents restored from the saved session (`engine/trackers.rs`).
- Peers come from HTTP(S) trackers and PEX, both over TCP through the SOCKS port.

Cost: a magnet with only UDP trackers finds no peers on route Tunnel. Next step, as the plan
says: a small upstream PR to `librqbit-dht` that accepts a caller-provided UDP socket
(a trait with `send_to` and `recv_from`), then a UDP socket on the smoltcp stack
(`net/tunnel/udp.rs`). DHT stays off on this route until that PR is merged.
