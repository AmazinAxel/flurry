# Settings

Everything is set in Nix under `programs.flurry.settings` and baked into the binary at build time. There are no runtime config files. Unset options take the defaults below.

```nix
programs.flurry.settings = {
  sideview.plan = "https://example.com";
  terminal.command = [ "foot" ];
  nightLight = { dark = 3000; light = 6500; };
};
```

## Apps

| Option | Default | Description |
| --- | --- | --- |
| `terminal` | `{ command = [ "xdg-terminal-exec" ]; }` | Opened by `nop flurry terminal`. `floating` is used when the workspace has other windows; `tiledWith` app_ids don't count. |
| `fileManager` | `[ "xdg-open" ]` | Opens a folder (path appended) |
| `imageViewer` | `[ "xdg-open" ]` | Opens an image (path appended) |
| `focusBlocked` | `[ "discord" ]` | Launcher names that only start after a focus break, for 5 minutes max |
| `tmuxHosts` | `[ ]` | ssh hosts whose tmux sessions the launcher lists |

## Look

| Option | Default | Description |
| --- | --- | --- |
| `wallpaperDir` | `"Wallpapers"` | Relative paths are under `$HOME` |
| `theme` | `false` | `{ dark, light, dir, signalUnits }`: `nop flurry theme` flips dark/light GTK themes and signals units |
| `nightLight` | `{ dark = 3500; light = 6500; }` | Kelvin per color scheme; `false` leaves it alone |
| `fonts` | Iosevka Nerd Font, Noto Emoji, DejaVu | Fallback fonts after the bundled Sora |

## Devices and media

| Option | Default | Description |
| --- | --- | --- |
| `bluetoothNames` | `{ }` | Advertised name → shown name |
| `soundNames` | `{ }` | Sink description → shown name |
| `playlists` | `[ ]` | mpd playlists in cycle order: `{ name, color }` |
| `mpdCrossfade` | `0` | Seconds set on first play; 0 leaves mpd alone |
| `wiredWifiOff` | `true` | Wi-Fi off when Ethernet or tethering gets a default route |
| `vpn` | `false` | `{ unit, interface }` for the network menu's VPN toggle |

## Privacy and notifications

| Option | Default | Description |
| --- | --- | --- |
| `clipboardExclude` | KeePassXC, 1Password, Bitwarden, Secrets | Apps whose copies the history never records |
| `notificationFilters` | `[ ]` | Drop notifications whose body starts with one of these |
| `passSyncCommand` | `[ "pass-sync" ]` | Run after saving a pass entry, if on `PATH` |
| `syncCommand` | `[ ]` | Action of the weekly "Sync system" reminder; empty disables it |

## Sideview

| Option | Default | Description |
| --- | --- | --- |
| `sideview` | `{ }` | Page name → URL. `assistant` is built in. See [Sideview](/docs/flurry/sideview) |
