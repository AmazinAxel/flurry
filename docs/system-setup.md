# System setup

A few things live outside the home-manager module and need NixOS config.

## Unlocking

```nix
security.pam.services.flurry-auth = {};
```

Required for the lock screen. Flurry reports a missing `/etc/pam.d/flurry-auth` on start. Fingerprint unlock works with `services.fprintd.enable`.

## Brightness and mute LED

Brightness is written straight to `/sys/class/backlight/*/brightness` when the user can (a udev chgrp/chmod rule), otherwise through logind. The mute LED (`/sys/class/leds/hda::mute`) follows the default output when writable by the same kind of rule, plus `ATTR{trigger}="none"`.

## Combined output

Shift+Enter in the output selector plays to several outputs at once. It needs a PipeWire null sink named `combined-bt-sink`, e.g. via `services.pipewire.extraConfig`. Without it a single output is picked.

## Runtime tools

These are found on `PATH`, not bundled: `xdg-open`, `gpu-screen-recorder`, `pass`, `systemd-run`, `claude` (for the assistant), the wl-gammarelay service (night light), plus whatever your settings' commands name.
