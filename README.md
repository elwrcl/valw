# valw

valw is desktop helper for 3N' [nixos](https://nixos.org/) [niri](https://github.com/YaLTeR/niri) [noctalia](https://github.com/noctalia-dev/noctalia)

## installation

run first:

```sh
nix run git+https://git.userevolt.app/elars/valw -- doctor
```

use as package from the flake (`packages.<system>.default`), or with the
home-manager module:

```nix
# flake.nix
inputs.valw.url = "git+https://git.userevolt.app/elars/valw";

# a home-manager module
{ inputs, ... }:
{
  imports = [ inputs.valw.homeModules.default ];

  programs.valw = {
    enable = true;
    settings = {
      preview.timeout_secs = 3;
      sound.volume = 0.4;
      capture.window_shadow = true;
    };
  };
}
```
## binding on niri

```kdl
binds {
    Print           { spawn "valw" "screen"; }
    Mod+Shift+S     { spawn "valw" "region"; }
    Mod+Shift+W     { spawn "valw" "window"; }
    Mod+Shift+Z     { spawn "valw" "zoom"; }
    Mod+Shift+T     { spawn "valw" "toolbar"; }
    Alt+Z repeat=false   { spawn "valw" "gamebar" "toggle"; }
    Alt+F9 repeat=false  { spawn "valw" "gamebar" "record"; }
    Alt+F10 repeat=false { spawn "valw" "gamebar" "save"; }
}
```

## commands

| Command | What it does |
|---|---|
| `valw screen [--all]` | The focused output (or every output) |
| `valw region` | Drag a region; Shift locks an axis, Alt grows from the centre, Space moves it; Space before dragging switches to window mode |
| `valw window [--pick]` | Pick a window from cards over a liquid-paint background (Tab/arrows, Enter, Esc); `--pick` clicks it on screen instead |
| `valw zoom` | Freeze the screen and zoom: wheel, drag, `f` flashlight, `c` capture the view, `0` reset, Esc |
| `valw toolbar` | Pick a mode from a floating bar, with a timer and options; `--state`, `--set KEY=VALUE` and `--run [MODE]` drive it without the bar (the Noctalia plugin uses them) |
| `valw edit FILE` | The markup editor (clicking a preview opens it) |
| `valw wallpaper` | Pick a wallpaper from Noctalia's folder in a full-screen carousel; run it again to close. Arrows or wheel move, `Enter` sets it on all screens, `Shift+Enter` on this one |
| `valw backdrop` | Keep running: the liquid-paint background behind niri's overview (below) |
| `valw gamebar` | Keep running: the gamebar daemon (replay buffer, recording, overlay panel); see [gamebar](#gamebar). Clients: `toggle`, `record`, `save [SECONDS]`, `replay on\|off\|toggle`, `gamma on\|off\|toggle\|LEVEL`, `--state`, `--watch`, `--set KEY=VALUE` |
| `valw doctor` | What the compositor and system support |

Capture commands take `--clipboard-only`, `-o PATH` (`-` for stdout),
`--delay SECS`, `--cursor` and `--no-preview`.

## gamebar

A Game-Bar-style overlay whose first module records with
[gpu-screen-recorder](https://git.dec05eba.com/gpu-screen-recorder/about/)
(6.x; `valw doctor` checks that it is installed). Start the daemon once per
session (`spawn-at-startup "valw" "gamebar"` in niri); it needs the
compositor and exits with it (finishing a running recording first). The
commands above talk to it and fail with "valw gamebar is not running" when
it is off.

- **Keys:** `Alt+Z` opens/closes the panel, `Alt+F9` starts/stops a
  recording, `Alt+F10` saves the replay buffer at its configured length (30 s
  by default). The last two never open the panel. Bind them with
  `repeat=false` in niri (as above) so holding a key does not repeat them.
- **Replay and recording** can run together. While a recording runs, replay
  on/off, its length (10, 30, 60, 120, 300 s) and the audio toggles are
  locked. Changing the length or audio while replay runs restarts it, and
  the buffer so far is lost. Replay on/off, length, `MIC` and `GAME AUDIO` are remembered in
  `$XDG_STATE_HOME/valw/gamebar.toml` and replay restarts with the daemon.
- **Clips** land in `<clip_dir>/<Game>/<YYYY-MM-DD_HH-MM-SS>.mp4`, where
  `<Game>` is the focused window's title at save time (at start for a
  recording), falling back to its app id, then `Desktop`. gsr writes into
  `<clip_dir>/.tmp/` first, then valw moves the file.
- **Sounds:** a rising tone before a recording, a falling one after, a click
  when a clip is saved (they follow `[sound] enabled`).
- **The panel shows up in what is being recorded.** Capture is KMS of the
  focused output, so a clip saved from the panel, a recording stopped from it
  and a replay saved soon after closing it can contain the panel. Use
  `Alt+F9`/`Alt+F10` in-game.
- **Gamma boost:** the `DISPLAY` card (or `valw gamebar gamma
  on|off|toggle|1.0–2.0`) raises the gamma of the focused output to see into
  dark scenes; the other output is untouched. Turn it off when done; it is
  always off when the daemon starts, and if the daemon stops the compositor
  restores the normal gamma. The level (default 1.4) is remembered. Only one
  program can set gamma: with Noctalia's night light on, the card says
  `GAMMA BUSY — NIGHT LIGHT ON?`. Clips should keep normal brightness (gsr
  captures before the gamma ramp is applied).
- **Media:** the `MEDIA` card shows the playing track (any MPRIS player) with
  previous, play/pause, next and a clickable seek bar. Its cover is a mosaic
  of grey squares that light up under the pointer. Players are only asked
  while the panel is open. Covers on the web are fetched with `curl`. The
  mosaic comes from [Unit-3](https://github.com/samyns/Unit-3) (MIT,
  `assets/licenses/UNIT3-LICENSE.md`).
- **Noctalia:** with `programs.valw.noctalia.enable`, the plugin adds a
  `gamebar` bar widget (green while replay runs, red while recording; left
  click toggles the panel, right click saves) and a `replay` tile. Setup:
  disable Noctalia's own `noctalia/screen_recorder` plugin (two recorders
  would fight over the GPU) and add the `elars/valw:gamebar` widget to the
  bar.

```toml
[gamebar]
clip_dir = "~/Videos/valw"
fps = 60                # 1 to 240
codec = "h264"          # older GPUs may only encode h264
quality = "high"
replay_storage = "ram"
cursor = false
```

## wallpaper

`valw wallpaper` shows the images in Noctalia's `wallpaper.directory` (else
`~/Pictures`; no subfolders) and has Noctalia set the chosen one, so its
transition and theme update run as usual. Previews are made once and kept in
`$XDG_CACHE_HOME/valw/wallpapers`; new images take a moment the first time.
Bind it in niri with `repeat=false`.

## configuration

Every key is optional; these are the defaults.

```toml
[save]
directory = "~/Pictures/Screenshots"
filename = "Screenshot %Y-%m-%d at %H.%M.%S.png"
copy_to_clipboard = true

[capture]
show_cursor = false
window_shadow = false

[preview]
enabled = true
timeout_secs = 5

[zoom]
scroll_step = 1.15
flashlight_radius = 180

[editor]
backend = "builtin"   # or "satty","noctalia" choose which one is for you.

[theme]
style = "paint"   # or "nier": Noctalia-coloured NieR background

[sound]
enabled = true
volume = 0.9
combo_reset_secs = 5
```

The `[gamebar]` keys are under [gamebar](#gamebar) above.

logs are in `~/.local/state/valw/logs/`.
