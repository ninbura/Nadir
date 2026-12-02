# Working on Nadir

For humans and agents. Protocol findings live in `docs/FINDINGS.md` and the
local WebSocket API spec lives in `docs/API.md`.

## Before you push

```sh
cargo fmt --all
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
```

The toolchain is pinned in `rust-toolchain.toml`.

## Naming and trademark rules

- The project, repo, app, and plugin are named **Nadir**.
- Tagline: "an unofficial controller for OBSBOT Tail 2 cameras".
- Never use `obsbot` as a prefix or main name of any crate, binary, bundle ID,
  or plugin.
- Never include OBSBOT logos, product photos, or stylized wordmarks.
- Plugin display name is `Nadir` (never include "Plugin" or "Stream Deck").

## How the code is shaped

- `nadir-core` is an async Rust library on `tokio` with no platform-specific
  code. Keep camera protocol, motion, shot storage, and config logic here.
- `nadir-protocol` holds versioned (`"v": 1`) local WebSocket message types
  (`serde` + `schemars`) shared by the desktop app and plugins.
- `nadir-app` is the GPUI desktop UI and local `127.0.0.1` WebSocket server.
- `nadir-streamdeck` is the Stream Deck / OpenDeck plugin binary.
- Errors: `thiserror` in library crates, `anyhow` in binaries and examples.
  Error messages name what failed and why.
- Camera IP and settings always come from config, environment, or CLI flags —
  never hard-coded.

## Hardware safety rules

- Never call factory reset, firmware update, SD format, network configuration
  changes, or USB/output mode changes. Only call `poweroff` / `poweron`
  (hibernate/wake) when explicitly requested.
- Any joystick-style (`gimbalcontrol`) move must send its stop command in a
  guaranteed cleanup path, including on errors and timeouts.
- Bind Nadir's own local API strictly to `127.0.0.1`.

## Style

- Simple beats clever. Avoid unnecessary traits, generics, or builders until
  there is a real second use.
- No `unwrap`/`expect`/`todo!`/`unimplemented!`/`dbg!` outside tests (enforced
  by clippy).
- `unsafe` is forbidden.
- New dependencies go in `[workspace.dependencies]`.
- Comments explain why, not what. Doc comments on public items.
- Unit tests live next to the code (especially VISCA encoding/decoding and
  protocol framing).

## Commits and PRs

- Commit subjects: `area: what changed`, lower case (`visca: decode pan/tilt inquiry`).
- Keep PRs small and focused.
- This repository is public: never commit real LAN IPs, hostnames, credentials,
  or machine-specific signing details. Use RFC 5737 placeholders (`192.0.2.x` or
  `<camera-ip>`) in docs and examples.
