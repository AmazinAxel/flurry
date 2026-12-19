# Development

Flurry is a Rust Wayland shell with its own toolkit: no GTK, no async runtime.

```fish
nix-shell        # or nix develop
cargo test
cargo clippy
cargo build --release
nix build .#default
```

## Layout

| Path | What |
| --- | --- |
| `app.rs` | entry point, `flurry-shell` |
| `ui/` | the toolkit: poll loop, Wayland surfaces, box model, HarfBuzz text, icons |
| `lib/` | services (D-Bus, iwd, bluetooth, PipeWire, mpd, notifications, clipboard...) and shared widgets |
| `widgets/` | one file or directory per window |
| `sideview/` | the separate Servo crate and its sandbox broker |
| `package.nix` | the only copy of setting defaults; writes `settings.rs` at build |

## Visual checks

```fish
tests/capture/run.sh <flurry-shell> <out-dir>
```

Captures every window in an isolated headless sway, never your live session. Compare two runs with `tests/capture/sbs.sh`.

## Sideview tests

Servo can't build in CI, so the sandbox pieces are std + libc only and tested from the main crate:

```fish
cargo test --test sideview-claude --test sideview-broker
```
