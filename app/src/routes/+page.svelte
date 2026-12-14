<script lang="ts">
  import { invoke } from "@tauri-apps/api/core";

  let coreVersion = $state("");

  invoke<string>("core_version").then((v) => (coreVersion = v));
</script>

<main>
  <h1>Uni Downloader</h1>
  <p>Core {coreVersion || "…"}</p>
</main>

<style>
  :root {
    font-family: system-ui, sans-serif;
    color: #0f0f0f;
    background-color: #f6f6f6;
  }
  @media (prefers-color-scheme: dark) {
    :root {
      color: #f6f6f6;
      background-color: #1e1e1e;
    }
  }
  main {
    padding: 2rem;
  }
</style>
