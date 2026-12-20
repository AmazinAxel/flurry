# System setup

Borealis does all of this already. On another NixOS setup, a few things go in your system config.

## Unlocking

```nix
security.pam.services.flurry-auth = {};
```

Required for the lock screen to accept your password. For fingerprint unlock, also set `services.fprintd.enable = true;`.

## Brightness and mute LED

Brightness works out of the box. To make it a little faster, and to have the mute key's LED follow the mute state, give your user write access with udev rules:

```nix
services.udev.extraRules = ''
  ACTION=="add", SUBSYSTEM=="backlight", RUN+="${pkgs.coreutils}/bin/chgrp video /sys/class/backlight/%k/brightness", RUN+="${pkgs.coreutils}/bin/chmod g+w /sys/class/backlight/%k/brightness"
  ACTION=="add", SUBSYSTEM=="leds", KERNEL=="hda::mute", ATTR{trigger}="none", RUN+="${pkgs.coreutils}/bin/chgrp audio /sys/class/leds/%k/brightness", RUN+="${pkgs.coreutils}/bin/chmod g+w /sys/class/leds/%k/brightness"
'';
users.users.me.extraGroups = [ "video" "audio" ];
```

## Combined output

Playing to two outputs at once (Shift + Enter in the status menu's output list) needs a PipeWire output named `combined-bt-sink`:

```nix
services.pipewire.extraConfig.pipewire."99-combine-bt" = {
  "context.objects" = [{
    factory = "adapter";
    args = {
      "factory.name" = "support.null-audio-sink";
      "node.name" = "combined-bt-sink";
      "node.description" = "Combined";
      "media.class" = "Audio/Sink";
      "audio.position" = [ "FL" "FR" ];
      "monitor.channel-volumes" = true;
    };
  }];
};
```

## Other programs

Flurry uses these if installed:

| Program | For |
| --- | --- |
| `gpu-screen-recorder` | the recorder |
| `pass` | passwords |
| `claude` | the sideview assistant |
| `wl-gammarelay-rs` (running) | night light and dimming |
| `swappy` | editing screenshots |
| `xdg-open` | the default file manager and image viewer |

Plus whatever programs your [settings](/docs/flurry/settings) name.
