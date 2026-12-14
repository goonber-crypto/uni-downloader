# Privacy: what each route hides, and from whom

Uni Downloader has no accounts, no telemetry and no analytics. What others can see depends
on the route your downloads take. The status line shows the route in use.

## The three routes

| Route | Who sees your IP address | Who sees what you download |
|---|---|---|
| **Direct** (no VPN) | Everyone you connect to: torrent peers, trackers, the DHT network, and the web servers of direct links | Your internet provider sees which servers and peers you connect to |
| **1.1.1.1 app (WARP)** | Cloudflare. Peers, trackers and servers see a Cloudflare address instead | Cloudflare carries the traffic; your provider sees only an encrypted connection to Cloudflare |
| **Built-in VPN** | Cloudflare (free WARP), or your own VPN provider if you imported a WireGuard file. Peers, trackers and servers see the VPN's address | The VPN provider carries the traffic; your provider sees only an encrypted connection to it |

With WARP and the built-in VPN, **Cloudflare sees your IP; their terms apply.** The
built-in VPN carries only this app's downloads; the rest of your PC is not affected.

### How the built-in VPN keeps your address hidden

- Every download goes through a local proxy that only the tunnel serves. If the tunnel is
  down, connections fail and downloads show "Paused: VPN down". Nothing falls back to the
  direct path.
- Every 5 minutes the app reads Cloudflare's trace page through the tunnel. If it ever shows
  your own address, all downloads stop ("Leak blocked").
- DHT, UDP trackers, local peer discovery and UPnP are off on this route, because librqbit
  would send them outside the tunnel (`docs/tunnel-choice.md`). Torrents find peers through
  HTTPS trackers and peer exchange.
- The free WARP device is registered the way the open-source tool `wgcf` does it, through
  an API Cloudflare does not document. Cloudflare can change or block it at any time; the
  official 1.1.1.1 app then remains the way to use WARP.

## What the app itself contacts

| Address | When | Why |
|---|---|---|
| `www.cloudflare.com/cdn-cgi/trace` | Every 30 s, and every 5 min through the built-in VPN | Detects WARP (Task 3.2) and checks for leaks (Task 4.4) |
| `speed.cloudflare.com` | At most once a day | Upload measurement while WARP or the built-in VPN is on (30 MB), for the upload cap; line measurement while nothing downloads (25 MB), for the "why is it slow" line |
| `raw.githubusercontent.com` (GitHub) | At most once a day | Downloads the list of working public trackers from github.com/ngosang/trackerslist |
| `api.cloudflareclient.com` | Once, when you turn on the built-in VPN | Registers the free WARP device |
| Public trackers | While a public torrent runs | Added to public torrents only, never to private ones, so torrents with few or dead trackers still find peers. They see the address of your route |

## What stays on your PC

- The built-in VPN's private keys are kept in the system keychain (Windows Credential
  Manager, macOS Keychain, Secret Service on Linux), never in the app's database.
- An exported settings file holds only your choices (download folder, downloads at once,
  seeding rules, upload limit, WARP-only, route). It holds no key, no tunnel and no
  measurement.
- The log file (`uni-downloader.log` in the app's data folder) does not record your IP
  address or any key. Error messages in it can contain download links and peer addresses.
