# Commands

Every "Verify" step in PLAN.md uses only these commands. Run them from the repository root unless a line says otherwise.

## Prerequisites
- Rust stable (via rustup), with `clippy` and `rustfmt`.
- Node.js 22 LTS (Vite 8 needs Node 20.19 or newer).
- Windows: Visual Studio 2022 Build Tools, "Desktop development with C++" workload. WebView2 ships with Windows 11.
- Linux: `sudo apt install libwebkit2gtk-4.1-dev libappindicator3-dev librsvg2-dev patchelf libxdo-dev libssl-dev build-essential`
- macOS: Xcode Command Line Tools.

## First setup
```
cd app && npm ci
```

## Build
```
cargo build
```

## Test
```
cargo test --workspace
```

## Lint
```
cargo clippy --workspace --all-targets -- -D warnings
cargo fmt --all --check
cd app && npm run check
```

## Run the app (development)
```
cd app && npm run tauri dev
```
`cargo tauri dev` works too if you install the CLI with `cargo install tauri-cli --version "^2"`.

## Build installers
```
cd app && npm run tauri build
```
Installers land in `target/release/bundle/`.
