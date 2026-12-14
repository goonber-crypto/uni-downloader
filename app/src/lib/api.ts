// Types that mirror udl-core's serde output, plus small display helpers.

export type StallReason =
  | "no_peers"
  | "port_closed"
  | "tracker_dead"
  | "network_down"
  | "vpn_down"
  | "server_refused";

export type State =
  | { kind: "queued" }
  | { kind: "running" }
  | { kind: "paused" }
  | { kind: "seeding" }
  | { kind: "stalled"; reason: StallReason }
  | { kind: "done" }
  | { kind: "failed"; error: string };

export type Source =
  | { type: "http"; value: string }
  | { type: "magnet"; value: string }
  | { type: "torrent_file"; value: string };

export type SlowCause =
  | { kind: "limit"; limit_bps: number }
  | { kind: "few_peers"; peers: number }
  | { kind: "line"; line_bps: number }
  | { kind: "server" };

export interface Task {
  id: string;
  source: Source;
  dest: string;
  name: string;
  state: State;
  total: number | null;
  done: number;
  speed_bps: number;
  /** Why it stays under 5 MB/s, once it has for 2 minutes. */
  slow: SlowCause | null;
}

/** One line under a download that stays under the 5 MB/s floor. */
export function slowText(s: SlowCause): string {
  switch (s.kind) {
    case "limit":
      return `Your download limit (${bytes(s.limit_bps)}/s) sets the speed.`;
    case "few_peers":
      return `Only ${s.peers} peer${s.peers === 1 ? "" : "s"} connected. Speed depends on them.`;
    case "line":
      return `Your connection is the limit: it measured ${bytes(s.line_bps)}/s for all downloads together.`;
    case "server":
      return "The server limits how fast it sends this file.";
  }
}

export interface FileStatus {
  index: number;
  path: string;
  len: number;
  done: number;
  selected: boolean;
}

export type Route = "direct" | "warp" | "tunnel";

export interface WarpStatus {
  state: "off" | "on" | "plus";
  adapter_up: boolean;
  egress_ip: string | null;
  colo: string | null;
}

export interface TunnelStatus {
  up: boolean;
  /** Unix seconds of the last WireGuard handshake. */
  last_handshake: number | null;
  egress_ip: string | null;
  colo: string | null;
  /** The exit is Cloudflare WARP. */
  warp: boolean;
}

export interface NetStatus {
  route: Route;
  warp: WarpStatus;
  warp_only: boolean;
  held: boolean;
  peers: number;
  upload_cap_bps: number | null;
  want_tunnel: boolean;
  tunnel: TunnelStatus | null;
  tunnel_error: string | null;
  leak_blocked: boolean;
  restart_needed: boolean;
  /** Route Direct: peers can connect to us; null until known. */
  port_open: boolean | null;
}

/** One status line, e.g. "WARP on (LAX) · outgoing only · 37 peers · upload capped at 1.6 MB/s". */
export function netLine(n: NetStatus): string {
  const parts: string[] = [];
  if (n.route === "tunnel") {
    const where = [n.tunnel?.warp ? "WARP" : "", n.tunnel?.colo ?? ""].filter(Boolean).join(", ");
    parts.push(`Built-in VPN${where ? ` (${where})` : ""}`, "outgoing only");
  } else if (n.warp.state !== "off") {
    const colo = n.warp.colo ? ` (${n.warp.colo})` : "";
    parts.push(`WARP${n.warp.state === "plus" ? "+" : ""} on${colo}`, "outgoing only");
  } else {
    parts.push(n.route === "warp" ? "WARP off" : "Direct connection");
    if (n.route === "direct" && n.port_open !== null) {
      parts.push(n.port_open ? "incoming connections work" : "incoming connections blocked");
    }
  }
  if (n.leak_blocked) parts.push("paused: leak blocked");
  else if (n.held) parts.push(n.route === "tunnel" ? "paused: VPN down" : "paused: WARP down");
  parts.push(`${n.peers} peer${n.peers === 1 ? "" : "s"}`);
  if (n.upload_cap_bps) parts.push(`upload capped at ${bytes(n.upload_cap_bps)}/s`);
  return parts.join(" · ");
}

const STALL_TEXT: Record<StallReason, string> = {
  no_peers: "No peers yet",
  port_closed: "Incoming port closed",
  tracker_dead: "Trackers not answering",
  network_down: "Network down, retrying",
  vpn_down: "Paused: VPN down",
  server_refused: "Server refused, retrying",
};

export function stateText(s: State, route?: Route): string {
  if (s.kind === "stalled" && s.reason === "vpn_down" && route !== "tunnel") {
    return "Paused: WARP down";
  }
  switch (s.kind) {
    case "queued":
      return "Waiting";
    case "running":
      return "Downloading";
    case "paused":
      return "Paused";
    case "seeding":
      return "Seeding";
    case "stalled":
      return STALL_TEXT[s.reason];
    case "done":
      return "Done";
    case "failed":
      return s.error;
  }
}

/** Bytes in decimal units (1 MB = 1,000,000 bytes), as the 5 MB/s floor is stated. */
export function bytes(n: number): string {
  const units = ["B", "KB", "MB", "GB", "TB"];
  let i = 0;
  while (n >= 1000 && i < units.length - 1) {
    n /= 1000;
    i++;
  }
  return `${n.toFixed(i === 0 || n >= 100 ? 0 : 1)} ${units[i]}`;
}

export function eta(t: Task): string {
  if (t.total === null || t.speed_bps <= 0 || t.state.kind !== "running") return "";
  const s = Math.ceil((t.total - t.done) / t.speed_bps);
  if (s < 60) return `${s} s`;
  if (s < 3600) return `${Math.floor(s / 60)} min ${s % 60} s`;
  return `${Math.floor(s / 3600)} h ${Math.floor((s % 3600) / 60)} min`;
}
