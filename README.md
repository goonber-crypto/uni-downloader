# Uni Downloader

A free, open-source desktop app that downloads torrents (magnet links and `.torrent` files) and direct HTTP/HTTPS links in one queue, fast. It fixes its own network problems instead of asking you to change your computer, works well with the Cloudflare 1.1.1.1 app (WARP) turned on, and has a built-in VPN for people who cannot run that app.

Status: in development, not released yet. See [PLAN.md](PLAN.md) for the build plan and what is done.

## What it does

- **One queue for links and torrents.** Paste HTTP(S) links, magnet links or `.torrent` files. Big HTTP files download over several connections at once and resume after a crash. Torrents let you pick files and stop seeding by ratio or time.
- **Works with the 1.1.1.1 app.** Detects WARP, tunes torrents for outgoing-only connections, caps upload so downloads stay fast, and can stop every download the moment WARP disconnects.
- **Built-in VPN.** One click sends only this app's downloads through a free Cloudflare WARP tunnel, with no account, no admin rights and no driver. Or import your own WireGuard file. A dead tunnel pauses downloads; it never leaks to the direct path.
- **Fixes itself.** Notices network changes and wake from sleep, retries at once, and tells you in one line why a download is under 5 MB/s.

Privacy: see [docs/privacy.md](docs/privacy.md) for what each route hides and from whom.

## Build and run
See [docs/commands.md](docs/commands.md).

## License
GPL-3.0-or-later. See [LICENSE](LICENSE).
