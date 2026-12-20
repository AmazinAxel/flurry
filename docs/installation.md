# Installation

Borealis desktops come with Flurry set up; skip to [Using Flurry](/docs/flurry/menus).

On another sway setup, add Flurry's home-manager module:

```nix
inputs.flurry.url = "github:AmazinAxel/flurry";

home-manager.users.me = {
  imports = [ flurry.homeManagerModules.default ];
  programs.flurry.enable = true;
};
```

Flurry starts with your sway session and restarts on its own if it ever stops. It has no command line tool: you bind sway keys to Flurry commands (`bindsym Mod4+space nop flurry toggle launcher`). See [Keybinds](/docs/flurry/keybinds) for the list.

Then do the [system setup](/docs/flurry/system-setup) and look through the [settings](/docs/flurry/settings).
