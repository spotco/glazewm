# GlazeWM spotcobuild hotkeys for Omarchy

This folder contains a Hyprland Lua configuration that brings Omarchy's
Super-key bindings close to the GlazeWM `glazewm-spotcobuild` configuration.
The source GlazeWM bindings are in
[`resources/assets/sample-config.yaml`](../resources/assets/sample-config.yaml).

The overrides were exercised on Omarchy 4.5.0-3 with Hyprland 0.56.2. They use
Omarchy's Lua helpers and module loader, so they are intended for Omarchy rather
than a stock Hyprland installation.

## Files

- [`bindings.lua`](bindings.lua) replaces the Omarchy user binding override.
- [`glazewm_swap_all.lua`](glazewm_swap_all.lua) implements swapping all regular
  workspace windows, including the active window, with a selected workspace.

## Functionality inventory

`SUPER` means the Windows/Meta key (`lwin` in the GlazeWM configuration).
Bindings not listed as changed below are Omarchy defaults retained as-is.

| GlazeWM behavior | Omarchy binding and implementation |
| --- | --- |
| Directional focus | `SUPER + H/K` and the arrow keys focus left/up/right/down. H/K are added here; the arrow bindings remain Omarchy defaults. `SUPER + L` is intentionally kept as Omarchy's workspace layout toggle (tiled/scrolling/floating), since Windows intercepts `Win+L` for lock screen in GlazeWM. |
| Move a window | `SUPER + SHIFT + H/K/L` uses Hyprland's directional `movewindow`. `SUPER + SHIFT + arrows` keeps Omarchy's existing `swapwindow` behavior. |
| Toggle tiling direction | `SUPER + J` keeps Omarchy's per-node `togglesplit` behavior. It does not reproduce GlazeWM's global direction flag or status-bar indicator. |
| Fullscreen, maximize, float, close, minimize | `SUPER + F`, `SUPER + ALT + F`, `SUPER + T`, `SUPER + W`, and `SUPER + M` keep their Omarchy actions. |
| Cycle focus | `SUPER + SHIFT + SPACE` uses Hyprland `cyclenext`, the closest native action. It does not exactly cycle tiled, floating, then fullscreen windows. |
| Direct resize | `SUPER + -/=` changes width and `SUPER + SHIFT + -/=` changes height using Omarchy's existing 100 px steps. |
| Resize mode | `SUPER + R` enters a submap. H/Left and L/Right change width by 100 px; K/Up and J/Down change height by 100 px. Escape or Enter exits. |
| App launcher | `SUPER + SPACE` runs `omarchy-shell omarchy.dock apps`. |
| Workspaces | Omarchy keeps `SUPER + 1..9` to select, `SUPER + SHIFT + 1..9` to move and follow, `SUPER + TAB` / `SUPER + SHIFT + TAB` for next / previous active workspace, and `SUPER + CTRL + TAB` for the former workspace. `SUPER + ALT + SHIFT + 1..9` swaps all regular windows with that workspace. If the target is empty, this moves all windows there. `SUPER + .` / `SUPER + ,` selects the next / previous active workspace. |
| Move workspace to another monitor | `SUPER + ALT + arrows` calls Omarchy's move-workspace-to-monitor helper. |
| Pause/resume bindings | `SUPER + SHIFT + P` enters a submap where only the same chord resumes bindings. Hyprland tiling itself continues while paused. |
| WM controls | `SUPER + CTRL + SHIFT + F4` exits Hyprland; `SUPER + SHIFT + R` reloads the config; `SUPER + SHIFT + W` requests a renderer reload. |

Omarchy's non-conflicting defaults remain available, including terminal,
workspace 1–9 selection and move/follow, and workspace navigation with Tab.
The Caps Lock override `SUPER + SHIFT + CTRL + C` is also retained from the
tested machine and runs `wtype -k Caps_Lock`.

### Gaps and dropped defaults

- GlazeWM's opposite-axis move chords (`SUPER + SHIFT + CTRL + H/K/L` and
  arrows) are left unbound. The conflicting Omarchy move-to-monitor actions on
  the arrow variants are removed.
- Structural undo/redo (`SUPER + SHIFT + Z/Y`) is unavailable in Hyprland; the
  conflicting Omarchy action on `SUPER + SHIFT + Y` is removed.
- The conflicting Omarchy actions on `SUPER + K`,
  `SUPER + SHIFT + SPACE`, `SUPER + SPACE`, `SUPER + ,`,
  `SUPER + ALT + SHIFT + 1..0`, `SUPER + ALT + arrows`, `SUPER + SHIFT + P`,
  and `SUPER + SHIFT + W` are unbound before the GlazeWM-matching action is
  installed (where one exists). Workspace 10's silent-move binding is removed;
  swap-all is provided for 1–9 only. `SUPER + L` is intentionally preserved as
  Omarchy's workspace layout toggle (tiled/scrolling/floating).
- The resize step uses Omarchy's 100 px increment instead of GlazeWM's 5% size
  increment. The `SUPER + J` stand-in is per-node, not a global tiling
  direction toggle.

## Install

Back up any existing files, then copy both Lua files into Omarchy's Hyprland
configuration directory. For example, from the repository root:

```sh
mkdir -p ~/.config/hypr
stamp=$(date +%Y%m%d-%H%M%S)
for file in bindings.lua glazewm_swap_all.lua; do
  [ ! -e ~/.config/hypr/$file ] || cp ~/.config/hypr/$file ~/.config/hypr/$file.bak.$stamp
done
cp omarchy_hyprland/bindings.lua ~/.config/hypr/bindings.lua
cp omarchy_hyprland/glazewm_swap_all.lua ~/.config/hypr/glazewm_swap_all.lua
```

Omarchy loads the binding override through `require("hypr.bindings")` from its
existing `hyprland.lua`; keep that loader in place. The `wtype` utility must be
installed for the retained Caps Lock binding. If you do not use that override
or do not have `wtype`, remove the `SUPER + SHIFT + CTRL + C` binding from
`bindings.lua` before copying.

Reload and check for configuration errors:

```sh
hyprctl reload
hyprctl configerrors
```

No output from `hyprctl configerrors` indicates the config parsed without
reported errors. To remove these overrides, restore your backups or remove
`~/.config/hypr/bindings.lua` and `~/.config/hypr/glazewm_swap_all.lua`, then
reload Hyprland.
