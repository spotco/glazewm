-- Swap every regular workspace window with the selected per-monitor slot.
-- This mirrors o.workspaces.move_window's workspace_id resolution while
-- preserving the active window and keeping both moves silent.

local M = {}

local function regular_workspace(workspace)
  return workspace and not workspace.special and workspace.id > 0
end

local function windows_on_workspace(workspace_id)
  local windows = {}
  for _, window in ipairs(hl.get_windows({ workspace = tostring(workspace_id) })) do
    local workspace = window.workspace
    if regular_workspace(workspace) and workspace.id == workspace_id then
      table.insert(windows, window)
    end
  end
  return windows
end

function M.swap_all(slot)
  local monitor = hl.get_active_monitor()
  local current = hl.get_active_workspace()
  if not monitor or not regular_workspace(current) then
    return
  end

  local target_id = o.workspaces.workspace_id(monitor, slot)
  if not target_id or target_id <= 0 or target_id == current.id then
    return
  end

  local target = hl.get_workspace(target_id)
  if target and target.special then
    return
  end

  -- Snapshot both sets before dispatching any moves.
  local current_windows = windows_on_workspace(current.id)
  local target_windows = windows_on_workspace(target_id)
  local focused = hl.get_active_window()
  local focused_address = nil
  if focused and focused.workspace and focused.workspace.id == current.id and not focused.workspace.special then
    focused_address = focused.address
  end

  for _, window in ipairs(current_windows) do
    hl.dispatch(hl.dsp.window.move({
      workspace = tostring(target_id),
      follow = false,
      window = "address:" .. window.address,
    }))
  end

  for _, window in ipairs(target_windows) do
    hl.dispatch(hl.dsp.window.move({
      workspace = tostring(current.id),
      follow = false,
      window = "address:" .. window.address,
    }))
  end

  hl.dispatch(hl.dsp.focus({ workspace = tostring(target_id) }))
  if focused_address and hl.get_window("address:" .. focused_address) then
    hl.dispatch(hl.dsp.focus({ window = "address:" .. focused_address }))
  end
end

return M.swap_all
