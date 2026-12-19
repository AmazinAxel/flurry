# Installation

Flurry ships as a home-manager module. Borealis desktops enable it already; on another sway setup, add the flake:

```nix
inputs.flurry.url = "github:AmazinAxel/flurry";

home-manager.users.me = {
  imports = [ flurry.homeManagerModules.default ];
  programs.flurry.enable = true;
};
```

This installs `flurry-shell` as a systemd user service (`Restart=always`). There is no CLI: sway keybinds send `nop flurry <command>`, which the shell receives over sway IPC. See [Keybinds](/docs/flurry/keybinds).

Next, do the [system setup](/docs/flurry/system-setup) and look through the [settings](/docs/flurry/settings).
