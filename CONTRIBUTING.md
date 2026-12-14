# Contributing

1. Read [PLAN.md](PLAN.md). Work is split into phases and tasks; each task has a "Verify" step.
2. Use only the commands in [docs/commands.md](docs/commands.md) to build, test and run.
3. Before you open a pull request, these must pass: `cargo test --workspace`, `cargo clippy --workspace --all-targets -- -D warnings`, `cargo fmt --all --check`.
4. `/core` must never depend on Tauri. The UI talks to the core only through Tauri commands in `app/src-tauri`.
5. No telemetry, ads or paid features.

By contributing you agree that your work is licensed under GPL-3.0-or-later.
