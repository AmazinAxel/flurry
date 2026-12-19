# Sideview

Sideview is a side panel that shows web pages, rendered by Servo in a separate, sandboxed process. It starts on first show.

## Pages

Add pages by name in [settings](/docs/flurry/settings):

```nix
programs.flurry.settings.sideview = {
  plan = "https://example.com/plan";
  notes = "https://example.com/notes";
};
```

Names use `A-Z a-z 0-9 _ -`. The `assistant` page is built in: a chat with Claude, rendered with Markdown and KaTeX, running `claude -p` in its own sandbox. It logs in read-only from `~/.config/flurry-sideview/claude-token` or `~/.claude/.credentials.json`.

## Sandbox

The browser runs under bubblewrap with seccomp: the Nix store, `/etc`, GPU, network and its own data directory, nothing else writable, no audio. Its Wayland connection goes through a filtering proxy that only allows a list of globals, so pages can't screenshot, read the clipboard in the background, inject input or change gamma. Links open through Flurry, outside the sandbox.
