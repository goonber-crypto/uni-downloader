# Universal Downloader: Build Plan

Status: draft v4 (2026-12-14). Phase 0: Tasks 0.1 and 0.3 done; Task 0.2's CI did not run because the owner's GitHub account is locked for a billing issue (re-run once cleared). Phase 1 done: Tasks 1.1-1.5 pass their checks (UI buttons checked in the running app). Phase 2 done except one check: Tasks 2.1-2.5 pass local seeder tests, and Task 2.4 was checked with the built release exe (a magnet argument adds the task; a second launch hands over and exits). Not yet checked: the Debian netinst download (real internet download; waits for the owner's OK). Phase 3: Tasks 3.2 and 3.4-3.7 done (3.7's readout checked against a throttled local server: shown speed within 6% of the bytes written; the bench CSV check waits for the bench); 3.3 runs on its starting values until the Task 3.1 bench, which needs the owner's OK for real downloads. Phase 4: Tasks 4.1-4.7 and 4.9 done. Task 4.7 decided: DHT stays off on route Tunnel until librqbit accepts an outside UDP socket (`docs/tunnel-choice.md`, `docs/upstream.md`). The WARP registration (4.6) is tested against a mocked API only; the real call waits for the owner's OK. 4.8 waits for the bench. Phase 5: Tasks 5.1-5.5 done, with limits marked `shortcut:` in the code (no NAT-PMP/PCP, no `Route` slow cause yet, no "Trackers dead" reason, as librqbit 9.1 does not report tracker health). Phase 6: Tasks 6.3-6.5 done (the download limit is split between torrents and direct links by how many of each run; README has no screenshots yet). 6.1 (code-signing certificate) and 6.2 (updater signing keys) need the owner.
- v2 added research on the 1.1.1.1 app (Cloudflare WARP) and a WARP phase.
- v3 added Phase 4, a built-in VPN ("Tunnel mode"), plus a shared route model, leak checks, key storage and a tunnel row in the bench. Old Phases 4 and 5 became 5 and 6.
- v4 (owner decisions, 2026-12-14): speed is the top goal, with a 5 MB/s floor. No rented or self-hosted servers: everything must be free and zero-setup. So the built-in VPN now connects to Cloudflare WARP itself, and server setup moved to "Later". Added speed levers: more HTTP segments with work stealing, web seeds, DHT through the tunnel, WARP endpoint picker, and a "why is it slow" readout.

## Goal
A free, open-source, easy desktop app that downloads torrents (magnet/.torrent) and direct links (HTTP/HTTPS, later FTP and video streams) in one queue, fast. It fixes its own network problems instead of making the user fix their computer. It must work best with the 1.1.1.1 app (WARP) turned on, and it must give the same protection to users who cannot run the 1.1.1.1 app, through a built-in VPN that needs no account, no server and no setup.

## Why
Current clients break in ways users must fix by hand: closed ports, stalls after a VPN reconnect, dead trackers, throttled single-connection HTTP downloads. With WARP on, torrent speed in other clients drops to about 800 KB/s at the smallest disturbance and stays there. Paid download managers lock basic features behind a paywall. Some users cannot run the 1.1.1.1 app at all (blocked network, work PC, no admin rights), and a separate VPN app is one more thing to set up and one more way to leak.

## Success looks like
- Paste any link (magnet, .torrent, http) into one box and it starts. No setup wizard.
- **Speed floor: 5 MB/s.** When the source can supply it (torrent: at least 20 seeds [Assumption]; HTTP: server allows range requests) and the user's line is at least 50 Mbit/s, the 30-s average stays at or above 5 MB/s after the first minute, on every route (Direct, 1.1.1.1 app, built-in VPN).
- When speed is below 5 MB/s, the app says which limit is to blame (too few seeds, the user's line, or the route) in plain words. No client can make a torrent with 2 slow seeds go at 5 MB/s; the app must say so instead of looking broken.
- After a VPN reconnect, Wi-Fi change or sleep/wake, downloads resume within 30 s without a restart.
- When something is wrong, the app shows a plain-language reason and a one-click fix.
- Installer under 30 MB. Idle RAM under 150 MB.
- **WARP:** same PC, same torrent, same day, WARP on: our 10-minute average is at least 2x qBittorrent's default-settings average. After the first minute, our 30-second average never falls below half of our 10-minute median while peers are available.
- **Built-in VPN:** with the 1.1.1.1 app not installed, one click turns it on. Torrents and HTTP downloads then go only through it (leak check shows a Cloudflare IP; Wireshark shows no BitTorrent traffic on the real adapter). No admin rights, no account, no extra app.

## Non-goals (v1)
- Search engine or built-in torrent index sites.
- Streaming media player.
- Mobile apps.
- Cloud/seedbox service.
- Rented, self-hosted or project-run servers of any kind (owner decision 2026-12-14: free and zero-setup only).
- Controlling the 1.1.1.1 app itself (we detect it and adapt; we do not switch it on or off).
- A system-wide VPN. The built-in VPN carries only this app's traffic; the browser and other apps are untouched.

## Anti-goals (failure even if it "works")
- Ads, bundled installers, telemetry on by default, or any paid tier.
- Any fix that needs the user to edit the registry, firewall rules or router by hand when the app could do it.
- Silent IP leaks: if the user turns on "only download through WARP" or the built-in VPN and the path drops, torrent traffic must stop, not fall back to the real IP. This includes DHT and UDP trackers.
- A setting change or UI click that drops live peer connections without telling the user first.
- Storing a VPN private key in plain text on disk.
- A speed number that lies: shown speeds must match what lands on disk (Task 3.7 check).

## Research summary

### General
- **Gopeed** already exists (GPLv3, Go + Flutter, HTTP/BitTorrent/magnet/ed2k, v2.0 adds FTP and HLS). Owner chose to build anyway.
- **Main stall causes** (qBittorrent wiki and forums): unreachable incoming port, VPN without port forwarding, sessions stuck after a VPN reconnect until the app restarts, dead trackers, forwarded port changing on reconnect.

### WARP (the 1.1.1.1 app)
1. **No incoming connections.** WARP has no port forwarding, so other peers cannot connect to you. You only reach peers that accept incoming connections, so you get fewer peers and weak seeding. Two separate WARP torrent projects report this. UPnP and port checks are useless under WARP.
2. **uTP is the likely cause of "drops if I touch it".** uTP (on by default in qBittorrent) uses LEDBAT, which slows down when network delay rises. Inside a tunnel, any other traffic adds delay, so uTP backs off. Both WARP torrent projects run TCP only. Forum users report TCP-only fixes VPN speed, but one says TCP is "slower though more stable". The LEDBAT-plus-WARP link is our inference, not a measurement.
3. **Upload suffers most.** One forum report through WARP: download -12%, upload -83%. A saturated upload delays the download's acknowledgements. Peers also slow down senders that upload little to them (tit-for-tat). So cap upload just under what the tunnel can carry.
4. **WARP itself can go far faster than 800 KB/s.** The warptorrent project measured up to 28 MB/s through WARP (WireGuard, one test, arm64 Docker). So the 800 KB/s ceiling comes mostly from client behaviour, not from WARP. This is also why the 5 MB/s floor is plausible through WARP.
5. **Tunnel protocol.** Cloudflare is moving WARP from WireGuard to MASQUE (HTTP/3). Switch with `warp-cli tunnel protocol set WireGuard` or `... set MASQUE`. No WARP-specific speed comparison found, so test both.
6. **Detection.** Cloudflare's docs: `https://www.cloudflare.com/cdn-cgi/trace` shows `warp=on` (or `plus` for WARP+) when connected. The same page gives `ip=` (the address the world sees) and `colo=` (Cloudflare data center). The Windows adapter is named `CloudflareWARP` ("Cloudflare WARP Interface Tunnel"), default IP 172.16.0.2.
7. **Packet size.** The tunnel carries 1280-byte inner packets; IPv6 through WARP needs path MTU of at least 1361. TCP adapts by itself; keep our UDP packets small.
8. **Local proxy mode** (SOCKS5/HTTP, default port 40000) is in the Cloudflare One (Zero Trust) client, needs MASQUE, and has a 10 s request timeout. Not needed: the 1.1.1.1 app's normal mode already routes all traffic.
9. **Measuring the tunnel.** Cloudflare documents measurement endpoints: `speed.cloudflare.com/__down` and `/__up`.
10. **Privacy and terms.** WARP is "a privacy relay, not an anonymity network": Cloudflare sees your real IP. One project warns that torrenting over free WARP "may conflict with Cloudflare's terms of service". v4 search: the Application Terms let Cloudflare limit, suspend or block usage at its discretion and end an account after a complaint; no explicit BitTorrent rule was found in the parts seen. Read the full English page (cloudflare.com/application/terms) before release.

### librqbit 9.1.0 (read in source; Apache-2.0; released 2026-10-29)
- Peer connections default to TCP only (`ListenerMode::TcpOnly`; uTP marked "once uTP is stable"). Good for WARP.
- UPnP off by default (`ListenerOptions::enable_upnp_port_forwarding`).
- Has DHT, PEX, private-torrent handling (no DHT/LSD when private), SOCKS5 proxy (TCP only), per-torrent `peer_limit`, live `set_upload_bps` / `set_download_bps`, and per-peer `connect_timeout` / `read_write_timeout`.
- **`SessionOptions::bind_device_name` does not work on Windows.** `librqbit-dualstack-sockets` 0.7.0 returns `BindDeviceNotSupported` there, and the HTTP tracker client skips the bind on Windows. Linux and macOS work.
- No public "re-announce now" function found. The HTTP API has an add-peers handler.
- **Web seeds (BEP 19, `url-list`):** no evidence found either way in v4 search. Task 2.5 checks the source.

### Built-in VPN (v3 + v4 research, 2026-12-14)
1. **Userspace WireGuard exists in Rust.** `boringtun` (Cloudflare, BSD-3) is a WireGuard implementation built for embedding in client apps. `gotatun` is Mullvad's fork of it [check maintenance and license before picking]. Neither needs a TUN driver when paired with a userspace TCP/IP stack.
2. **Proven pattern: boringtun + smoltcp, no root, no OS network changes.** `onetun` (Rust) forwards local ports through WireGuard this way: boringtun encrypts, smoltcp is the TCP/UDP stack, all inside one process. `wgslirpy` and Nym's `smoldvpn` use the same design. So the app can carry its own traffic through WireGuard with no admin rights and no driver. No SOCKS5 front end was found in onetun; we write a small one.
3. **librqbit's SOCKS5 covers outgoing TCP only.** Its source uses `tokio_socks` connect calls; no UDP path was found. So through SOCKS alone, DHT and UDP trackers would bypass the proxy (inference from source, not a documented fact). Other clients leak the same way (KDE bug 331773, Deluge forum reports). The built-in VPN must therefore carry DHT itself (Task 4.7) or turn it off.
4. **Free VPNs mostly ban torrents.** Proton VPN's support page: P2P only on paid plans. Free PrivadoVPN allows P2P but caps data at 10 GB, which is useless at 5 MB/s. So the only free, no-cap, no-setup tunnel is WARP.
5. **WARP without the 1.1.1.1 app.** The open-source tool `wgcf` registers a free WARP device and outputs a standard WireGuard config. It uses an unofficial Cloudflare API, which can change without notice, and carries the terms risk in WARP point 10. The app does the same registration itself (Task 4.6). The 1.1.1.1 app stays the official route and is preferred when present.

## Stack
- **Rust** core (toolchain 1.97 used for research).
- **librqbit** `9.1` for BitTorrent.
- **reqwest** + tokio for HTTP/HTTPS (segmented range downloads) and the WARP checks. Enable its `socks` feature for the built-in VPN.
- **boringtun** (or `gotatun`, decided in Task 4.1) + **smoltcp** for the built-in VPN.
- **keyring** crate for secrets (Windows Credential Manager, macOS Keychain, Linux Secret Service).
- **Tauri v2** desktop shell (Windows, macOS, Linux). UI in TypeScript.
- **SQLite** (rusqlite) for the queue and history.

[Assumption] Owner uses Windows mainly; Windows is the first-class target; Linux/macOS built by CI.
[Assumption] Owner builds with Claude Code. WARP and tunnel speed tests need the owner's PC (the cloud container cannot run WARP).
[Assumption] "5mb" means 5 megabytes per second (40 Mbit/s), since the complaint was 800 KB/s.

## Layout [New]
```
/core                          Rust library: queue, engines, network logic. No UI code.
/core/src/engine/http.rs
/core/src/engine/torrent.rs
/core/src/net/route.rs         which path traffic takes (Direct / Warp / Tunnel) + leak check
/core/src/net/warp.rs          WARP detection and profile
/core/src/net/speed.rs         speed floor check and "why is it slow"
/core/src/net/tunnel/mod.rs    built-in VPN: start/stop, status
/core/src/net/tunnel/wg.rs     WireGuard + smoltcp glue
/core/src/net/tunnel/socks.rs  local SOCKS5 server backed by the tunnel
/core/src/net/tunnel/udp.rs    UDP socket over the tunnel, for DHT
/core/src/net/tunnel/conf.rs   parse WireGuard .conf files
/core/src/net/tunnel/warp_account.rs   register a free WARP device (unofficial API, isolated here)
/core/src/net/watchdog.rs      network-change detection
/core/examples/bench.rs        speed lab
/app                           Tauri app: commands that call /core, plus the UI.
/docs
```
Rule: `/core` never imports Tauri. The UI talks to core only through Tauri commands.

## Shared interface (all phases use these names)
```rust
enum Source { Http(Url), Magnet(String), TorrentFile(PathBuf) }
enum State  { Queued, Running, Paused, Stalled { reason: StallReason }, Done, Failed { error: String } }
enum StallReason { NoPeers, PortClosed, TrackerDead, NetworkDown, VpnDown, ServerRefused }

struct Task { id: Uuid, source: Source, dest: PathBuf, state: State,
              total: Option<u64>, done: u64, speed_bps: u64 }

trait Engine {
    async fn start(&self, task: &Task) -> Result<()>;
    async fn pause(&self, id: Uuid) -> Result<()>;
    async fn progress(&self, id: Uuid) -> Result<Progress>;
}
fn detect_source(input: &str) -> Result<Source>;

enum WarpState { Off, On, Plus }                       // trace "warp=" value
struct WarpStatus { state: WarpState, adapter_up: bool,
                    egress_ip: Option<IpAddr>, colo: Option<String> }
fn parse_trace(body: &str) -> WarpStatus;              // pure; adapter_up filled by caller

// v3/v4
enum Route { Direct, Warp, Tunnel }                    // Warp = 1.1.1.1 app; Tunnel = built-in VPN
struct TunnelConfig { name: String, key_ref: String,   // key_ref = keyring entry, never the key itself
                      address: Vec<IpNet>, peer_public_key: [u8; 32],
                      endpoint: SocketAddr, mtu: u16 }
fn parse_wg_conf(text: &str) -> Result<(TunnelConfig, SecretKey)>;  // pure; caller stores the key
async fn warp_register() -> Result<(TunnelConfig, SecretKey)>;      // free WARP device
struct TunnelStatus { up: bool, last_handshake: Option<SystemTime>,
                      egress_ip: Option<IpAddr>, colo: Option<String> }
struct TunnelHandle;                                   // .socks_addr(), .udp_socket(), .status(), .stop()
async fn start_tunnel(cfg: &TunnelConfig) -> Result<TunnelHandle>;
async fn leak_check(route: Route) -> Result<IpAddr>;   // egress IP seen through the given route

enum SlowCause { Limit, FewPeers, Line, Route, Server } // why speed is under the 5 MB/s floor; Limit = the user's own download limit; Route not built yet
fn slow_cause(task: &Task, line_bps: Option<u64>) -> Option<SlowCause>;
```
Tauri commands: `add(input, dest)`, `pause(id)`, `resume(id)`, `remove(id, delete_files)`, `list() -> Vec<Task>`, `warp_status() -> WarpStatus`, `route() -> Route`, `set_route(route)`, `tunnel_enable_warp()`, `tunnel_import(conf_text)`, `tunnel_status() -> TunnelStatus`, `leak_check() -> IpAddr`; events `task-updated`, `warp-changed`, `tunnel-changed`.

Route rule: if the 1.1.1.1 app is on, use route `Warp` and do not start the built-in VPN (WARP inside WARP only adds overhead). The built-in VPN is for when the app is absent or off.

---

## Phase 0: Repo exists and builds on all 3 OSes
**Goal:** an empty app window opens; CI builds installers.
- Task 0.1: Cargo workspace at root with `core` (lib) and `app` (Tauri v2). Verify: `cargo build` -> exit 0.
- Task 0.2 [parallel]: GitHub Actions running `cargo test`, `cargo clippy -- -D warnings` and `tauri build` on windows-latest, macos-latest, ubuntu-latest. Verify: push -> 3 green jobs, installers attached as artifacts.
- Task 0.3 [parallel]: LICENSE, README, CONTRIBUTING, and `docs/commands.md` listing the exact build, test and run commands. Every later "Verify" uses only these commands.

**Done when:** a stranger can clone, run `cargo tauri dev`, and see a window.

## Phase 1: HTTP downloads work end to end, fast [depends: 0]
**Goal:** paste an HTTP link, it downloads at the line's full speed, survives app restart.
- Task 1.1: `detect_source`. Verify: unit tests for http, https, magnet, `.torrent` path, garbage -> correct variant or error.
- Task 1.2: HTTP engine. Probe for range support; if supported, split into up to 16 segments (default 8), else one stream. Work stealing: when a segment finishes, split the largest remaining segment in half and give the second half to a new connection, so slow connections never hold up the end. If the server answers 429 or 503 to extra connections, drop back by half and remember the limit per host for this session. Write `<name>.part`, rename on finish. Check free disk space before starting when the size is known. Verify: 100 MB file from a local `python -m http.server` -> SHA-256 matches. With one segment throttled to 100 KB/s (test proxy), total time is within 20% of the unthrottled run.
- Task 1.3: Resume. Save segment offsets to SQLite every 2 s. On resume, re-check the server's `ETag`/`Last-Modified`; if it changed, restart from 0 instead of making a corrupt file. Verify: kill the app mid-download, restart -> continues from saved offset; hash matches. Change the file on the server, resume -> restarts from 0; hash matches the new file.
- Task 1.4: Retry with backoff (1, 2, 4 ... 60 s, unlimited while the network is up) on timeouts and 5xx. Verify: stop the local server mid-download, restart it 20 s later -> task returns to Running by itself.
- Task 1.5: UI: paste box; list with name, progress, speed, ETA; pause/resume/remove. Verify: every button changes state as shown.

**Review focus:** no Content-Length; server ignores Range (200 not 206); filename from `Content-Disposition` vs URL; disk full; same file added twice; filename with characters Windows forbids (`<>:"/\|?*`); server that limits connections per IP.

## Phase 2: Torrents work [depends: 1]
**Goal:** magnets and .torrent files download in the same list.
- Task 2.1: Wrap librqbit behind `Engine`. Keep librqbit's TCP-only default; never turn on uTP. Leave UPnP off (Phase 5 turns it on only on the Direct route). Verify: Debian netinst magnet -> completes; hash matches the published SHA-256.
- Task 2.2: File picker for multi-file torrents. Verify: deselect half the files -> only selected files on disk.
- Task 2.3: Seeding: stop at ratio X or after Y minutes; default ratio 1.0. Verify: ratio 0.1 -> task goes Done after upload passes 10%.
- Task 2.4: Register `magnet:` links and `.torrent` files on install. Verify: click a magnet in the browser -> app opens and adds it.
- Task 2.5: Web seeds (BEP 19 `url-list`) [parallel]. Search librqbit 9.1 source for `url-list` / `url_list` / `webseed`. If supported: turn it on. If not: write a 1-page design in `docs/webseed.md` for an upstream PR (web seed as a peer that answers piece requests with HTTP range reads from the Task 1.2 code) and stop there; the PR itself is the owner's call. Why: web seeds are HTTP servers, they work through WARP with no incoming port, and many legal large torrents (Linux ISOs) carry them. Verify: if supported, a torrent with a `url-list` and 0 peers still downloads.

**Review focus:** magnet with no metadata peers for 5 min; torrent with 10,000 files; app closed while fetching metadata; destination on a removed USB drive.

## Phase 3: WARP mode: steady speed with 1.1.1.1 on [depends: 2] [parallel with Phase 4]
**Goal and why:** the owner's top pain. Under WARP the app can only make outgoing connections and upload is the tight resource. Measure first, then tune: no setting value ships without a bench result behind it.

- Task 3.1: Speed lab [needs owner's PC]. `core/examples/bench.rs` downloads a given magnet for 10 minutes and writes `bench-<date>-<label>.csv` with columns `second,down_bps,up_bps,peers,seeds,route,warp_state,colo`. Run on a well-seeded legal torrent (Ubuntu or Debian ISO), each run from an empty folder. First measure the line with `speed.cloudflare.com/__down` with WARP off and write it down.
  1. qBittorrent default settings + WARP (read the average from its statistics; write it down).
  2. qBittorrent TCP-only + WARP (same).
  3. Our bench + WARP (MASQUE).
  4. Our bench + WARP (WireGuard).
  5. Our bench, WARP off.
  6. Our bench, built-in VPN (added when Phase 4 lands).
  7. Our bench, built-in VPN, `peer_limit` 50 / 100 / 200 (pick the best).
  Verify: `docs/bench.md` has a table of line speed, average and lowest 30-s speed per run, and whether each run met the 5 MB/s floor. This table sets the numbers in Tasks 3.3, 3.4 and 4.8.
- Task 3.2: WARP detector in `core/src/net/warp.rs` [parallel with 3.1]. `parse_trace` reads `warp=`, `ip=`, `colo=`. Fetch the trace every 30 s and on every network change. `adapter_up` = an interface named `CloudflareWARP` is up (Windows, Linux [Inferred for Linux]); on macOS use the trace only. Debounce: a change counts only after it holds for 5 s. Verify: unit tests with sample bodies for on, plus, off, missing field, garbage. On the PC: switch WARP on/off -> badge changes within 35 s.
- Task 3.3: WARP profile [depends: 3.1, 3.2]. When WARP is on at app start: no UPnP; no port check (show "Incoming connections blocked by WARP. This is normal; the app works around it."); TCP only; `peer_limit` and `connect_timeout` from the bench. Starting values until the bench says otherwise [Assumption]: `peer_limit` 100 per torrent, `connect_timeout` 5 s. Settings that need a session restart apply only at app start. WARP turning on or off mid-download changes only live settings (rate limits). The same profile applies to route `Tunnel`. Verify: start with WARP on -> log shows the profile; turn WARP off and on mid-download -> peer count does not drop to 0.
- Task 3.4: Smart upload cap [depends: 3.2]. When WARP turns on, and once a day, measure tunnel upload: 3 POSTs of 10 MB to `speed.cloudflare.com/__up`, take the median. Set the global upload cap to 80% of it with `set_upload_bps`; floor 50 KB/s so peers keep sending. The user can override it. If the endpoint fails, keep the last cap. Same on route `Tunnel`, measured through the tunnel. Verify: bench with cap on vs off -> lowest 30-s download speed is higher with the cap on.
- Task 3.5: Recover after WARP reconnects [depends: 3.2]. When `egress_ip` or `colo` changes, or the adapter goes down and up: reconnect to known peers at once (no backoff) and announce to trackers. librqbit has no public re-announce: add a small upstream PR (`Session` method that triggers announce for a torrent). Use pause/unpause only as a last resort (it drops peers). Put the "reconnect now" logic in one function, `reconnect_all()`, so Phase 4 and Phase 5 reuse it. Verify on the PC: reconnect WARP mid-download -> speed back to at least 50% of the previous 30-s average within 60 s.
- Task 3.6: "Only download through WARP" toggle, default off [depends: 3.2]. Linux/macOS: set `bind_device_name` to the WARP interface. Windows (librqbit cannot bind there): a watchdog checks the adapter every 1 s and pauses all torrents with `StallReason::VpnDown` when it is down; resume when it returns. Tell the user in the toggle's help text that on Windows this has up to 1 s of exposure, and that the built-in VPN (Phase 4) has none. Upstream follow-up: Windows support in `librqbit-dualstack-sockets` using `IP_UNICAST_IF`/`IPV6_UNICAST_IF` plus binding to the adapter's IP. Verify on Windows: toggle on, disconnect WARP -> all torrents show "Paused: WARP down" within 2 s; Wireshark on the real adapter shows no BitTorrent traffic after that; reconnect -> they resume.
- Task 3.7: Steady speed display [parallel]. Show a 10-s rolling average, a 5-minute graph, and one status line, e.g. "WARP on (LAX) · outgoing only · 37 peers · upload capped at 1.6 MB/s". Verify: shown values match the bench CSV within 10%.

**Review focus:** 1.1.1.1 app in DNS-only mode (trace says `warp=off`; no WARP badge, no WARP profile); WARP flapping every few seconds (debounce, no pause/resume storm); private torrents (no DHT/PEX, never add extra trackers); speed endpoint unreachable; `warp=plus`.

**STOP and hand back if:** the bench shows our app no faster than qBittorrent TCP-only (then the limit is WARP or the swarm, not the client: report the data); no route reaches 5 MB/s on a well-seeded torrent on a line of at least 50 Mbit/s (report which run came closest and its peer/seed counts); upstream re-announce is impossible; the Windows `IP_UNICAST_IF` approach fails.

## Phase 4: Built-in VPN: free WARP inside the app, no 1.1.1.1 app needed [depends: 2] [parallel with Phase 3]
**Goal and why:** some users cannot or will not run the 1.1.1.1 app. The app registers its own free WARP device and runs a WireGuard client inside itself, so only the app's downloads go through Cloudflare: no admin rights, no driver, no account, no server, nothing else on the PC changes. Because librqbit and reqwest reach the internet only through a local SOCKS5 port backed by the tunnel, a dead tunnel means dead connections, not a leak. That is a stronger kill switch than Task 3.6, and it works on Windows.

**Tunnel sources (the UI offers them in this order):**
1. **Built-in WARP (default, free, one click).** Registers a free WARP device the way `wgcf` does (Task 4.6).
2. **Import a WireGuard file.** For users who already pay for a VPN that allows P2P. Free VPN configs are not suggested (research point 4).

**Global constraints:**
- Route is chosen at session start (librqbit's proxy and DHT settings are session options). Changing the route asks "Restart transfers now? Peers will reconnect." and never restarts silently (anti-goal: no silent peer drops).
- On route `Tunnel`: librqbit `SessionOptions` gets the SOCKS5 URL [Inferred field name: check librqbit 9.1 source], UDP trackers skipped, UPnP off, LSD off. PEX and HTTP(S) trackers stay on: they run over TCP through SOCKS. DHT runs only through the tunnel's UDP socket (Task 4.7); until Task 4.7 lands, DHT is off on this route.
- HTTP downloads on route `Tunnel` use reqwest with `Proxy::all("socks5h://<socks_addr>")` (`socks5h` so DNS also goes through the tunnel).
- SOCKS server binds to `127.0.0.1` on a random port and requires a random per-run username/password, so other local programs cannot use it.
- Private keys live only in the OS keychain (`keyring`). The database stores `key_ref` only.
- Tunnel MTU: 1280 for WARP (research WARP point 7); from the `.conf`, else 1420, for imported files.
- All unofficial-API code lives in `warp_account.rs` and nowhere else, so it can be fixed or removed in one place.

- Task 4.1: Pick the WireGuard library [spike, max 1 day]. Compare `boringtun` and `gotatun`: last release date, license, Windows build, API for "feed UDP bytes in, get IP packets out", and a quick throughput test (iperf3 through a local WireGuard server). Verify: `docs/tunnel-choice.md` names the pick with those five facts and a link to each source.
- Task 4.2: `.conf` parser in `net/tunnel/conf.rs` [parallel with 4.1]. `parse_wg_conf` reads `[Interface]` PrivateKey, Address, MTU, DNS and `[Peer]` PublicKey, Endpoint, AllowedIPs; rejects files with more than one peer. Verify: unit tests for a minimal file, a full file, a missing key, two peers, a hostname endpoint, garbage -> correct result or error.
- Task 4.3: Tunnel core in `net/tunnel/wg.rs` + `socks.rs` [depends: 4.1]. WireGuard library + smoltcp (onetun's design) + a SOCKS5 server supporting CONNECT only (BitTorrent TCP and HTTP). `start_tunnel` returns a `TunnelHandle`. `TunnelStatus.up` = a handshake within the last 180 s. Size smoltcp's TCP buffers for 5 MB/s per torrent at 200 ms round trip (at least 1 MB receive window in total [Assumption: tune in Task 3.1 run 7]). Verify: integration test against a WireGuard server in a CI Linux container -> `curl --socks5-hostname <socks_addr> https://www.cloudflare.com/cdn-cgi/trace` prints the server's IP, not the runner's; iperf3 through SOCKS reaches at least 80% of the same test without the tunnel.
- Task 4.4: Route switch in `net/route.rs` [depends: 4.3]. `Route` decides how the torrent session and the HTTP client are built (constraints above). `leak_check(route)` fetches the Cloudflare trace through that route and returns `ip=`. Run it at session start and every 5 minutes on route `Tunnel`; if it ever returns the real (Direct) IP, pause all tasks with `StallReason::VpnDown` and show "Leak blocked". Verify: route `Tunnel` -> leak check shows a Cloudflare IP and trace says `warp=on`; Wireshark on the real adapter during a torrent shows only UDP to the WARP endpoint.
- Task 4.5: Kill switch and recovery [depends: 4.4]. Tunnel down: connections fail by design; tasks show "Paused: VPN down" within 5 s (no retry storm: wait for the tunnel, retrying the handshake every 5 s). Tunnel back: call `reconnect_all()` from Task 3.5 if it exists, else re-add known peers. Verify on the PC: block the WARP endpoint's UDP port in Windows Firewall mid-download -> tasks show "Paused: VPN down" within 5 s, real-adapter Wireshark shows no BitTorrent traffic; unblock -> speed back to 50% of the previous 30-s average within 60 s.
- Task 4.6: Built-in WARP registration in `warp_account.rs` [depends: 4.2]. `warp_register()` creates a WireGuard key pair locally, registers a free device with Cloudflare the way `wgcf` does (read wgcf's source for the requests; do not copy its code unless the license allows), and returns a `TunnelConfig`. Store the private key in the keychain and the device id in SQLite; register only once per install. On any registration error, show "Built-in VPN unavailable right now. You can install the free 1.1.1.1 app instead." with a link, and keep downloads paused if the user had chosen route `Tunnel`. Show once, before the first registration, one plain sentence: "Uses Cloudflare WARP. Cloudflare sees your IP; their terms apply." Verify: fresh install -> one click -> `tunnel_status().up` within 10 s; trace says `warp=on`; restart app -> no second registration (log shows reuse); unit test with a mocked API for success, HTTP 429, and garbage JSON.
- Task 4.7: DHT through the tunnel [depends: 4.3]. Add `udp.rs`: a UDP socket on the smoltcp stack. Give it to librqbit's DHT. If librqbit-dht cannot take a custom socket, write the smallest upstream PR that lets it (a socket trait or a "bring your own `UdpSocket`" constructor) and keep DHT off on route `Tunnel` until it merges. UDP trackers stay off. Verify: magnet with no working trackers on route `Tunnel` -> finds peers through DHT within 2 minutes; Wireshark on the real adapter shows no UDP except to the WARP endpoint.
- Task 4.8: WARP endpoint picker [depends: 4.6, Task 3.1 run 6]. WARP answers on several endpoint IPs and UDP ports [Inferred from wgcf configs: verify the list]. On first connect and once a day, try each candidate for 5 s and keep the one with the best handshake time and throughput. Never switch endpoints mid-download unless the current one is down. Verify: bench run with picker on vs fixed default endpoint -> average speed equal or higher.
- Task 4.9: UI [depends: 4.4]. Settings > Network: "Route downloads through" Direct / 1.1.1.1 app (when detected) / Built-in VPN. Built-in VPN panel: one "Turn on" switch (uses WARP), "Use my own WireGuard file instead", status (up/down, Cloudflare location, last handshake), "Check for leaks" button. Status line, e.g. "Built-in VPN (WARP, FRA) · outgoing only · 52 peers". First-run tip when the 1.1.1.1 app is not detected: one dismissible line, "Hide your IP while downloading? Turn on the free built-in VPN.", never a wizard. Verify: each control changes `route()` / `tunnel_status()` as shown; dismissing the tip keeps it dismissed after restart.

**Review focus:** Cloudflare changes or blocks the unofficial registration API (Task 4.6 error path, 1.1.1.1 app fallback); sleep/wake with the tunnel up; the 1.1.1.1 app turned on while the built-in VPN runs (route rule: switch to `Warp` at next session start, tell the user); 500 peers through one smoltcp stack (CPU under one core, RAM under 300 MB [Assumption]); private torrents (no DHT even through the tunnel).

**STOP and hand back if:**
- Built-in VPN throughput (Task 3.1 run 6) is under half of run 4 (1.1.1.1 app, WireGuard) on the same day. Then userspace smoltcp is the limit; the fallback is a real TUN adapter (`wireguard-nt` on Windows), which needs admin and a driver. That is the owner's call.
- The WARP registration API cannot be made to work, or Cloudflare's terms clearly forbid this use.
- librqbit cannot turn off UDP trackers while a SOCKS proxy is set, or anything still sends UDP outside the tunnel.
- Neither WireGuard library builds on Windows.

**Done when:**
- [ ] With the 1.1.1.1 app not installed and no admin rights on Windows, one click turns on the built-in VPN and the Debian netinst magnet downloads; leak check and Wireshark show no real-IP BitTorrent traffic.
- [ ] Bench run 6 meets the 5 MB/s floor on a well-seeded torrent, or the STOP rule above fired.
- [ ] Phase 2 checks still pass on the Direct route.

## Phase 5: Self-healing network and the speed floor for everyone [depends: 3, 4]
**Goal:** the user never restarts the app or touches the router, on any route, and always knows why a download is slow.
- Task 5.1: `net/watchdog.rs`: every 5 s check interfaces, default route, sleep/wake. On change: retry stalled HTTP tasks, call `reconnect_all()` (Task 3.5); on route `Tunnel` also force a WireGuard handshake. Verify: Wi-Fi off 30 s during a torrent -> resumes within 30 s of reconnect, on each of the 3 routes.
- Task 5.2: Port check. Direct route: try UPnP, then NAT-PMP/PCP. Routes `Warp` and `Tunnel`: no check (Task 3.3 text). Show a green/yellow/red dot with plain text. Verify: router with UPnP on -> green; off -> yellow and "Incoming connections blocked. Downloads still work but may be slower."
- Task 5.3: Stall doctor: 0 B/s for 60 s -> `StallReason` + fix button (announce again, add public trackers to non-private torrents, retry HTTP mirror). Verify: torrent with only dead trackers -> "Trackers dead, using DHT" and still finds peers, on Direct and on `Tunnel` (after Task 4.7).
- Task 5.4: Speed floor check in `net/speed.rs`. Measure the line once a day (Task 3.1 method, through the current route). When a running task stays under 5 MB/s for 2 minutes, `slow_cause` picks one: `FewSeeds` (fewer than 20 seeds connected and all peers busy), `Line` (all tasks together already use at least 80% of the measured line), `Route` (Direct would be faster per the last bench/line test), `Server` (HTTP server caps the speed per connection and refuses more). Show it in one line under the task, with a fix button where one exists ("Add public trackers", "Try Direct for this download" is not offered when a VPN-only toggle is on). Never show it when the task is at or above 5 MB/s. Verify: unit tests for each cause from synthetic stats; on the PC, a torrent with 2 seeds shows "Only 2 seeds online. Speed depends on them."
- Task 5.5: Many-task speed share. With several tasks running, give the line to the fewest tasks that fill it (default max active: 3), so at least one task runs at full speed instead of all crawling. Verify: queue 6 large downloads -> 3 run, the other 3 wait; total speed at least 90% of a single task's speed.

**Review focus:** laptop asleep 8 hours; two network adapters up; IPv6-only network; a third-party VPN app (not WARP) with its own adapter, together with the built-in VPN; a slow line (under 40 Mbit/s): the app must say "Line" and not blame the torrent.

## Phase 6: Ship v1.0 [depends: 5]
- Task 6.1: Signed installers (Windows MSI/NSIS, macOS dmg, Linux AppImage + Flatpak). Verify: fresh Windows VM installs without a SmartScreen block. Installer stays under 30 MB with the tunnel code in.
- Task 6.2: Auto-update via the Tauri updater, opt-in prompt. Verify: 1.0.0 -> 1.0.1 keeps the queue and the built-in VPN (key still in keychain, no new registration).
- Task 6.3: Settings page: folder, speed limits, max active tasks, seeding rules, route (Direct / 1.1.1.1 app / Built-in VPN), WARP-only toggle. Defaults must work unchanged.
- Task 6.4: Settings export/import as one JSON file, without secrets. Verify: export on PC A, import on PC B -> same settings; file contains no private key (grep for `PrivateKey` -> no match).
- Task 6.5: GitHub release + README with screenshots, plus `docs/privacy.md`: what each route hides and from whom (WARP and built-in VPN: Cloudflare sees your IP; Direct: everyone sees it), and the Cloudflare terms note.

**Done when:** a non-technical friend with the 1.1.1.1 app on installs it, pastes a magnet and an HTTP link, and both finish with no help. A second friend without the 1.1.1.1 app turns on the built-in VPN with one click and gets the same result.

## STOP and hand back if (all phases)
- A check fails twice after a reasonable fix.
- Any task needs a file outside its phase's scope.
- librqbit behaves differently from "Research summary" above.

## Decided (2026-12-14)
- Speed is the top goal; floor 5 MB/s where the source and line allow it.
- No rented, self-hosted or project-run servers.
- Built-in WARP (no 1.1.1.1 app) is built, as the built-in VPN's default source, with the 1.1.1.1 app as the official fallback.
- License: GPL-3.0-or-later (forks must stay open).
- UI framework: Svelte (SvelteKit with the static adapter, TypeScript).
- The core crate is named `udl-core` (folder `/core`), because a crate named `core` would clash with Rust's built-in `core` library.
- Public GitHub repository, so CI minutes are free on all 3 OSes.

## Deferred decisions
- **Default for "Only download through WARP":** off (current pick: fewer surprises) vs on when WARP is detected.
- **Built-in VPN on by default:** off with a one-line first-run tip (current pick: the user agrees to Cloudflare seeing their IP) vs on at first start.
- **Tunnel engine fallback** if userspace is too slow: stay userspace and accept the speed vs add a `wireguard-nt` TUN mode (needs admin and a driver install).

## Later (not in any phase)
- Browser extension to catch downloads.
- FTP/SFTP engine; HLS (m3u8) streams; video sites via yt-dlp as an optional plugin.
- Scheduler (download only at night); RSS auto-download.
- Headless/web-UI mode for a home server.
- WARP local proxy mode (SOCKS5 :40000) for Zero Trust client users.
- uTP with a tunnel-aware setting, once librqbit marks uTP stable.
- Port-forwarding APIs of VPN providers (e.g. ProtonVPN NAT-PMP) for imported WireGuard files.
- "Set up my own server" (one-click WireGuard on a user's VPS, with a forwarded port). Parked by owner decision: no servers.
- Several WARP tunnels at once (different egress IPs) to spread peers, if the bench shows one tunnel is the limit.
- Per-task route (one torrent direct, another through the VPN).
