<script lang="ts">
  import { invoke } from "@tauri-apps/api/core";
  import { listen } from "@tauri-apps/api/event";
  import { openUrl } from "@tauri-apps/plugin-opener";
  import { onMount } from "svelte";
  import {
    bytes,
    eta,
    netLine,
    slowText,
    stateText,
    type FileStatus,
    type NetStatus,
    type Task,
    type WarpStatus,
  } from "$lib/api";

  let tasks = $state<Task[]>([]);
  let net = $state<NetStatus | null>(null);
  /** Total download speed, one sample per second, last 5 minutes. */
  let history = $state<number[]>([]);
  /** "auto", "off" or "custom" (then `capMBs` holds MB/s). */
  let capMode = $state("auto");
  let capMBs = $state(1);
  let input = $state("");
  let dest = $state("");
  let error = $state("");
  let confirmRemove = $state<string | null>(null);
  /** File lists of the torrent tasks whose "Files" panel is open. */
  let files = $state<Record<string, FileStatus[]>>({});
  let settingsOpen = $state(false);
  /** The built-in VPN's tunnel ("Cloudflare WARP" or a WireGuard file's name). */
  let tunnelName = $state<string | null>(null);
  /** Showing the one-sentence notice before the first WARP registration. */
  let vpnConsent = $state(false);
  let vpnBusy = $state(false);
  let vpnError = $state("");
  let leakResult = $state("");
  let tipHidden = $state(localStorage.getItem("vpnTipHidden") === "1");
  let maxActive = $state(3);
  /** Download limit in bytes/s; 0 means none. */
  let downLimit = $state(0);
  /** Seeding rules; null while torrents are unavailable. */
  let seed = $state<{ ratio: number; minutes: number | null } | null>(null);
  let settingsNote = $state("");

  onMount(() => {
    invoke<number>("max_active").then((n) => (maxActive = n));
    invoke<number>("download_limit").then((b) => (downLimit = b));
    invoke<{ ratio: number; minutes: number | null }>("seed_rules").then((r) => (seed = r), () => {});
    invoke<string | null>("tunnel_name").then((n) => (tunnelName = n));
    invoke<string>("default_dir").then((d) => (dest ||= d));
    invoke<Task[]>("list").then((l) => (tasks = l));
    invoke<NetStatus>("net_status").then((n) => (net = n));
    invoke<string>("upload_cap").then((c) => {
      if (c === "auto" || c === "off") capMode = c;
      else [capMode, capMBs] = ["custom", Number(c) / 1_000_000];
    });
    const offs = [
      listen<Task[]>("task-updated", (e) => {
        tasks = e.payload;
        const total = tasks.reduce((s, t) => s + (t.state.kind === "running" ? t.speed_bps : 0), 0);
        history = [...history.slice(-299), total];
        for (const id of Object.keys(files)) loadFiles(id);
      }),
      listen<NetStatus>("net-status", (e) => (net = e.payload)),
      listen<string>("notice", (e) => (error = e.payload)),
    ];
    return () => offs.forEach((o) => o.then((f) => f()));
  });

  async function loadFiles(id: string) {
    try {
      files[id] = await invoke<FileStatus[]>("files", { id });
    } catch (err) {
      error = String(err);
    }
  }

  function toggleFiles(id: string) {
    if (files[id]) delete files[id];
    else loadFiles(id);
  }

  async function pick(id: string, index: number, on: boolean) {
    const picked = files[id].filter((f) => (f.index === index ? on : f.selected)).map((f) => f.index);
    await act("set_files", { id, files: picked });
    loadFiles(id);
  }

  async function add(e: SubmitEvent) {
    e.preventDefault();
    error = "";
    // One link per line, so a pasted list adds them all.
    for (const line of input.split(/\r?\n/).filter((l) => l.trim())) {
      try {
        await invoke("add", { input: line, dest });
      } catch (err) {
        error = String(err);
        return;
      }
    }
    input = "";
    tasks = await invoke<Task[]>("list");
  }

  async function act(cmd: string, args: Record<string, unknown>) {
    error = "";
    try {
      await invoke(cmd, args);
    } catch (err) {
      error = String(err);
    }
    confirmRemove = null;
    tasks = await invoke<Task[]>("list");
  }

  function setCap() {
    const cap = capMode === "custom" ? String(Math.round(capMBs * 1_000_000)) : capMode;
    act("set_upload_cap", { cap });
  }

  /** Runs a built-in VPN command, then reloads what the VPN panel shows. */
  async function vpn(cmd: string, args: Record<string, unknown> = {}) {
    vpnError = "";
    vpnBusy = true;
    try {
      await invoke(cmd, args);
      vpnConsent = false;
    } catch (err) {
      vpnError = String(err);
    }
    tunnelName = await invoke<string | null>("tunnel_name");
    net = await invoke<NetStatus>("net_status");
    vpnBusy = false;
  }

  function vpnSwitch(on: boolean) {
    if (on && !tunnelName) vpnConsent = true; // first time: say what WARP means first
    else vpn("set_want_tunnel", { on });
  }

  async function importConf(e: Event & { currentTarget: HTMLInputElement }) {
    const input = e.currentTarget;
    const file = input.files?.[0];
    if (!file) return;
    await vpn("tunnel_import", { name: file.name.replace(/\.conf$/i, ""), conf: await file.text() });
    input.value = "";
  }

  async function checkLeaks() {
    leakResult = "Checking…";
    try {
      const t = await invoke<WarpStatus>("leak_check");
      net = await invoke<NetStatus>("net_status");
      leakResult = net.leak_blocked
        ? "Leak blocked: your own address showed through the VPN. Downloads are paused."
        : `Passed: downloads leave through ${t.state !== "off" ? "Cloudflare WARP" : "the VPN"}${t.colo ? ` (${t.colo})` : ""}.`;
    } catch (err) {
      leakResult = String(err);
    }
  }

  async function exportSettings() {
    try {
      settingsNote = `Saved to ${await invoke<string>("export_settings")}`;
    } catch (err) {
      settingsNote = String(err);
    }
  }

  async function importSettings(e: Event & { currentTarget: HTMLInputElement }) {
    const input = e.currentTarget;
    const file = input.files?.[0];
    if (!file) return;
    try {
      await invoke("import_settings", { json: await file.text() });
      settingsNote = "Settings imported. Network changes apply after a restart.";
      maxActive = await invoke<number>("max_active");
      downLimit = await invoke<number>("download_limit");
      dest = await invoke<string>("default_dir");
      net = await invoke<NetStatus>("net_status");
      seed = await invoke<typeof seed>("seed_rules").catch(() => seed);
    } catch (err) {
      settingsNote = String(err);
    }
    input.value = "";
  }

  function hideTip() {
    tipHidden = true;
    localStorage.setItem("vpnTipHidden", "1");
  }

  const ago = (unix: number) => `${Math.max(0, Math.round(Date.now() / 1000 - unix))} s ago`;

  /** SVG points for the speed graph, 300 x 40. */
  const graph = $derived.by(() => {
    const max = Math.max(...history, 1);
    return {
      max,
      points: history.map((v, i) => `${i + 300 - history.length},${40 - (v / max) * 38}`).join(" "),
    };
  });
  const totalSpeed = $derived(history.at(-1) ?? 0);

  const canPause = (t: Task) =>
    ["queued", "running", "stalled", "seeding"].includes(t.state.kind);
  const canResume = (t: Task) => ["paused", "failed"].includes(t.state.kind);
  const percent = (t: Task) =>
    t.total ? Math.min(100, (t.done / t.total) * 100) : t.state.kind === "done" ? 100 : 0;
</script>

<main>
  <form onsubmit={add}>
    <label for="link">Link, magnet or .torrent file</label>
    <div class="row">
      <textarea
        id="link"
        rows="1"
        bind:value={input}
        placeholder="Paste a link here"
        onkeydown={(e) => {
          if (e.key === "Enter" && !e.shiftKey) {
            e.preventDefault();
            (e.currentTarget.form as HTMLFormElement).requestSubmit();
          }
        }}
      ></textarea>
      <button type="submit" disabled={!input.trim()}>Add</button>
    </div>
    <label class="dest">
      Save to
      <input
        bind:value={dest}
        aria-label="Save to folder"
        onchange={() => act("set_default_dir", { dir: dest })}
      />
    </label>
    {#if error}<p class="error" role="alert">{error}</p>{/if}
  </form>

  {#if net}
    <section class="net" aria-label="Network">
      <div class="status">
        <span role="status" data-held={net.held}>
          {#if net.route === "direct" && net.port_open !== null}
            <span class="dot" data-ok={net.port_open} aria-hidden="true"></span>
          {/if}
          {netLine(net)}
        </span>
        <span class="speed" title="Total download speed, 10-second average">
          {bytes(totalSpeed)}/s
        </span>
      </div>
      <svg viewBox="0 0 300 40" preserveAspectRatio="none" role="img"
        aria-label="Download speed over the last 5 minutes, peak {bytes(graph.max)}/s">
        <polyline points={graph.points} />
      </svg>
      {#if net.warp.state !== "off"}
        <p class="hint">Incoming connections blocked by WARP. This is normal; the app works around it.</p>
      {:else if net.route === "direct" && net.port_open === false}
        <p class="hint">Incoming connections blocked. Downloads still work but may be slower.</p>
      {/if}
      {#if net.restart_needed}
        <p class="notice">
          {net.route === "tunnel" && net.warp.state !== "off"
            ? "The 1.1.1.1 app is on, so downloads will use it instead of the built-in VPN."
            : "The new network setting applies after a restart."}
          Restart transfers now? Peers will reconnect.
          <button onclick={() => invoke("restart")}>Restart now</button>
        </p>
      {:else if !tipHidden && net.warp.state === "off" && !net.want_tunnel}
        <p class="notice">
          Hide your IP while downloading?
          <button
            onclick={() => {
              settingsOpen = true;
              vpnSwitch(true);
            }}>Turn on the free built-in VPN.</button
          >
          <button aria-label="Dismiss this tip" onclick={hideTip}>×</button>
        </p>
      {/if}
      <details bind:open={settingsOpen}>
        <summary>Settings</summary>
        <label class="cap">
          Downloads at once
          <input
            type="number"
            min="1"
            max="20"
            value={maxActive}
            onchange={(e) => {
              maxActive = Math.max(1, e.currentTarget.valueAsNumber || 1);
              act("set_max_active", { n: maxActive });
            }}
          />
        </label>
        <label class="cap">
          Download limit
          <input
            type="number"
            min="0"
            step="0.5"
            placeholder="none"
            value={downLimit ? downLimit / 1e6 : ""}
            onchange={async (e) => {
              const mb = e.currentTarget.valueAsNumber;
              try {
                downLimit = await invoke<number>("set_download_limit", {
                  bps: mb > 0 ? Math.round(mb * 1e6) : 0,
                });
              } catch (err) {
                error = String(err);
              }
            }}
          /> MB/s
        </label>
        {#if seed}
          <label class="cap">
            Stop seeding at ratio
            <input
              type="number"
              min="0"
              step="0.1"
              value={seed.ratio}
              onchange={(e) => {
                seed = { ...seed!, ratio: Math.max(0, e.currentTarget.valueAsNumber || 0) };
                act("set_seed_rules", { rules: seed });
              }}
            />
            or after
            <input
              type="number"
              min="1"
              placeholder="no limit"
              value={seed.minutes ?? ""}
              onchange={(e) => {
                const m = e.currentTarget.valueAsNumber;
                seed = { ...seed!, minutes: m > 0 ? Math.round(m) : null };
                act("set_seed_rules", { rules: seed });
              }}
              aria-label="Stop seeding after this many minutes"
            /> minutes
          </label>
        {/if}
        <label class="check">
          <input
            type="checkbox"
            checked={net.warp_only}
            onchange={(e) => act("set_warp_only", { on: e.currentTarget.checked })}
          />
          Only download through WARP
        </label>
        <p class="hint">
          Stops every download within a second when WARP disconnects and resumes it when WARP is
          back. On Windows, traffic can leave without WARP for up to 1 second.
        </p>
        <label class="cap">
          Upload limit
          <select
            value={capMode}
            onchange={(e) => {
              capMode = e.currentTarget.value;
              setCap();
            }}
          >
            <option value="auto">Automatic (80% of what WARP carries)</option>
            <option value="off">No limit</option>
            <option value="custom">Custom</option>
          </select>
          {#if capMode === "custom"}
            <input
              type="number"
              min="0.05"
              step="0.05"
              value={capMBs}
              onchange={(e) => {
                capMBs = e.currentTarget.valueAsNumber || capMBs;
                setCap();
              }}
              aria-label="Upload limit in MB/s"
            /> MB/s
          {/if}
        </label>
        <fieldset>
          <legend>Built-in VPN</legend>
          <label class="check">
            <input
              type="checkbox"
              checked={net.want_tunnel || vpnConsent}
              disabled={vpnBusy}
              onchange={(e) => vpnSwitch(e.currentTarget.checked)}
            />
            Send downloads through the built-in VPN (free, no account, only this app)
          </label>
          {#if vpnConsent}
            <p>
              Uses Cloudflare WARP. Cloudflare sees your IP; their terms apply.
              <button disabled={vpnBusy} onclick={() => vpn("tunnel_enable_warp")}>Continue</button>
              <button disabled={vpnBusy} onclick={() => (vpnConsent = false)}>Cancel</button>
            </p>
          {/if}
          {#if net.warp.state !== "off"}
            <p class="hint">The 1.1.1.1 app is on, so downloads use it; the built-in VPN takes over when it is off.</p>
          {/if}
          {#if tunnelName}
            <p class="hint">Tunnel: {tunnelName}</p>
          {/if}
          {#if net.route === "tunnel" && net.tunnel}
            <p>
              {net.tunnel.up ? "Connected" : "Not connected"}{net.tunnel.colo
                ? ` · Cloudflare location ${net.tunnel.colo}`
                : ""}{net.tunnel.last_handshake ? ` · last handshake ${ago(net.tunnel.last_handshake)}` : ""}
              <button disabled={!net.tunnel.up} onclick={checkLeaks}>Check for leaks</button>
            </p>
            {#if leakResult}<p role="status">{leakResult}</p>{/if}
          {/if}
          <label class="check">
            Use my own WireGuard file instead
            <input type="file" accept=".conf" disabled={vpnBusy} onchange={importConf} />
          </label>
          {#if vpnError || net.tunnel_error}
            <p class="error" role="alert">
              {vpnError || net.tunnel_error}
              <a
                href="https://one.one.one.one/"
                onclick={(e) => {
                  e.preventDefault();
                  openUrl("https://one.one.one.one/");
                }}>Get the free 1.1.1.1 app</a
              >
            </p>
          {/if}
        </fieldset>
        <p class="cap">
          Settings file
          <button onclick={exportSettings}>Export</button>
          <label class="check">
            Import
            <input type="file" accept=".json" onchange={importSettings} />
          </label>
        </p>
        {#if settingsNote}<p class="hint" role="status">{settingsNote}</p>{/if}
      </details>
    </section>
  {/if}

  {#if tasks.length === 0}
    <p class="empty">No downloads yet. Paste a link above.</p>
  {:else}
    <ul>
      {#each tasks as t (t.id)}
        <li data-state={t.state.kind}>
          <div class="top">
            <span class="name" title={t.name}>{t.name}</span>
            <span class="actions">
              {#if confirmRemove === t.id}
                <button onclick={() => act("remove", { id: t.id, deleteFiles: false })}>
                  Remove from list
                </button>
                <button
                  class="danger"
                  onclick={() => act("remove", { id: t.id, deleteFiles: true })}
                >
                  Remove and delete files
                </button>
                <button onclick={() => (confirmRemove = null)}>Cancel</button>
              {:else}
                {#if t.state.kind === "stalled" && t.state.reason !== "vpn_down"}
                  <button onclick={() => act("retry_now", { id: t.id })}>
                    {t.source.type === "http" ? "Retry now" : "Look for peers again"}
                  </button>
                {/if}
                {#if canPause(t)}
                  <button onclick={() => act("pause", { id: t.id })}>Pause</button>
                {:else if canResume(t)}
                  <button onclick={() => act("resume", { id: t.id })}>
                    {t.state.kind === "failed" ? "Retry" : "Resume"}
                  </button>
                {/if}
                {#if t.source.type !== "http"}
                  <button aria-expanded={!!files[t.id]} onclick={() => toggleFiles(t.id)}>
                    Files
                  </button>
                {/if}
                <button onclick={() => (confirmRemove = t.id)}>Remove</button>
              {/if}
            </span>
          </div>
          <progress max="100" value={percent(t)} aria-label="Progress of {t.name}"></progress>
          <div class="info">
            <span class="state">{stateText(t.state, net?.route)}</span>
            <span>
              {bytes(t.done)}{t.total !== null ? ` of ${bytes(t.total)}` : ""}
              {#if t.total}({percent(t).toFixed(1)}%){/if}
            </span>
            {#if t.state.kind === "running" || t.state.kind === "seeding"}
              <span>{bytes(t.speed_bps)}/s</span>
            {/if}
            {#if eta(t)}<span>{eta(t)} left</span>{/if}
          </div>
          {#if t.slow}<p class="slow">{slowText(t.slow)}</p>{/if}
          {#if files[t.id]}
            {#if files[t.id].length === 0}
              <p class="files-empty">Getting the file list from peers…</p>
            {:else}
              <ul class="files" aria-label="Files of {t.name}">
                {#each files[t.id] as f (f.index)}
                  <li>
                    <label>
                      <input
                        type="checkbox"
                        checked={f.selected}
                        disabled={f.selected && files[t.id].filter((x) => x.selected).length === 1}
                        onchange={(e) => pick(t.id, f.index, e.currentTarget.checked)}
                      />
                      <span class="path" title={f.path}>{f.path}</span>
                    </label>
                    <span class="size">
                      {f.selected ? `${Math.floor((f.done / Math.max(f.len, 1)) * 100)}% of ` : ""}{bytes(
                        f.len,
                      )}
                    </span>
                  </li>
                {/each}
              </ul>
            {/if}
          {/if}
        </li>
      {/each}
    </ul>
  {/if}
</main>

<style>
  :global(:root) {
    font-family: system-ui, sans-serif;
    font-size: 15px;
    color: #111;
    background: #f6f6f6;
  }
  @media (prefers-color-scheme: dark) {
    :global(:root) {
      color: #eee;
      background: #1e1e1e;
    }
    textarea,
    input,
    button,
    li {
      background: #2a2a2a;
      color: inherit;
      border-color: #444;
    }
    .slow {
      color: #e8b84a;
    }
  }
  :global(body) {
    margin: 0;
  }
  main {
    padding: 1rem;
    max-width: 60rem;
    margin: 0 auto;
  }
  label {
    font-weight: 600;
  }
  .row {
    display: flex;
    gap: 0.5rem;
    margin: 0.3rem 0;
  }
  textarea {
    flex: 1;
    resize: vertical;
    font: inherit;
    padding: 0.5rem;
    border: 1px solid #bbb;
    border-radius: 6px;
  }
  .dest {
    display: flex;
    align-items: center;
    gap: 0.5rem;
    font-weight: normal;
  }
  .dest input {
    flex: 1;
    font: inherit;
    padding: 0.25rem 0.4rem;
    border: 1px solid #bbb;
    border-radius: 6px;
  }
  button {
    font: inherit;
    padding: 0.3rem 0.8rem;
    border: 1px solid #bbb;
    border-radius: 6px;
    background: #fff;
    cursor: pointer;
  }
  button:disabled {
    opacity: 0.5;
    cursor: default;
  }
  .danger {
    color: #b00020;
  }
  .error {
    color: #b00020;
  }
  .empty {
    opacity: 0.7;
    margin-top: 2rem;
    text-align: center;
  }
  ul {
    list-style: none;
    padding: 0;
    margin: 1rem 0 0;
    display: grid;
    gap: 0.5rem;
  }
  li {
    background: #fff;
    border: 1px solid #ddd;
    border-radius: 8px;
    padding: 0.6rem 0.8rem;
  }
  .top {
    display: flex;
    justify-content: space-between;
    gap: 0.5rem;
    align-items: center;
  }
  .name {
    font-weight: 600;
    overflow: hidden;
    text-overflow: ellipsis;
    white-space: nowrap;
  }
  .actions {
    display: flex;
    gap: 0.3rem;
    flex-shrink: 0;
  }
  progress {
    width: 100%;
    height: 0.6rem;
    margin: 0.4rem 0 0.2rem;
  }
  .info {
    display: flex;
    flex-wrap: wrap;
    gap: 0 1rem;
    font-size: 0.85rem;
    opacity: 0.85;
  }
  li[data-state="failed"] .state {
    color: #b00020;
  }
  .files {
    margin-top: 0.4rem;
    gap: 0;
    font-size: 0.85rem;
  }
  .files li {
    display: flex;
    justify-content: space-between;
    gap: 1rem;
    border: none;
    border-top: 1px solid #eee;
    border-radius: 0;
    padding: 0.2rem 0;
    background: none;
  }
  .files label {
    display: flex;
    gap: 0.4rem;
    font-weight: normal;
    min-width: 0;
  }
  .files .path {
    overflow: hidden;
    text-overflow: ellipsis;
    white-space: nowrap;
  }
  .files .size {
    flex-shrink: 0;
    opacity: 0.8;
  }
  .net {
    margin-top: 0.8rem;
    font-size: 0.85rem;
  }
  .status {
    display: flex;
    justify-content: space-between;
    gap: 1rem;
  }
  .status [data-held="true"] {
    color: #b00020;
  }
  .speed {
    font-variant-numeric: tabular-nums;
    flex-shrink: 0;
  }
  svg {
    width: 100%;
    height: 2.5rem;
    background: rgba(127, 127, 127, 0.08);
    border-radius: 4px;
  }
  polyline {
    fill: none;
    stroke: #2a7ae2;
    stroke-width: 1.5;
    vector-effect: non-scaling-stroke;
  }
  .hint {
    margin: 0.2rem 0;
    opacity: 0.7;
  }
  .check,
  .cap {
    display: flex;
    align-items: center;
    gap: 0.4rem;
    font-weight: normal;
    margin-top: 0.4rem;
  }
  .cap input[type="number"] {
    width: 5rem;
  }
  .slow {
    margin: 0.2rem 0 0;
    font-size: 0.85rem;
    color: #8a5a00;
  }
  .dot {
    display: inline-block;
    width: 0.55rem;
    height: 0.55rem;
    border-radius: 50%;
    margin-right: 0.3rem;
    background: #d4a017;
  }
  .dot[data-ok="true"] {
    background: #2e9d4a;
  }
  .notice {
    margin: 0.4rem 0;
    padding: 0.3rem 0.6rem;
    border-radius: 6px;
    background: rgba(42, 122, 226, 0.12);
  }
  fieldset {
    margin-top: 0.6rem;
    border: 1px solid rgba(127, 127, 127, 0.4);
    border-radius: 6px;
  }
  legend {
    font-weight: 600;
  }
  .files-empty {
    font-size: 0.85rem;
    opacity: 0.7;
    margin: 0.4rem 0 0;
  }
</style>
