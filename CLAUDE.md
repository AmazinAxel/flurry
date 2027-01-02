# flurry

Rust Wayland shell for sway (no GTK, no async runtime), consumed by borealis. **Public repo**: no private info, no hardcoded user paths (`lib/xdg.rs`).

## Layout
- `app.rs`: entry of `flurry-shell`, the only binary, run by the systemd user service. No CLI: sway binds are `nop flurry <cmd> [arg]`, received over sway IPC and dispatched in `request`, which also lists what works while locked. Started as `pinentry-flurry` (a symlink) it is gpg-agent's pinentry and forwards to the running shell.
- `ui/`: the toolkit. `runtime.rs` (one poll loop, timers, small executor), `wayland/` (surfaces, lock, clipboard, screencopy), `node.rs` (box model + painting), `text.rs`, `image.rs`, `entry.rs`, `icons.rs` (baked by `build.rs`; style spec in `ICONS.md`).
- `lib/`: services speaking native protocols (D-Bus, PipeWire, sway, MPD, iwd, rtnetlink), plumbing, shared widget behavior. `widgets/`: one file or directory per window.
- `sideview/`: separate Servo crate, see below.
- `package.nix`, `hm-module.nix`: package and `programs.flurry`. `tests/capture/`: screenshots.

## Rules
- **Settings are Nix-only.** Defaults live only in `package.nix`, which validates them and writes `settings.rs` at build; the checked-in `settings.rs` is the dev copy. A new setting touches `package.nix`, `hm-module.nix` and `settings.rs`. No runtime config files.
- **Never add systemd sandbox options to the user unit.** Nearly all imply NoNewPrivileges there, which breaks the setuid `unix_chkpwd` (password unlock) and gpu-screen-recorder's wrapper.
- Never block the poll loop, no polling: fds, inotify and deadline timers; slow work goes to `blocking`. Hidden windows don't paint or tick.
- A keypress never waits: sway requests take a callback (`_now` reads at launch only), mpd is one pipelined connection parked in `idle`, and a press shows before the reply corrects it. First shows are paid ahead after login (`lib/warm.rs`: fonts, wallpaper blurs, list dialogs laid out once).
- Data from other processes (D-Bus, MPD, PipeWire, file names, clipboard, tmux hosts) is untrusted: bound it, never panic on it. Panics must unwind, since the runtime contains them.
- Secrets use `entry::Secret`/`wipe`, never argv or logs. Core dumps are off, so `/proc/self` is closed to other processes too (portals refuse us: hence `busctl` for the color scheme).
- Locked means nothing may open over or behind the lock screen. If the shell dies, sway stays locked and the restarted shell relocks from its marker.
- Shell wording: numbers and icons; English only for errors.

## Clipboard
History in `$XDG_RUNTIME_DIR/flurry/clipboard`, entries expire after 1 h unless pinned (`added` = `PINNED`; a wipe takes pins too); password managers are skipped (`clipboardExclude`). Recompressed videos in `~/.cache/flurry` go after 24 h. A wipe, which every lock does, deletes both. ffmpeg and ffprobe run in bubblewrap with `sideview/src/seccomp.rs`, on passed fds only.

## Sideview
`widgets/sideview.rs` starts `flurry-sideview-broker`, which runs the Servo web process in bubblewrap; treat that process as compromised. It gets the GPU (render nodes only), a short `/etc`, its own data dir, and only these ways out:
- `wlfilter.rs`: filtering Wayland proxy, an allowlist of globals. The panel's surface exists only between flurry's `show` and `hide` lines, so a hidden page gets no keyboard, clicks or clipboard.
- `net.rs`: its network namespace ends at the broker, which relays to public addresses more than two routers away only (so not the home's own). Exception: configured pages, by exact host name and port.
- `claude.rs` (fd 3): the assistant page (`sideview/claude/`). The broker rebuilds each message and runs `claude -p` in a second sandbox with its own config dir, no tools and Read denied (`@path` would attach files).
- stdout: `open <url>`, checked by flurry: public hosts (`addr.rs`) or a configured page's.

These files and `seccomp.rs` are std + libc only and the broker's own package (`sideview/broker/`), so the main crate tests them and a change builds in seconds. Only `main.rs` and `link.rs` are built with Servo, which takes long and CI can't do (own pin: `nixpkgs-servo`).

## Host requirements (not in the module; borealis sets them)
- `security.pam.services.flurry-auth = {}`, or unlocking fails. Fingerprint: `services.fprintd.enable`, over D-Bus, not PAM.
- udev rules making backlight and the mute LED (`hda::mute`, trigger `none`) writable; backlight falls back to logind.
- Combined audio output: a PipeWire null sink named `combined-bt-sink`.
- On PATH: xdg-open, mpv, gpu-screen-recorder, pass, systemd-run, busctl, claude; the wl-gammarelay service; whatever the settings name.

## Commands
- `nix develop`, then `cargo test`, `cargo clippy --all-targets -- -D warnings` (as CI).
- Visual: `tests/capture/run.sh <flurry-shell> <out-dir>` shoots every window but the sideview in a headless sway, never the live session; compare with `tests/capture/sbs.sh`.
- Package without Servo: `nix build .#checks.x86_64-linux.package`. `git add` new files first, or Nix doesn't see them.
