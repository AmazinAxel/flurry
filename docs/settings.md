# Settings

Flurry is configured in Nix under `programs.flurry.settings`; there are no config files to edit. Changes apply on your next rebuild. Anything you leave unset uses the default below.

```nix
programs.flurry.settings = {
  sideview.plan = "https://example.com";
  terminal.command = [ "foot" ];
  nightLight = { dark = 3000; light = 6500; };
};
```

Commands are lists: the program, then its arguments.

## Apps

| Option | Default | Description |
| --- | --- | --- |
| `terminal` | `{ command = [ "xdg-terminal-exec" ]; }` | The terminal. See below. |
| `fileManager` | `[ "xdg-open" ]` | Opens a folder (the path is added at the end) |
| `imageViewer` | `[ "xdg-open" ]` | Opens an image (the path is added at the end) |
| `focusBlocked` | `[ "discord" ]` | Apps that only open during a [focus break](/docs/flurry/menus#focus-mode-mod-t), matched by part of their launcher name |
| `tmuxHosts` | `[ ]` | ssh hosts whose tmux sessions the launcher lists. Needs ssh to work without a password prompt |

`terminal` has three parts:

```nix
terminal = {
  command = [ "footclient" ];                       # the terminal
  floating = [ "footclient" "--app-id" "foot-float" ];  # used instead when the workspace already has other windows
  tiledWith = [ "foot" ];                           # windows that don't count as "other windows"
};
```

## Look

| Option | Default | Description |
| --- | --- | --- |
| `wallpaperDir` | `"Wallpapers"` | Where random wallpapers come from; relative to your home folder |
| `theme` | `false` | Dark/light switching, see below. `false` turns it off |
| `nightLight` | `{ dark = 3500; light = 6500; }` | Screen color temperature in Kelvin for each theme; `false` leaves it alone |
| `fonts` | Iosevka Nerd Font, Noto Emoji, DejaVu | Font packages used for characters Flurry's own font lacks. Setting it replaces the default list |

`theme` switches GTK themes and tells other apps (like the foot terminal) to follow:

```nix
theme = {
  dark = "Graphite-Dark";
  light = "Graphite-Light";
  dir = "${pkgs.graphite-gtk-theme}/share/themes";  # folder holding both themes
  signalUnits = [ "foot.service" ];                 # user services told to switch
};
```

## Devices and media

| Option | Default | Description |
| --- | --- | --- |
| `bluetoothNames` | `{ }` | Rename Bluetooth devices: advertised name → shown name |
| `soundNames` | `{ }` | Rename audio outputs: device name → shown name |
| `playlists` | `[ ]` | MPD playlists in cycle order, see below |
| `mpdCrossfade` | `0` | Crossfade seconds set when music first plays; `0` leaves MPD's setting alone |
| `wiredWifiOff` | `true` | Turn Wi-Fi off when Ethernet or USB tethering connects (it stays off after) |
| `vpn` | `false` | The Wi-Fi menu's VPN toggle, see below |

Each playlist is a folder in your music directory, with a color for the status menu's media card (`red`, `yellow`, `purple`, `blue1` to `blue4`):

```nix
playlists = [ { name = "chill"; color = "blue1"; } { name = "rock"; color = "red"; } ];
```

`vpn` names a system service that keeps the VPN up while it runs, and the network interface that exists while it's on. Your user must be allowed to start and stop the service. Borealis sets this for you with the [mesh](/docs/borealis/mesh).

```nix
vpn = { unit = "wg-exit.service"; interface = "wgx"; };
```

## Privacy and notifications

| Option | Default | Description |
| --- | --- | --- |
| `clipboardExclude` | KeePassXC, 1Password, Bitwarden, Secrets | Apps whose copies the clipboard history never records (sway app ID or X11 class) |
| `notificationFilters` | `[ ]` | Notifications whose text starts with one of these are dropped |
| `passSyncCommand` | `[ "pass-sync" ]` | Runs after you save a password, if installed |
| `syncCommand` | `[ ]` | What the weekly "Sync" reminder runs; empty turns the reminder off |

## Sideview

| Option | Default | Description |
| --- | --- | --- |
| `sideview` | `{ }` | Page name → URL. `assistant` is built in. See [Sideview](/docs/flurry/sideview) |
