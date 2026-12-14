-- GlazeWM spotcobuild hotkey overrides for Omarchy.
-- See README.md for the mapping and known Hyprland differences.

-- Preserve the user's existing Caps Lock override.
o.bind("SUPER + SHIFT + CTRL + C", "Caps Lock", "wtype -k Caps_Lock")

local swap_all = require("hypr.glazewm_swap_all")

-- Focus
-- Note: SUPER + L is intentionally kept as Omarchy's default workspace layout
-- toggle (tiled/scrolling/floating). On Windows, Win+L is intercepted for lock
-- screen so GlazeWM's lwin+l focus-right binding is never usable there.
hl.unbind("SUPER + H")
hl.unbind("SUPER + K")
o.bind("SUPER + H", "Focus left", hl.dsp.focus({ direction = "l" }))
o.bind("SUPER + K", "Focus up", hl.dsp.focus({ direction = "u" }))

-- Move window [HYPR-NATIVE]
for _, direction in ipairs({
  { key = "H", direction = "l", description = "Move window left" },
  { key = "K", direction = "u", description = "Move window up" },
  { key = "L", direction = "r", description = "Move window right" },
}) do
  local chord = "SUPER + SHIFT + " .. direction.key
  hl.unbind(chord)
  o.bind(chord, direction.description, hl.dsp.window.move({ direction = direction.direction }))
end

-- Opposite-axis moves are intentionally unbound.
for _, key in ipairs({ "LEFT", "UP", "RIGHT", "DOWN", "H", "K", "L" }) do
  hl.unbind("SUPER + SHIFT + CTRL + " .. key)
end

-- Layout / window state
hl.unbind("SUPER + SHIFT + Z")
hl.unbind("SUPER + SHIFT + Y")
hl.unbind("SUPER + SHIFT + SPACE")
o.bind("SUPER + SHIFT + SPACE", "Cycle window focus", hl.dsp.window.cycle_next())

-- Resize
hl.define_submap("resize", "", function()
  local resize = function(x, y)
    return hl.dsp.window.resize({ x = x, y = y, relative = true })
  end

  hl.bind("H", resize(-100, 0), { description = "Resize width smaller" })
  hl.bind("LEFT", resize(-100, 0), { description = "Resize width smaller" })
  hl.bind("L", resize(100, 0), { description = "Resize width larger" })
  hl.bind("RIGHT", resize(100, 0), { description = "Resize width larger" })
  hl.bind("K", resize(0, -100), { description = "Resize height smaller" })
  hl.bind("UP", resize(0, -100), { description = "Resize height smaller" })
  hl.bind("J", resize(0, 100), { description = "Resize height larger" })
  hl.bind("DOWN", resize(0, 100), { description = "Resize height larger" })
  hl.bind("ESCAPE", hl.dsp.submap(""), { description = "Exit resize mode" })
  hl.bind("RETURN", hl.dsp.submap(""), { description = "Exit resize mode" })
end)

hl.unbind("SUPER + R")
o.bind("SUPER + R", "Enter resize mode", hl.dsp.submap("resize"))

-- Launchers
hl.unbind("SUPER + SPACE")
o.bind("SUPER + SPACE", "Apps", "omarchy-shell omarchy.dock apps")

-- Workspaces
for slot = 1, 10 do
  local chord = "SUPER + SHIFT + ALT + code:" .. tostring(slot + 9)
  hl.unbind(chord)
  if slot <= 9 then
    o.bind(chord, "Swap all windows with workspace " .. slot, function()
      swap_all(slot)
    end)
  end
end

hl.unbind("SUPER + period")
o.bind("SUPER + period", "Next active workspace", hl.dsp.focus({ workspace = "m+1" }))
hl.unbind("SUPER + comma")
o.bind("SUPER + comma", "Previous active workspace", hl.dsp.focus({ workspace = "m-1" }))

for _, direction in ipairs({
  { key = "LEFT", direction = "l", label = "left" },
  { key = "RIGHT", direction = "r", label = "right" },
  { key = "UP", direction = "u", label = "up" },
  { key = "DOWN", direction = "d", label = "down" },
}) do
  local chord = "SUPER + ALT + " .. direction.key
  hl.unbind(chord)
  o.bind(chord, "Move workspace to " .. direction.label .. " monitor", o.workspaces.move_to_monitor(direction.direction))
end

-- WM control
hl.unbind("SUPER + SHIFT + P")
hl.define_submap("paused", "", function()
  hl.bind("SUPER + SHIFT + P", hl.dsp.submap(""), { description = "Resume hotkeys" })
end)

o.bind("SUPER + SHIFT + P", "Pause hotkeys", hl.dsp.submap("paused"))

hl.unbind("SUPER + CTRL + SHIFT + F4")
o.bind("SUPER + CTRL + SHIFT + F4", "Exit Hyprland", hl.dsp.exit())

hl.unbind("SUPER + SHIFT + R")
o.bind("SUPER + SHIFT + R", "Reload Hyprland config", "hyprctl reload")

hl.unbind("SUPER + SHIFT + W")
o.bind("SUPER + SHIFT + W", "Reload Hyprland renderer", hl.dsp.force_renderer_reload())
