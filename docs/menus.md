# Using Flurry

What each window is for and how to drive it. Keys in parentheses are the [Borealis defaults](/docs/borealis/keybinds); the full key reference is [Keybinds](/docs/flurry/keybinds).

Every window works the same way: it opens on the focused monitor, Esc closes it, Tab and the arrow keys (or H J K L) move focus, Enter activates. Rows in lists are numbered, so a digit (Ctrl + digit in search windows) picks a row without moving to it.

## Launcher (Mod + Space)

Type to search apps and tmux sessions. Sessions show as `tmux: name` for local ones and `host: name` for `tmuxHosts`; picking one attaches to it in a terminal. Enter opens the selected row (↑ ↓ or Ctrl + K J move), Ctrl + 1–9 opens that row.

While focus mode is on, apps in `focusBlocked` don't open directly: Shift + Enter starts a break for one (see [Focus mode](#focus-mode-mod-t)).

## Clipboard (Mod + V)

Everything copied in the last 24 hours, newest first: text, images and videos (with thumbnails) and files. It lives in RAM only, and copies from password managers (`clipboardExclude`) are never recorded.

- Type to search, Enter copies the selected entry back, Ctrl + 1–9 copies that row.
- Ctrl + C copies the second newest entry, the quick way to swap back to what you had before.
- On an image: Ctrl + E edits it in swappy, Ctrl + G opens it in the image viewer.
- On a video: Ctrl + M compresses it (Tab picks the target size, Enter starts); the result is copied as a file.
- Ctrl + N shows the file in the file manager.
- Ctrl + Shift + W wipes the whole history.

## Passwords (Mod + P)

Searches the pass store by entry name (from 2 characters). Enter copies the login pair: the password, and the user from a `login:`, `username:`, `user:` or `email:` second line (else the entry's last path part). Any other second line is never copied, since it may be a secret. When gpg-agent is locked, the pinentry dialog takes the window's place.

### Save a password (Ctrl + Mod + P)

Three fields: entry name, user, password. Enter moves to the next field and saves from the last. Tab in the password field generates a random 20-character password (and copies it; the field turns blue). Saving over an existing entry needs a second Enter (the name turns orange first). After saving, `passSyncCommand` runs if its program is installed.

## Status menu (Mod + Z)

The panel on the right: clock, battery, media card, volume and brightness, and the audio output list.

- Scroll over the media card to change the player's volume, anywhere else on the card for system volume.
- Output list: Enter (or its digit) plays through only that output. Shift + Enter (Shift + digit) adds or removes an output from the combined output, to play on two at once (needs [system setup](/docs/flurry/system-setup#combined-output); Borealis' [`bluetooth-audio`](/docs/borealis/bluetooth-audio) does it for you).
- Mod + X closes any menu.

### Calendar (Ctrl + Mod + C)

← → (H L) change month, Ctrl + ← → change year, T jumps back to today.

### Bluetooth (Ctrl + Mod + Z)

Known devices on top, in your order; nearby ones below while scanning.

- Enter or a digit connects or disconnects. Connecting audio switches output to it.
- R starts or stops a scan, Q turns the adapter on or off.
- Shift + ↑ ↓ (K J) reorders known devices.
- Backspace forgets the focused device; during a pairing confirmation it rejects the request.

### Wi-Fi (Ctrl + Mod + X)

- Enter or a digit joins a network; secured new ones open an inline password field (Esc closes it).
- R rescans, Q turns Wi-Fi on or off, V toggles the VPN (when `vpn` is set).
- Backspace forgets the focused known network.
- On a wired connection the menu just shows that (and the VPN when it's up); with `wiredWifiOff` Wi-Fi turns off once a cable has a route.

## Music

Flurry plays music through MPD, and controls any other player (Spotify, a browser) over MPRIS.

- The status menu's media card shows the MPD song, or the other player's track while MPD is paused. Its button plays or pauses.
- Mod + / plays or pauses MPD; Ctrl + Mod + . / , skip tracks.
- Mod + > / < switch to the next or previous playlist from the `playlists` setting, shuffled. The media card takes the playlist's color.
- Shift + volume keys change MPD's own volume.
- Ctrl + Mod + S, D and A play/pause, skip and go back in the other player.

## Power menu (Mod + Shift + S or the power key)

One key each: Q shut down, R restart, S suspend, H hibernate, L lock, D lock and turn the display off. Suspend and hibernate lock first.

## Lock screen

Type the password and press Enter, or touch the fingerprint reader (`services.fprintd`). Ctrl + S / H / Q suspend, hibernate or shut down from the lock screen; Ctrl + D turns the display off (any key wakes it); Ctrl + C clears the field. Pasting is disabled. Media, volume, brightness and dim keys still work while locked.

## Screenshot (Print) and color picker (Mod + Y)

The screen freezes. Drag to select a region, or click (or press Space) to take the whole monitor; Esc or another mouse button cancels. Screenshots go to the clipboard as PNG; open the clipboard (Mod + V) and press Ctrl + E to edit one in swappy, which saves to `~/Pictures/Screenshots`. The color picker copies the clicked pixel's color as `#rrggbb`.

## Recorder (Mod + Shift + R)

- Space starts recording the focused monitor; Mod + Shift + R again stops it. Recordings go to `~/Videos/Captures`.
- C saves the last 30 seconds from the always-on replay buffer to `~/Videos/Clips`.
- R toggles the microphone.

Needs gpu-screen-recorder on PATH.

## Notifications

Cards stack in the corner, oldest first.

| Keys | Action |
| --- | --- |
| Mod + C | Close the oldest |
| Mod + M | Its first action (Ctrl + Mod + M second, Shift + Mod + M third) |

Streaming mode and focus mode hold back other apps' notifications (Flurry's own and critical ones still show); held ones appear when the mode ends. `notificationFilters` drops or rewrites notifications by app or text.

Flurry's own cards: battery at 20, 10 and 3% (suspends 10 s after 3% unless plugged in), a weekly **Sync** reminder (runs `syncCommand`), and a **Cleanup** reminder when Downloads grows past 100 MB (its button opens Downloads in the file manager). Each reminder comes back at most once a day.

## Sideview (Ctrl + Mod + Q / W / E)

A web panel docked at the side, one page per setting name; the built-in `assistant` page chats with Claude. Ctrl + Mod + Tab hides it or reopens the last page, Mod + A moves keyboard focus in and out, Mod + G toggles its width, Ctrl + Mod + R closes it. Inside: Ctrl + R reloads, Ctrl + V pastes. See [Sideview](/docs/flurry/sideview).

## Focus mode (Mod + T)

Type what you're working on and press Enter: it shows at the top of the screen, the screen turns grayscale (with sway's Vulkan renderer), notifications are held, and `focusBlocked` apps won't open from the launcher. Shift + Enter on a blocked app starts a break: a 10 s wait, then the app runs for 5 minutes and closes after a 15 s warning. Mod + Esc cancels a break; Mod + T again ends focus mode.

## Toggles

| Keys | Does |
| --- | --- |
| Mod + B | Dark/light theme: GTK apps, the terminal and night light follow |
| Mod + O | Dim the screen to 40% |
| Mod + I | Random wallpaper from `wallpaperDir` |
| Mod + S | Streaming mode: holds notifications, hides clipboard thumbnails and the Wi-Fi network list (a crossed-out bell shows in the status menu) |

## Pinentry

gpg-agent's passphrase prompt is a Flurry dialog over a dimmed screen. Enter submits, Esc cancels; confirm prompts take Enter alone. Without a running shell the request is cancelled.

## Text fields

Every field supports Ctrl + A (select all), Ctrl + C / X / V (copy, cut, paste; no copying out of password fields), Ctrl + Backspace / Delete (word), Home / End, and Shift + arrows to select.

## On-screen indicators

Volume and brightness changes show a small level bar; switching workspaces flashes the workspace row (including the scratchpad count).
