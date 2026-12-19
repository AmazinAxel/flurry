# Keybinds

Flurry has no global keybinds of its own. Sway sends commands as `nop flurry <cmd> [arg]`, and each window handles its own keys while open. [Borealis](/docs/borealis/keybinds) sets default bindings.

## Commands

Bind these in sway, e.g. `bindsym Mod4+space nop flurry toggle launcher`.

| Command | Action |
| --- | --- |
| `toggle <window>` | Toggle a window: `launcher`, `clipboard`, `pass`, `passSave`, `powermenu`, `recordMenu` |
| `toggleStatus` / `toggleCalendar` / `toggleBluetooth` / `toggleWifi` | Toggle a menu |
| `closeMenu` | Close the open menu |
| `terminal [arg]` | Open the terminal |
| `workspace + \| - \| move+ \| move-` | Next/previous workspace (1–9), or move the window there |
| `volume up \| down \| mute` | System volume |
| `brightness up \| down` | Brightness |
| `media next \| prev \| toggle \| nextPlaylist \| prevPlaylist \| volUp \| volDown` | MPD |
| `mpris toggle \| next \| prev` | MPRIS player |
| `screenshot` | Screenshot |
| `colorPicker` | Color picker |
| `record` | Recorder menu, or stop recording |
| `lock` | Lock the screen |
| `hideNotif` | Close the oldest notification |
| `invokeOldestNotif [n]` | Run action `n` (0-based) of the oldest notification |
| `sideview <page>` | Show a sideview page |
| `toggleSideview` / `hideSideview` / `closeSideview` | Hide or reopen / hide / destroy sideview |
| `toggleSideviewFocus` / `toggleSideviewSize` | Sideview focus / size |
| `randomWallpaper` | Random wallpaper |
| `theme` | Toggle dark/light |
| `dim` | Toggle dim |
| `toggleStreamingMode` | Toggle streaming mode |
| `toggleFocus` / `cancelBreak` | Focus mode / cancel break |

While locked, only `lock`, `media`, `mpris`, `brightness`, `volume` and `dim` work.

## Every window

| Keys | Action |
| --- | --- |
| Esc | Close |
| Tab / Shift + Tab | Next/previous field |
| ←↓↑→ / H J K L | Move focus (wraps) |
| Enter | Activate |

## Launcher and passwords

| Keys | Action |
| --- | --- |
| Type | Search |
| ↑ ↓ / Ctrl + K J | Move selection |
| Enter | Open / copy login |
| Ctrl + 1–9 | Open that row |
| Shift + Enter, Ctrl + Shift + 1–9 | Launcher: open a focus-blocked app by starting a break |

## Clipboard

| Keys | Action |
| --- | --- |
| Type | Search |
| ↑ ↓ / Ctrl + K J | Move selection |
| Enter | Copy selected |
| Ctrl + 1–9 | Copy that row |
| Ctrl + C | Copy the 2nd most recent entry |
| Ctrl + E | Edit image (swappy) |
| Ctrl + G | Open in image viewer |
| Ctrl + M | Compress video (Tab / Shift + Tab picks size, Enter starts) |
| Ctrl + N | Show in file manager |
| Ctrl + Shift + W | Wipe history |

## Status menus

| Keys | Action |
| --- | --- |
| 1–9 | Activate that row |
| Enter | Status: use only this audio output |
| Shift + Enter, Shift + 1–9 | Status: add/remove output from the combined output |
| Q | Bluetooth / Wi-Fi: power on/off |
| R | Bluetooth: scan or stop. Wi-Fi: rescan |
| V | Wi-Fi: toggle VPN |
| Backspace | Forget the focused device or network |
| Shift + ↑ ↓ / K J | Bluetooth: reorder known devices |
| ← → / H L | Calendar: previous/next month (Ctrl: year) |
| T | Calendar: today |

## Power menu

| Key | Action |
| --- | --- |
| Q | Shut down |
| R | Restart |
| S | Lock and suspend |
| H | Lock and hibernate |
| L | Lock |
| D | Lock and turn the display off |

## Recorder

| Key | Action |
| --- | --- |
| Space | Start recording |
| C | Save the last 30 s clip |
| R | Toggle microphone |

## Screenshot and color picker

| Input | Action |
| --- | --- |
| Drag | Capture a region |
| Click / Space | Capture the whole monitor |
| Esc / other mouse button | Cancel |

## Lock screen

| Keys | Action |
| --- | --- |
| Enter | Unlock |
| Ctrl + S | Suspend |
| Ctrl + H | Hibernate |
| Ctrl + Q | Shut down |
| Ctrl + D | Display off (any key wakes) |
| Ctrl + C | Clear input |

## Sideview

| Keys | Action |
| --- | --- |
| Ctrl + R | Reload the page |
| Ctrl + V | Paste |
