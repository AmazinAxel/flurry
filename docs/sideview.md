# Sideview

Sideview is a web panel docked at the side of the screen. Each page has a name and a key; it starts the first time you open it.

## Pages

Add pages by name in [settings](/docs/flurry/settings):

```nix
programs.flurry.settings.sideview = {
  plan = "https://example.com/plan";
  notes = "https://example.com/notes";
};
```

Names may use letters, digits, `_` and `-`. Show a page with `nop flurry sideview <name>`; Borealis binds `plan` (**Ctrl + Mod + Q**), `assistant` (**Ctrl + Mod + W**) and `custom` (**Ctrl + Mod + E**).

| Keys (Borealis) | Action |
| --- | --- |
| Ctrl + Mod + Tab | Hide, or reopen the last page |
| Mod + A | Move keyboard focus in or out |
| Mod + G | Toggle width |
| Ctrl + Mod + R | Close |
| Ctrl + R (inside) | Reload the page |
| Ctrl + V (inside) | Paste |

Links open in your normal browser.

## Assistant

The built-in `assistant` page is a chat with Claude, with Markdown and math rendering. It uses your Claude Code login (`~/.claude/.credentials.json`), or a token saved in `~/.config/flurry-sideview/claude-token`. Claude Code must be installed.

## Privacy

Pages run in a locked-down sandbox: they can reach the network but not your files, and can't take screenshots, read your clipboard in the background, type into other windows or play audio.
