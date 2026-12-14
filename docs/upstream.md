# Upstream changes to librqbit

The app works around these gaps in librqbit 9.1 today. Each one is a small pull request to
[librqbit](https://github.com/ikatson/rqbit). None has been filed yet: sending them is the
owner's call. File paths are from the 9.1.0 sources on crates.io.

| # | Change | Why the app wants it | Workaround today |
|---|---|---|---|
| 1 | A public "announce now" method on `Session` for one torrent | Task 3.5: after WARP reconnects or the network changes, ask trackers and DHT for peers at once | `TorrentEngine::reconnect` pauses and unpauses the torrent, which also drops live peers |
| 2 | Let the DHT use a socket the caller provides (a trait with `send_to` and `recv_from`) | Task 4.7: carry DHT inside the built-in VPN's tunnel | DHT is off on route Tunnel (`docs/tunnel-choice.md`) |
| 3 | The same for UDP trackers (`librqbit-tracker-comms`, `tracker_comms_udp.rs`) | Route Tunnel: UDP trackers would bypass the SOCKS proxy | UDP trackers are removed on route Tunnel (`engine/trackers.rs`) |
| 4 | Web seeds (BEP 19 `url-list`) | Task 2.5: HTTP servers as extra sources, fast through WARP | None; design in `docs/webseed.md` |
| 5 | Bind to an interface on Windows (`librqbit-dualstack-sockets`, `bind_device.rs`: `bind_sref` does nothing on Windows) with `IP_UNICAST_IF` / `IPV6_UNICAST_IF` plus a bind to the adapter's address | Task 3.6: "Only download through WARP" without the 1-second gap | A watchdog holds downloads within 1 s of the WARP adapter going down |

## Details

1. **Announce now.** `Session::make_peer_rx_managed_torrent(t, announce)` already builds a
   new tracker and DHT stream for a torrent; a public method could start one for a live
   torrent and merge its peers into the existing peer queue. Small, self-contained.
2. **DHT socket.** `librqbit-dht` (`dht.rs`) binds its own `tokio::net::UdpSocket`. A
   constructor that takes an `Arc<dyn DhtSocket>` lets the app pass a UDP socket that lives
   on the tunnel's smoltcp stack. The app side is `net/tunnel/udp.rs` (not written yet).
3. **UDP tracker socket.** Same shape as 2; one trait could serve both.
4. **Web seeds.** See `docs/webseed.md`.
5. **Windows binding.** `BindDevice::bind_sref` would set `IP_UNICAST_IF` (IPv4, the
   interface index in network byte order) or `IPV6_UNICAST_IF` with `setsockopt` through
   `windows-sys`, instead of returning `Ok(())`. Not yet tried: check that Windows then
   keeps traffic off other adapters (Wireshark, as in Task 3.6).
