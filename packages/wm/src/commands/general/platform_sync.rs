use anyhow::Context;
#[cfg(target_os = "windows")]
use wm_common::WindowEffectConfig;
use wm_common::{
  CursorJumpTrigger, DisplayState, HideCorner, HideMethod, UniqueExt,
  WindowState, WmEvent,
};
#[cfg(target_os = "windows")]
use wm_platform::sample_z_order_ranks;
#[cfg(target_os = "windows")]
use wm_platform::SWP_NOZORDER;
#[cfg(target_os = "windows")]
use wm_platform::{CornerStyle, OpacityValue};
#[cfg(target_os = "windows")]
use wm_platform::{NativeWindowWindowsExt, WindowId};
use wm_platform::{Rect, WindowZOrder};

use super::verbose_z_order_enabled;
#[cfg(target_os = "windows")]
use crate::normal_window_stack::{StackAtomId, StackOperation};
use crate::{
  models::{Container, WindowContainer, Workspace},
  traits::{CommonGetters, PositionGetters, WindowGetters},
  user_config::UserConfig,
  wm_state::WmState,
};

pub fn platform_sync(
  state: &mut WmState,
  config: &UserConfig,
) -> anyhow::Result<()> {
  let suspend_z_order = state.ignored_foreground_suspends_z_order();
  let focused_container = state
    .native_focus_target()
    .context("No focused container.")?;

  if state.pending_sync.needs_focus_update() && !suspend_z_order {
    sync_focus(&focused_container, state)?;
  }

  if !state.pending_sync.containers_to_redraw().is_empty()
    || !state.pending_sync.workspaces_to_reorder().is_empty()
    || state.pending_sync.needs_focus_update()
    || state.pending_sync.has_stack_activations()
  {
    redraw_containers(&focused_container, state, config, suspend_z_order)?;
  }

  if state.pending_sync.needs_cursor_jump()
    && config.value.general.cursor_jump.enabled
    && !suspend_z_order
  {
    jump_cursor(focused_container.clone(), state, config)?;
  }

  if state.pending_sync.needs_focused_effect_update()
    || state.pending_sync.needs_all_effects_update()
  {
    // Keep reference to the previous window that had focus effects
    // applied.
    let prev_effects_window = state.prev_effects_window.clone();

    if let Ok(window) = focused_container.as_window_container() {
      apply_window_effects(&window, true, config);
      state.prev_effects_window = Some(window.clone());
    } else {
      state.prev_effects_window = None;
    }

    // Get windows that should have the unfocused border applied to them.
    // For the sake of performance, we only update the border of the
    // previously focused window. If the `reset_window_effects` flag is
    // passed, the unfocused border is applied to all unfocused windows.
    let unfocused_windows =
      if state.pending_sync.needs_all_effects_update() {
        state.windows()
      } else {
        prev_effects_window.into_iter().collect()
      }
      .into_iter()
      .filter(|window| window.id() != focused_container.id());

    for window in unfocused_windows {
      apply_window_effects(&window, false, config);
    }
  }

  // Stamp hides after every native focus, cloak, and effect write in
  // this sync. Foreground events those writes already queued carry an
  // earlier `dwEventTime`.
  #[cfg(target_os = "windows")]
  state.finish_hide_echo(wm_platform::foreground_event_tick());

  #[cfg(target_os = "windows")]
  sync_fullscreen_focus_policy(state);

  state.pending_sync.clear();

  Ok(())
}

fn sync_focus(
  focused_container: &Container,
  state: &mut WmState,
) -> anyhow::Result<()> {
  let native_window = focused_container.as_window_container().ok();

  // Sets focus to the appropriate target:
  // - If the container is a window, focuses that window.
  // - If the container is a workspace, "resets" focus by focusing the
  //   desktop window.
  //
  // In either case, a `PlatformEvent::WindowFocused` event is subsequently
  // triggered.
  let result = if let Some(window) = native_window {
    if verbose_z_order_enabled() {
      tracing::info!("Setting focus to window: {window}");
      #[cfg(target_os = "windows")]
      crate::commands::general::layout_debug_log(format!(
        "verbose z-order SetForegroundWindow hwnd={:?}",
        window.native().id(),
      ));
    } else {
      tracing::debug!("Setting focus to window: {window}");
    }
    #[cfg(target_os = "windows")]
    state.note_native_foreground(window.native().id());
    window.native().focus()
  } else {
    if verbose_z_order_enabled() {
      tracing::info!("Setting focus to the desktop window.");
    } else {
      tracing::debug!("Setting focus to the desktop window.");
    }
    #[cfg(target_os = "windows")]
    state.clear_native_foreground();
    state.dispatcher.reset_focus()
  };

  if let Err(err) = result {
    tracing::warn!("Failed to set focus: {}", err);
  }

  state.emit_event(WmEvent::FocusChanged {
    focused_container: focused_container.to_dto()?,
  });

  Ok(())
}

/// Finds windows that should be brought to the top of their workspace's
/// z-order.
///
/// Windows are brought to front if they match the focused window's state
/// (floating/tiling) and any of these conditions are met:
///  * Focus has changed to a different window.
///  * Focused window's state has changed (e.g. tiling -> floating).
///  * Focused window has moved to a different workspace.
fn windows_to_bring_to_front(
  focused_container: &Container,
  state: &WmState,
) -> anyhow::Result<Vec<WindowContainer>> {
  let focused_workspace =
    focused_container.workspace().context("No workspace.")?;

  // Add focused workspace if there's been a focus change.
  let workspaces_to_reorder = state
    .pending_sync
    .workspaces_to_reorder()
    .iter()
    .filter(|workspace| workspace.is_displayed())
    .chain(
      state
        .pending_sync
        .needs_focus_update()
        .then_some(&focused_workspace),
    )
    .unique_by(|workspace| workspace.id());

  // Bring forward windows that match the focused state. Only do this for
  // tiling/floating windows.
  let windows_to_bring_to_front = workspaces_to_reorder
    .flat_map(|workspace| {
      let focused_descendant = workspace
        .descendant_focus_order()
        .next()
        .and_then(|container| container.as_window_container().ok());

      match focused_descendant {
        Some(focused_descendant)
          if state
            .pending_sync
            .focused_window_to_bring_to_front(workspace)
            .is_some_and(|window_id| {
              window_id == focused_descendant.id()
                && matches!(
                  focused_descendant.state(),
                  WindowState::Floating(config) if !config.shown_on_top
                )
            }) =>
        {
          // A native focus event for a normal floating window should only
          // promote the selected window. The workspace-wide state policy
          // is intentionally bypassed for this case.
          workspace
            .descendants()
            .filter_map(|descendant| descendant.as_window_container().ok())
            .filter(|window| window.id() == focused_descendant.id())
            .collect()
        }
        Some(focused_descendant) => workspace
          .descendants()
          .filter_map(|descendant| descendant.as_window_container().ok())
          .filter(|window| {
            let is_floating_or_tiling = matches!(
              window.state(),
              WindowState::Floating(_) | WindowState::Tiling
            );

            is_floating_or_tiling
              && window.state().is_same_state(&focused_descendant.state())
          })
          .collect(),
        None => vec![],
      }
    })
    .filter(|window| !state.is_show_desktop_minimized(window.id()))
    .collect::<Vec<_>>();

  Ok(windows_to_bring_to_front)
}

#[allow(clippy::too_many_lines)]
fn redraw_containers(
  focused_container: &Container,
  state: &mut WmState,
  config: &UserConfig,
  preserve_z_order: bool,
) -> anyhow::Result<()> {
  let windows_to_redraw = state.windows_to_redraw();
  let windows_to_bring_to_front =
    windows_to_bring_to_front(focused_container, state)?;

  let windows_to_update = {
    let mut windows = windows_to_redraw
      .iter()
      .chain(&windows_to_bring_to_front)
      .unique_by(|window| window.id())
      .collect::<Vec<_>>();

    let descendant_focus_order = state
      .root_container
      .descendant_focus_order()
      .collect::<Vec<_>>();

    // Sort the windows to update by their focus order. The most recently
    // focused window will be updated first.
    // TODO: To reduce flicker, redraw windows that will be shown first,
    // then redraw the ones to be hidden last.
    windows.sort_by_key(|window| {
      descendant_focus_order
        .iter()
        .position(|order| order.id() == window.id())
    });

    windows
  };

  // Get monitors by their optimal hide corner.
  let monitors_by_hide_corner = state.monitors_by_hide_corner();

  for window in windows_to_update.iter().rev() {
    let should_bring_to_front = windows_to_bring_to_front.contains(window);

    let workspace =
      window.workspace().context("Window has no workspace.")?;

    let monitor = window.monitor().context("No monitor.")?;
    let hide_corner = monitors_by_hide_corner
      .iter()
      .find(|(m, _)| m.id() == monitor.id())
      .map(|(_, hide_corner)| hide_corner)
      .context("Monitor not found in hide corner map.")?;

    // Whether the window should be shown above all other windows.
    let z_order = match window.state() {
      WindowState::Floating(config) if config.shown_on_top => {
        WindowZOrder::TopMost
      }
      WindowState::Fullscreen(config) if config.shown_on_top => {
        // Topmost only while this fullscreen window is the native
        // foreground. An unfocused redraw must not pass
        // `HWND_NOTOPMOST`: that both clears `WS_EX_TOPMOST` and raises
        // the window to the top of the normal band. Demotion is owned
        // by `sync_fullscreen_focus_policy`.
        #[cfg(target_os = "windows")]
        {
          if fullscreen_is_native_foreground(
            window,
            state.observed_native_foreground_id(),
          ) {
            WindowZOrder::TopMost
          } else {
            WindowZOrder::Normal
          }
        }
        #[cfg(not(target_os = "windows"))]
        {
          let _ = (config, window);
          WindowZOrder::TopMost
        }
      }
      _ if should_bring_to_front => {
        let focused_descendant = workspace
          .descendant_focus_order()
          .next()
          .and_then(|container| container.as_window_container().ok());

        if let Some(focused_descendant) = focused_descendant {
          if window.id() == focused_descendant.id() {
            WindowZOrder::Normal
          } else {
            WindowZOrder::AfterWindow(focused_descendant.native().id())
          }
        } else {
          WindowZOrder::Normal
        }
      }
      _ => WindowZOrder::Normal,
    };

    // Skip updating the window's position if it only required a z-order
    // change.
    if !windows_to_redraw.contains(window) {
      continue;
    }

    // Transition display state depending on whether window will be
    // shown or hidden. A shown window whose workspace was just
    // deactivated is the one whose cloak can emit a foreground echo.
    #[cfg(target_os = "windows")]
    let native_id = window.native().id();
    let previous_display_state = window.display_state();
    let workspace_is_displayed = workspace.is_displayed();
    #[cfg(target_os = "windows")]
    let entered_hiding = matches!(
      (&previous_display_state, workspace_is_displayed),
      (DisplayState::Shown | DisplayState::Showing, false)
    );
    let next_display_state =
      match (previous_display_state.clone(), workspace_is_displayed) {
        (DisplayState::Hidden | DisplayState::Hiding, true) => {
          DisplayState::Showing
        }
        (DisplayState::Shown | DisplayState::Showing, false) => {
          DisplayState::Hiding
        }
        _ => previous_display_state,
      };
    #[cfg(target_os = "windows")]
    if entered_hiding {
      state.note_hide_echo_window(native_id);
    }
    window.set_display_state(next_display_state);

    let is_visible = matches!(
      window.display_state(),
      DisplayState::Showing | DisplayState::Shown
    );

    let is_show_desktop_minimized =
      state.is_show_desktop_minimized(window.id());

    // `SetWindowPos` failure (maximized fullscreen) returns before
    // `set_cloaked`. Remember that so the caller can cloak before any
    // taskbar `DeleteTab`.
    let repositioned = reposition_window(
      window,
      *hide_corner,
      &z_order,
      is_visible,
      is_show_desktop_minimized,
      preserve_z_order,
      config,
    );
    if let Err(err) = &repositioned {
      tracing::warn!("Failed to set window position: {}", err);
    }

    // Shell fullscreen marking follows native focus in
    // `sync_fullscreen_focus_policy`. A redraw must not re-mark an
    // unfocused fullscreen window.

    // Skip setting taskbar visibility if the window is hidden (has no
    // effect). Since cloaked windows are normally always visible in the
    // taskbar, we only need to set visibility if `show_all_in_taskbar` is
    // `false`.
    //
    // A failed reposition returns before `set_cloaked`. Cloak here before
    // any taskbar change. Hiding must not `DeleteTab` unless that cloak
    // has begun, or the window stays `Hiding` and drops out of Alt-Tab.
    #[cfg(target_os = "windows")]
    {
      let hide_with_cloak =
        config.value.general.hide_method == HideMethod::Cloak;
      let window_identity_is_current =
        window.native().identity_is_current();
      let mut cloak_begun = hide_with_cloak
        && repositioned.is_ok()
        && window_identity_is_current;
      if hide_with_cloak
        && repositioned.is_err()
        && window_identity_is_current
      {
        match window.native().set_cloaked(!is_visible) {
          Ok(()) => cloak_begun = true,
          Err(err) => {
            tracing::warn!(
              "Failed to cloak window after reposition: {}",
              err
            );
          }
        }
      }

      if hide_with_cloak
        && !config.value.general.show_all_in_taskbar
        && window_identity_is_current
        && matches!(
          window.display_state(),
          DisplayState::Showing | DisplayState::Hiding
        )
        && (is_visible || cloak_begun)
      {
        if let Err(err) =
          window.native().set_taskbar_visibility(is_visible)
        {
          tracing::warn!("Failed to set taskbar visibility: {}", err);
        }
      }
    }
  }

  #[cfg(target_os = "windows")]
  if !preserve_z_order {
    reorder_focused_workspace_layers(focused_container, state);
  }

  Ok(())
}

#[cfg(target_os = "windows")]
fn log_verbose_native_z_order(label: &str, intended: &[WindowId]) {
  if !verbose_z_order_enabled() || intended.is_empty() {
    return;
  }

  let mut ranks = sample_z_order_ranks(intended);
  ranks.sort_by_key(|(_, rank)| *rank);
  let native_order: Vec<WindowId> =
    ranks.iter().map(|(window_id, _)| *window_id).collect();
  let native_top_to_bottom = ranks
    .iter()
    .map(|(window_id, rank)| format!("{window_id:?}@{rank}"))
    .collect::<Vec<_>>()
    .join(", ");
  let rank_by_id: std::collections::HashMap<WindowId, u32> =
    ranks.iter().copied().collect();
  let intended_ranks = intended
    .iter()
    .map(|window_id| {
      rank_by_id.get(window_id).map_or_else(
        || format!("{window_id:?}=?"),
        |rank| format!("{window_id:?}@{rank}"),
      )
    })
    .collect::<Vec<_>>()
    .join(", ");
  let sorted_ok = native_order == intended;

  crate::commands::general::layout_debug_log(format!(
    "verbose z-order {label}: match_intended={sorted_ok} native_top_to_bottom=[{native_top_to_bottom}] intended_ranks=[{intended_ranks}]"
  ));
}

#[cfg(target_os = "windows")]
fn schedule_verbose_z_order_recheck(
  label: String,
  intended: Vec<WindowId>,
) {
  if !verbose_z_order_enabled() || intended.is_empty() {
    return;
  }
  if let Ok(runtime) = tokio::runtime::Handle::try_current() {
    runtime.spawn(async move {
      tokio::time::sleep(std::time::Duration::from_millis(25)).await;
      log_verbose_native_z_order(&format!("{label}+25ms"), &intended);
    });
  }
}

/// Restores the normal floating/tiling layers after a focus or state
/// change.
///
/// Normal detached windows are individual z-order items. Tiled windows are
/// treated as one z-order group. Focusing a detached window promotes that
/// window and its managed Win32 owner group (owned above owner); unrelated
/// detached peers keep their position relative to the tiled block.
/// Focusing a tiled window promotes the complete tiled group.
///
/// When a focused tiled window is detached, the newly detached window is
/// promoted while the remaining tiled group keeps its position relative to
/// the other detached windows.
#[cfg(target_os = "windows")]
fn reorder_focused_workspace_layers(
  focused_container: &Container,
  state: &mut WmState,
) {
  let mut workspaces = Vec::new();
  let mut seen = std::collections::HashSet::new();
  for workspace in state
    .pending_sync
    .workspaces_to_reorder()
    .iter()
    .filter(|workspace| workspace.is_displayed())
    .cloned()
    .chain(
      focused_container
        .workspace()
        .filter(Workspace::is_displayed),
    )
  {
    if seen.insert(workspace.id()) {
      workspaces.push(workspace);
    }
  }

  for workspace in workspaces {
    reconcile_workspace_stack(&workspace, state, None);
  }
}

/// Records an ignored window as the top of the normal z-order.
///
/// Promotes that window and its managed Win32 owner group (when any).
/// The tiled group stays one block, and unrelated detached or ignored
/// peers keep their position relative to the block. Applied immediately
/// so a later managed focus cannot replay the pre-Alt-Tab chain.
#[cfg(target_os = "windows")]
pub fn promote_ignored_window(
  state: &mut WmState,
  native_window: &wm_platform::NativeWindow,
) {
  let Some(workspace) = state
    .nearest_monitor(native_window)
    .and_then(|monitor| monitor.displayed_workspace())
  else {
    crate::commands::general::layout_debug_log(format!(
      "ignored promote skipped; no workspace for {:?}",
      native_window.id()
    ));
    return;
  };

  reconcile_workspace_stack(&workspace, state, Some(native_window.id()));
}

/// Returns whether `frame` lies inside `monitor_bounds` and completely
/// outside `working_area` (e.g. a docked `AppBar` occupying the reserved
/// screen edge).
#[cfg(target_os = "windows")]
fn is_in_reserved_edge_strip(
  frame: &Rect,
  monitor_bounds: &Rect,
  working_area: &Rect,
) -> bool {
  frame.width() > 0
    && frame.height() > 0
    && frame.x_overlap(monitor_bounds) > 0
    && frame.y_overlap(monitor_bounds) > 0
    && (frame.x_overlap(working_area) <= 0
      || frame.y_overlap(working_area) <= 0)
}

/// Returns whether a managed HWND belongs in the visible normal band.
#[cfg(target_os = "windows")]
fn is_managed_normal_band_candidate(
  display_state: &DisplayState,
  show_desktop_minimized: bool,
  identity_is_current: bool,
  window_state: Option<&WindowState>,
) -> bool {
  matches!(display_state, DisplayState::Showing | DisplayState::Shown)
    && !show_desktop_minimized
    && identity_is_current
    && match window_state {
      Some(WindowState::Tiling) => true,
      Some(WindowState::Floating(config)) => !config.shown_on_top,
      // Shown-on-top, fullscreen, minimized, ignored, and unrelated
      // windows do not belong to the managed normal band.
      _ => false,
    }
}

/// Reconciles one displayed workspace from its logical atom stack.
///
/// `forced_activation` is used only for an observed ignored-window
/// activation. Managed activations are recorded as explicit stack intent
/// in `PendingSync`; an ordinary focus/layout recovery only reconciles.
#[cfg(target_os = "windows")]
#[allow(clippy::too_many_lines)] // Builds one workspace snapshot and
                                 // records its native reconciliation.
fn reconcile_workspace_stack(
  workspace: &Workspace,
  state: &mut WmState,
  forced_activation: Option<WindowId>,
) {
  if !workspace.is_displayed() {
    return;
  }

  let mut tiled_ids = Vec::new();
  let mut detached_ids = Vec::new();
  let mut layers = Vec::new();
  for window in workspace
    .descendant_focus_order()
    .filter_map(|container| container.as_window_container().ok())
    .filter(|window| {
      is_managed_normal_band_candidate(
        &window.display_state(),
        state.is_show_desktop_minimized(window.id()),
        window.native().identity_is_current(),
        Some(&window.state()),
      )
    })
  {
    match window.state() {
      WindowState::Tiling => {
        tiled_ids.push(window.native().id());
        layers.push((window.native().id(), NormalZOrderLayer::Tiling));
      }
      WindowState::Floating(config) if !config.shown_on_top => {
        detached_ids.push(window.native().id());
        layers.push((window.native().id(), NormalZOrderLayer::Floating));
      }
      _ => {}
    }
  }

  // The platform layer checks each live HWND's current WS_EX_TOPMOST bit.
  // Do not make this candidate set from a diagnostic snapshot: app-owned
  // style changes can race that snapshot and otherwise miss
  // reconciliation.
  let demote_topmost_ids = tiled_ids
    .iter()
    .chain(detached_ids.iter())
    .copied()
    .collect::<Vec<_>>();

  let workspace_monitor = workspace.monitor();
  let workspace_monitor_id =
    workspace_monitor.as_ref().map(CommonGetters::id);
  let workspace_monitor_props = workspace_monitor
    .as_ref()
    .map(crate::models::Monitor::native_properties);
  let ignored = state
    .ignored_windows
    .iter()
    .filter(|window| {
      let debug_info = window.debug_info();
      window.is_valid()
        && window.identity_is_current()
        && window.is_visible().unwrap_or(false)
        // Topmost ignored HWNDs stay outside the managed normal band. The
        // managed-window demote set above deliberately does not use this
        // cached diagnostic bit; the platform checks live styles instead.
        && debug_info.is_topmost != Some(true)
        // Docked AppBars (such as Zebar) occupy the reserved edge strip
        // outside the monitor's working area and manage their own z-order.
        // Keeping them out of the normal workspace stack prevents
        // reconciliation from pushing them below unfocused fullscreen
        // windows.
        && !debug_info.frame.as_ref().is_some_and(|frame| {
          workspace_monitor_props.as_ref().is_some_and(|props| {
            is_in_reserved_edge_strip(
              frame,
              &props.bounds,
              &props.working_area,
            )
          })
        })
        && state.nearest_monitor(window).is_some_and(|monitor| {
          workspace_monitor_id == Some(monitor.id())
        })
    })
    .map(wm_platform::NativeWindow::id)
    .collect::<Vec<_>>();
  detached_ids.extend(ignored.iter().copied());
  layers.extend(
    ignored
      .iter()
      .copied()
      .map(|window_id| (window_id, NormalZOrderLayer::Ignored)),
  );

  let detached_set: std::collections::HashSet<WindowId> =
    detached_ids.iter().copied().collect();
  let stack_window_set: std::collections::HashSet<WindowId> =
    tiled_ids.iter().chain(&detached_ids).copied().collect();
  let mut owner_by_window = std::collections::HashMap::new();
  for window in workspace
    .descendant_focus_order()
    .filter_map(|container| container.as_window_container().ok())
  {
    let child = window.native().id();
    if !detached_set.contains(&child) {
      continue;
    }
    if let Some(owner) = window.native().debug_info().owner_handle {
      let owner = WindowId(owner);
      if stack_window_set.contains(&owner) {
        owner_by_window.insert(child, owner);
      }
    }
  }
  for window in &state.ignored_windows {
    let child = window.id();
    if !detached_set.contains(&child) {
      continue;
    }
    if let Some(owner) = window.debug_info().owner_handle {
      let owner = WindowId(owner);
      if stack_window_set.contains(&owner) {
        owner_by_window.insert(child, owner);
      }
    }
  }

  let all_ids = tiled_ids
    .iter()
    .chain(&detached_ids)
    .copied()
    .collect::<Vec<_>>();
  let mut observed = sample_z_order_ranks(&all_ids);
  observed.sort_by_key(|(_, rank)| *rank);
  let native_order = observed
    .iter()
    .map(|(window_id, _)| *window_id)
    .collect::<Vec<_>>();
  let previous_atoms = state
    .normal_stack_for_workspace(workspace.id())
    .map_or_else(Vec::new, |stack| stack.atoms().to_vec());

  state.apply_normal_stack_operation(
    workspace.id(),
    StackOperation::Reconcile {
      tiled_window_ids: tiled_ids.clone(),
      detached_window_ids: detached_ids.clone(),
      owner_by_window: owner_by_window.clone(),
      native_order: native_order.clone(),
    },
  );

  let queued_activation = state
    .pending_sync
    .stack_activation(workspace)
    .and_then(|activation| {
      workspace
        .descendant_focus_order()
        .filter_map(|container| container.as_window_container().ok())
        .find(|window| window.id() == activation.window_id)
        .map(|window| window.native().id())
    });
  let activation_reason = if forced_activation.is_some() {
    Some("ignored_native_activation".to_string())
  } else {
    state
      .pending_sync
      .stack_activation(workspace)
      .map(|activation| format!("{:?}", activation.reason))
  };
  let activation = forced_activation.or(queued_activation);
  if let Some(window_id) = activation {
    let atom = if tiled_ids.contains(&window_id) {
      Some(StackAtomId::TiledGroup)
    } else if detached_ids.contains(&window_id) {
      Some(StackAtomId::DetachedWindow(window_id))
    } else {
      None
    };
    if let Some(atom) = atom {
      state.apply_normal_stack_operation(
        workspace.id(),
        StackOperation::Activate {
          atom,
          owner_by_window: owner_by_window.clone(),
        },
      );
    }
  }

  let Some(stack) = state.normal_stack_for_workspace(workspace.id())
  else {
    return;
  };
  let native_window_ids = stack.materialize(&tiled_ids);
  let atom_order = stack.atoms().to_vec();
  let promoted_atom_ids = activation.map_or_else(Vec::new, |window_id| {
    stack.activation_group(window_id, &tiled_ids)
  });
  let focused_window_id = activation.or_else(|| {
    workspace
      .descendant_focus_order()
      .next()
      .and_then(|container| container.as_window_container().ok())
      .map(|window| window.native().id())
  });
  let focused_layer = focused_window_id.and_then(|focused| {
    layers
      .iter()
      .find(|(window_id, _)| *window_id == focused)
      .map(|(_, layer)| *layer)
  });
  let request = if activation.is_some() {
    wm_platform::ZOrderIntent::Promote
  } else {
    wm_platform::ZOrderIntent::Preserve
  };
  let mut pre_ranks = sample_z_order_ranks(&native_window_ids);
  pre_ranks.sort_by_key(|(_, rank)| *rank);
  if verbose_z_order_enabled() {
    crate::commands::general::layout_debug_log(format!(
      "normal z reconcile workspace={:?} intent={:?} activation={:?} atoms_before={:?} atoms_after={:?} native_before={:?} desired={:?}",
      workspace.id(),
      request,
      activation,
      previous_atoms,
      atom_order,
      pre_ranks,
      native_window_ids,
    ));
  }

  let (
    reorder_error,
    native_writes,
    skipped_native_windows,
    retry_scheduled,
    reconcile_status,
  ) = match wm_platform::reconcile_z_order_for_workspace(
    workspace.id().as_u128(),
    &native_window_ids,
    &tiled_ids,
    request,
    &promoted_atom_ids,
    &demote_topmost_ids,
  ) {
    Ok(outcome) => (
      None,
      outcome.native_writes,
      outcome.skipped_windows,
      outcome.retry_scheduled,
      if outcome.superseded {
        "superseded"
      } else if outcome.native_writes == 0 && outcome.skipped_windows == 0
      {
        "already_satisfied"
      } else if outcome.skipped_windows > 0 {
        "pending_skipped_windows"
      } else if outcome.retry_scheduled {
        "pending_async_convergence"
      } else {
        "requests_issued_without_retry_worker"
      },
    ),
    Err(err) => {
      tracing::warn!("Failed to reconcile normal-window z-order: {err}");
      (
        Some(crate::diagnostic_history::truncate_error(&err.to_string())),
        0,
        0,
        false,
        "native_reconcile_error",
      )
    }
  };
  let mut owner_constraints = owner_by_window
    .iter()
    .map(|(child, owner)| {
      crate::diagnostic_history::NativeOwnerConstraint {
        child_hwnd: crate::diagnostic_history::hwnd_i64(child.0),
        owner_hwnd: crate::diagnostic_history::hwnd_i64(owner.0),
      }
    })
    .collect::<Vec<_>>();
  owner_constraints.sort_by_key(|constraint| constraint.child_hwnd);
  let mut native_ranks = sample_z_order_ranks(&native_window_ids)
    .into_iter()
    .map(|(window_id, z_order_index)| {
      crate::diagnostic_history::NativeZRank {
        hwnd: crate::diagnostic_history::hwnd_i64(window_id.0),
        z_order_index,
      }
    })
    .collect::<Vec<_>>();
  native_ranks.sort_by_key(|rank| rank.z_order_index);
  state.push_diagnostic(
    crate::diagnostic_history::DiagnosticBody::ZOrderReconcile {
      workspace_id: workspace.id(),
      workspace_name: workspace.config().name,
      focused_hwnd: focused_window_id.map_or(0, |window_id| {
        crate::diagnostic_history::hwnd_i64(window_id.0)
      }),
      focused_layer: focused_layer.map(NormalZOrderLayer::as_str),
      stack_intent: activation_reason
        .clone()
        .unwrap_or_else(|| "preserve_reconcile".into()),
      stack_atoms_before: previous_atoms
        .iter()
        .map(|atom| format!("{atom:?}"))
        .collect(),
      stack_atoms_after: atom_order
        .iter()
        .map(|atom| format!("{atom:?}"))
        .collect(),
      owner_constraints,
      native_order_before: pre_ranks
        .iter()
        .map(|(window_id, z_order_index)| {
          crate::diagnostic_history::NativeZRank {
            hwnd: crate::diagnostic_history::hwnd_i64(window_id.0),
            z_order_index: *z_order_index,
          }
        })
        .collect(),
      intended_top_to_bottom: native_window_ids
        .iter()
        .map(|window_id| crate::diagnostic_history::hwnd_i64(window_id.0))
        .collect(),
      native_ranks,
      native_writes,
      skipped_native_windows,
      retry_scheduled,
      reconcile_status,
      native_sample_timing: "immediate_after_reconcile_request",
      reorder_error,
    },
  );
  if verbose_z_order_enabled() {
    log_verbose_native_z_order("post-reconcile", &native_window_ids);
    schedule_verbose_z_order_recheck(
      "post-reconcile".into(),
      native_window_ids,
    );
  }
}

#[cfg(not(target_os = "windows"))]
pub fn promote_ignored_window(
  _state: &mut WmState,
  _native_window: &wm_platform::NativeWindow,
) {
}

#[cfg(target_os = "windows")]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum NormalZOrderLayer {
  Tiling,
  Floating,
  /// Ignored windows such as Snipping Tool remain independent detached
  /// atoms and are promoted only after an observed explicit activation.
  Ignored,
}

impl NormalZOrderLayer {
  const fn as_str(self) -> &'static str {
    match self {
      Self::Tiling => "tiling",
      Self::Floating => "floating",
      Self::Ignored => "ignored",
    }
  }
}

/// Whether a managed fullscreen window is the active fullscreen app.
///
/// The window must be shown on a displayed workspace and be the native
/// foreground. Logical focus alone is not enough: Alt-Tab to an ignored
/// or unknown window leaves WM focus unchanged.
#[cfg(target_os = "windows")]
fn fullscreen_is_native_foreground(
  window: &WindowContainer,
  foreground_id: Option<WindowId>,
) -> bool {
  matches!(
    window.display_state(),
    DisplayState::Showing | DisplayState::Shown
  ) && window
    .workspace()
    .is_some_and(|workspace| workspace.is_displayed())
    && foreground_id == Some(window.native().id())
}

#[cfg(target_os = "windows")]
enum ShellFullscreen {
  /// Window identity is stale. Leave the shell mark alone.
  Skip,
  /// Non-maximized fullscreen. `true` only while it is foreground.
  Mark(bool),
  /// Not a shell-fullscreen window. Clear a mark this WM applied.
  Clear,
}

/// Shell mark for one managed window.
#[cfg(target_os = "windows")]
fn shell_fullscreen_target(
  window: &WindowContainer,
  foreground_id: Option<WindowId>,
) -> ShellFullscreen {
  if !window.native().identity_is_current() {
    return ShellFullscreen::Skip;
  }

  match window.state() {
    WindowState::Fullscreen(config) if !config.maximized => {
      ShellFullscreen::Mark(fullscreen_is_native_foreground(
        window,
        foreground_id,
      ))
    }
    _ => ShellFullscreen::Clear,
  }
}

/// `WS_EX_TOPMOST` desired for a `shown_on_top` fullscreen window.
///
/// Returns `None` when this window's topmost bit is not owned by the
/// fullscreen focus policy.
#[cfg(target_os = "windows")]
fn fullscreen_topmost_target(
  window: &WindowContainer,
  foreground_id: Option<WindowId>,
) -> Option<bool> {
  if !window.native().identity_is_current() {
    return None;
  }

  let WindowState::Fullscreen(config) = window.state() else {
    return None;
  };
  if !config.shown_on_top {
    return None;
  }

  Some(fullscreen_is_native_foreground(window, foreground_id))
}

/// Syncs shell fullscreen marking and topmost z-order to native focus.
///
/// Managed `WindowState::Fullscreen` keeps its state and geometry when
/// focus leaves. Non-maximized fullscreen is passed to `mark_fullscreen`
/// only while it is the native foreground, so the shell stops treating an
/// unfocused window as the active fullscreen app. `shown_on_top`
/// fullscreen drops `WS_EX_TOPMOST` while unfocused and regains it when
/// focused. These windows stay outside the normal-band reconciler.
#[cfg(target_os = "windows")]
pub(crate) fn sync_fullscreen_focus_policy(state: &mut WmState) {
  let foreground_id = state.observed_native_foreground_id();
  let windows = state.windows();
  let mut seen = std::collections::HashSet::new();

  for window in windows {
    let id = window.native().id();
    seen.insert(id);

    match shell_fullscreen_target(&window, foreground_id) {
      ShellFullscreen::Skip => {}
      ShellFullscreen::Mark(marked) => {
        if state.fullscreen_shell_marked.get(&id) != Some(&marked) {
          match window.native().mark_fullscreen(marked) {
            Ok(()) => {
              state.fullscreen_shell_marked.insert(id, marked);
            }
            Err(err) => {
              tracing::warn!("Failed to mark window as fullscreen: {err}");
            }
          }
        }
      }
      ShellFullscreen::Clear => {
        if state.fullscreen_shell_marked.get(&id) == Some(&true) {
          match window.native().mark_fullscreen(false) {
            Ok(()) => {
              state.fullscreen_shell_marked.insert(id, false);
            }
            Err(err) => {
              tracing::warn!(
                "Failed to unmark window as fullscreen: {err}"
              );
            }
          }
        }
      }
    }

    if let Some(topmost) =
      fullscreen_topmost_target(&window, foreground_id)
    {
      let is_topmost =
        window.native().debug_info().is_topmost == Some(true);
      if is_topmost != topmost {
        let result = if topmost {
          window.native().promote_fullscreen_topmost()
        } else {
          let props =
            window.monitor().map(|monitor| monitor.native_properties());
          let empty = Rect::from_ltrb(0, 0, 0, 0);
          let (bounds, working_area) =
            props.as_ref().map_or((&empty, &empty), |props| {
              (&props.bounds, &props.working_area)
            });
          window.native().demote_fullscreen_below(
            bounds,
            working_area,
            foreground_id,
          )
        };
        if let Err(err) = result {
          tracing::warn!("Failed to update fullscreen z-order: {err}");
        }
      }
    }
  }

  state
    .fullscreen_shell_marked
    .retain(|window_id, _| seen.contains(window_id));
}

#[cfg(all(test, target_os = "windows"))]
mod tests {
  use std::sync::Mutex;

  use wm_platform::EventLoop;

  use super::*;
  use crate::events::handle_window_focused;

  #[test]
  fn managed_normal_band_selection_excludes_nonvisible_stale_and_topmost_intent(
  ) {
    use wm_common::FloatingStateConfig;

    let tiled = WindowState::Tiling;
    let regular_floater =
      WindowState::Floating(FloatingStateConfig::default());
    let shown_on_top = WindowState::Floating(FloatingStateConfig {
      shown_on_top: true,
      ..FloatingStateConfig::default()
    });
    let shown = DisplayState::Shown;

    assert!(is_managed_normal_band_candidate(
      &shown,
      false,
      true,
      Some(&tiled),
    ));
    assert!(is_managed_normal_band_candidate(
      &shown,
      false,
      true,
      Some(&regular_floater),
    ));
    assert!(!is_managed_normal_band_candidate(
      &shown,
      false,
      true,
      Some(&shown_on_top),
    ));
    assert!(!is_managed_normal_band_candidate(&shown, false, true, None,));
    assert!(!is_managed_normal_band_candidate(
      &DisplayState::Hidden,
      false,
      true,
      Some(&tiled),
    ));
    assert!(!is_managed_normal_band_candidate(
      &DisplayState::Showing,
      false,
      false,
      Some(&tiled),
    ));
    assert!(!is_managed_normal_band_candidate(
      &shown,
      true,
      true,
      Some(&tiled),
    ));
  }

  #[test]
  #[allow(clippy::too_many_lines)]
  fn stale_window_does_not_delete_taskbar_tab_after_skipped_reposition() {
    use std::sync::Mutex;

    use tokio::sync::mpsc;
    use wm_common::{
      FullscreenStateConfig, GapsConfig, TilingDirection, WindowState,
      WorkspaceConfig,
    };
    use wm_platform::{
      EventLoop, NativeWindow, NativeWindowWindowsExt, Rect, RectDelta,
    };

    use crate::{
      commands::{container::attach_container, monitor::add_monitor},
      models::{
        NativeMonitorProperties, NativeWindowProperties, NonTilingWindow,
        TilingWindow, Workspace,
      },
      traits::WindowGetters,
    };

    static NATIVE_OPS: Mutex<Vec<String>> = Mutex::new(Vec::new());

    fn record_native_op(line: &str) {
      if let Ok(mut lines) = NATIVE_OPS.lock() {
        lines.push(line.to_string());
      }
    }

    // Invalid HWND: reposition_window correctly skips a stale identity.
    // It must not report this no-op as a successful hide and delete the
    // window's taskbar tab.
    const GAME_HWND: isize = 0x0EE0_EE01;
    const ANCHOR_HWND: isize = 0x0EE0_EE02;

    let _test_guard = lock_fullscreen_test();
    let game_native = NativeWindow::from_handle(GAME_HWND);
    let anchor_native = NativeWindow::from_handle(ANCHOR_HWND);
    assert!(
      !game_native.is_valid() && !anchor_native.is_valid(),
      "refusing to run hide sync against a live HWND"
    );

    let (_event_loop, dispatcher) = EventLoop::new().expect("event loop");
    let (event_tx, _event_rx) = mpsc::unbounded_channel();
    let (exit_tx, _exit_rx) = mpsc::unbounded_channel();
    let mut state =
      crate::wm_state::WmState::new(dispatcher, event_tx, exit_tx);

    let display = state
      .dispatcher
      .sorted_displays()
      .expect("displays")
      .into_iter()
      .next()
      .expect("display");
    let monitor_properties =
      NativeMonitorProperties::try_from(&display).expect("monitor");
    let monitor = add_monitor(display, monitor_properties, &mut state)
      .expect("attach monitor");

    let visible_workspace = Workspace::new(
      WorkspaceConfig {
        name: "visible-ws".into(),
        display_name: None,
        bind_to_monitor: None,
        keep_alive: true,
      },
      GapsConfig::default(),
      TilingDirection::Horizontal,
    );
    let hidden_workspace = Workspace::new(
      WorkspaceConfig {
        name: "hidden-ws".into(),
        display_name: None,
        bind_to_monitor: None,
        keep_alive: true,
      },
      GapsConfig::default(),
      TilingDirection::Horizontal,
    );
    attach_container(
      &visible_workspace.clone().into(),
      &monitor.clone().into(),
      None,
    )
    .expect("attach visible workspace");
    attach_container(
      &hidden_workspace.clone().into(),
      &monitor.into(),
      None,
    )
    .expect("attach hidden workspace");

    let properties = |title: &str| NativeWindowProperties {
      title: title.into(),
      class_name: "test".into(),
      process_name: "test".into(),
      process_path: None,
      frame: Rect::from_xy(0, 0, 100, 100),
      is_minimized: false,
      is_maximized: true,
      is_resizable: true,
      shadow_borders: RectDelta::zero(),
    };

    let anchor = TilingWindow::new(
      None,
      anchor_native,
      properties("anchor"),
      None,
      RectDelta::zero(),
      Rect::from_xy(0, 0, 100, 100),
      false,
      GapsConfig::default(),
      Vec::new(),
      None,
    );
    let game = NonTilingWindow::new(
      None,
      game_native,
      properties("SoC"),
      WindowState::Fullscreen(FullscreenStateConfig {
        maximized: true,
        shown_on_top: false,
      }),
      Some(WindowState::Tiling),
      RectDelta::zero(),
      None,
      Rect::from_xy(0, 0, 1920, 1080),
      false,
      Vec::new(),
      None,
    );
    attach_container(
      &anchor.clone().into(),
      &visible_workspace.clone().into(),
      None,
    )
    .expect("attach anchor");
    attach_container(
      &game.clone().into(),
      &hidden_workspace.clone().into(),
      None,
    )
    .expect("attach fullscreen window");
    crate::commands::container::set_focused_descendant(
      &anchor.into(),
      None,
    );

    assert!(visible_workspace.is_displayed());
    assert!(
      !hidden_workspace.is_displayed(),
      "fullscreen window must sit on a hidden workspace"
    );
    assert_eq!(game.display_state(), wm_common::DisplayState::Shown);

    state.pending_sync.clear();
    state.pending_sync.queue_container_to_redraw(game.clone());

    let config_path = std::env::temp_dir().join(format!(
      "glazewm-hide-cloak-order-{}.yaml",
      uuid::Uuid::new_v4()
    ));
    let config = crate::user_config::UserConfig::new(Some(config_path))
      .expect("config");
    assert_eq!(
      config.value.general.hide_method,
      wm_common::HideMethod::Cloak
    );
    assert!(!config.value.general.show_all_in_taskbar);

    NATIVE_OPS.lock().expect("ops").clear();
    wm_platform::set_native_op_logger(record_native_op);

    platform_sync(&mut state, &config).expect("sync");

    assert_eq!(
      game.display_state(),
      wm_common::DisplayState::Hiding,
      "a failed reposition must leave the hide transition in place"
    );

    #[allow(clippy::cast_sign_loss)]
    let hwnd_token = format!("hwnd={:#x}", GAME_HWND as usize);
    let lines = NATIVE_OPS.lock().expect("ops").clone();
    let began = |op: &str| {
      lines.iter().position(|line| {
        line.contains("native-op begin")
          && line.contains(op)
          && line.contains(&hwnd_token)
      })
    };
    let cloak_at = began("op=set_cloaked");
    let taskbar_at = began("op=set_taskbar_visibility");

    assert!(
      cloak_at.is_none() && taskbar_at.is_none(),
      "stale HWND must skip both cloak and taskbar changes for \
       {hwnd_token}: {lines:?}"
    );
  }

  #[test]
  #[allow(clippy::too_many_lines)]
  fn docked_edge_bar_is_excluded_from_normal_stack_reconciliation() {
    use tokio::sync::mpsc;
    use windows::{
      core::PCWSTR,
      Win32::{
        Foundation::{HWND, LPARAM, LRESULT, WPARAM},
        UI::WindowsAndMessaging::{
          CreateWindowExW, DefWindowProcW, DestroyWindow, RegisterClassW,
          SetWindowPos, UnregisterClassW, HWND_TOP, SWP_NOACTIVATE,
          SWP_NOMOVE, SWP_NOSIZE, WNDCLASSW, WS_EX_NOACTIVATE,
          WS_EX_TOOLWINDOW, WS_POPUP, WS_VISIBLE,
        },
      },
    };
    use wm_common::{GapsConfig, TilingDirection, WorkspaceConfig};
    use wm_platform::{
      EventLoop, NativeWindow, NativeWindowWindowsExt, Rect, RectDelta,
    };

    use crate::{
      commands::{
        container::{attach_container, set_focused_descendant},
        monitor::add_monitor,
      },
      models::{
        NativeMonitorProperties, NativeWindowProperties, TilingWindow,
        Workspace,
      },
    };

    unsafe extern "system" fn wnd_proc(
      hwnd: HWND,
      msg: u32,
      wparam: WPARAM,
      lparam: LPARAM,
    ) -> LRESULT {
      DefWindowProcW(hwnd, msg, wparam, lparam)
    }

    struct PositionedTestWindow {
      hwnd: HWND,
      class_name: Vec<u16>,
      native: NativeWindow,
    }

    impl PositionedTestWindow {
      fn new(name: &str, rect: &Rect, tool_window: bool) -> Self {
        let class =
          format!("GlazeWmDockedBarTest-{name}-{}", uuid::Uuid::new_v4());
        let class_name =
          class.encode_utf16().chain(Some(0)).collect::<Vec<_>>();
        let wc = WNDCLASSW {
          lpfnWndProc: Some(wnd_proc),
          lpszClassName: PCWSTR(class_name.as_ptr()),
          ..Default::default()
        };
        let atom = unsafe { RegisterClassW(&raw const wc) };
        assert_ne!(atom, 0, "register class {name}");

        let title = name.encode_utf16().chain(Some(0)).collect::<Vec<_>>();
        let mut ex_style = WS_EX_NOACTIVATE;
        if tool_window {
          ex_style |= WS_EX_TOOLWINDOW;
        }
        let hwnd = unsafe {
          CreateWindowExW(
            ex_style,
            PCWSTR(class_name.as_ptr()),
            PCWSTR(title.as_ptr()),
            WS_POPUP | WS_VISIBLE,
            rect.left,
            rect.top,
            rect.width(),
            rect.height(),
            None,
            None,
            None,
            None,
          )
        };
        assert_ne!(hwnd.0, 0, "create window {name}");

        Self {
          hwnd,
          class_name,
          native: NativeWindow::from_handle(hwnd.0),
        }
      }
    }

    impl Drop for PositionedTestWindow {
      fn drop(&mut self) {
        unsafe {
          let _ = DestroyWindow(self.hwnd);
          let _ = UnregisterClassW(PCWSTR(self.class_name.as_ptr()), None);
        }
      }
    }

    let _test_guard = lock_fullscreen_test();
    let (_event_loop, dispatcher) = EventLoop::new().expect("event loop");
    let (event_tx, _event_rx) = mpsc::unbounded_channel();
    let (exit_tx, _exit_rx) = mpsc::unbounded_channel();
    let mut state =
      crate::wm_state::WmState::new(dispatcher, event_tx, exit_tx);

    let display = state
      .dispatcher
      .sorted_displays()
      .expect("displays")
      .into_iter()
      .next()
      .expect("display");
    let mut monitor_properties =
      NativeMonitorProperties::try_from(&display).expect("monitor");
    let bounds = monitor_properties.bounds.clone();
    let bar_height = 26;
    monitor_properties.working_area = Rect::from_ltrb(
      bounds.left,
      bounds.top + bar_height,
      bounds.right,
      bounds.bottom,
    );
    let monitor = add_monitor(display, monitor_properties, &mut state)
      .expect("attach monitor");

    let workspace = Workspace::new(
      WorkspaceConfig {
        name: "docked-bar-test".into(),
        display_name: None,
        bind_to_monitor: None,
        keep_alive: true,
      },
      GapsConfig::default(),
      TilingDirection::Horizontal,
    );
    attach_container(&workspace.clone().into(), &monitor.into(), None)
      .expect("attach workspace");

    let bar_rect =
      Rect::from_xy(bounds.left, bounds.top, bounds.width(), bar_height);
    let game_rect = bounds.clone();
    let tiled_rect = Rect::from_ltrb(
      bounds.left,
      bounds.top + bar_height,
      bounds.left + (bounds.width() / 2),
      bounds.bottom,
    );

    let bar_win = PositionedTestWindow::new("bar", &bar_rect, true);
    let game_win = PositionedTestWindow::new("game", &game_rect, true);
    let tiled_win = PositionedTestWindow::new("tiled", &tiled_rect, true);

    let tiled_props = NativeWindowProperties {
      title: "tiled".into(),
      class_name: "test".into(),
      process_name: "test".into(),
      process_path: None,
      frame: tiled_rect.clone(),
      is_minimized: false,
      is_maximized: false,
      is_resizable: true,
      shadow_borders: RectDelta::zero(),
    };
    let tiled = TilingWindow::new(
      None,
      tiled_win.native.clone(),
      tiled_props,
      None,
      RectDelta::zero(),
      tiled_rect,
      false,
      GapsConfig::default(),
      Vec::new(),
      None,
    );
    attach_container(
      &tiled.clone().into(),
      &workspace.clone().into(),
      None,
    )
    .expect("attach tiled");
    set_focused_descendant(&tiled.clone().into(), None);

    state.ignored_windows.push(bar_win.native.clone());
    state.ignored_windows.push(game_win.native.clone());

    // Place bar above the unfocused fullscreen game, then reconcile the
    // workspace stack with the tiled window activated.
    unsafe {
      let flags = SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE;
      let _ = SetWindowPos(bar_win.hwnd, HWND_TOP, 0, 0, 0, 0, flags);
      let _ =
        SetWindowPos(tiled_win.hwnd, bar_win.hwnd, 0, 0, 0, 0, flags);
      let _ =
        SetWindowPos(game_win.hwnd, tiled_win.hwnd, 0, 0, 0, 0, flags);
    }

    state
      .pending_sync
      .queue_workspace_to_reorder(workspace.clone())
      .queue_stack_activation(
        &workspace,
        tiled.id(),
        crate::pending_sync::StackActivationReason::NativeActivation,
      );
    reconcile_workspace_stack(&workspace, &mut state, None);

    let stack = state
      .normal_z_order_for_workspace(workspace.id())
      .expect("workspace stack recorded");
    assert!(
      !stack.contains(&bar_win.native.id()),
      "docked edge bar must stay outside normal workspace z-order stack: {stack:?}"
    );
    assert!(
      stack.contains(&game_win.native.id()),
      "ignored fullscreen window overlapping working area must remain in normal stack: {stack:?}"
    );
    assert!(
      stack.contains(&tiled_win.native.id()),
      "managed tiled window must remain in normal stack: {stack:?}"
    );

    let ranks: std::collections::HashMap<WindowId, u32> =
      sample_z_order_ranks(&[
        bar_win.native.id(),
        tiled_win.native.id(),
        game_win.native.id(),
      ])
      .into_iter()
      .collect();
    assert!(
      ranks[&bar_win.native.id()] < ranks[&game_win.native.id()],
      "reconciling tiled/game must not push the docked edge bar beneath the unfocused fullscreen window: {ranks:?}"
    );
  }

  #[test]
  #[allow(clippy::too_many_lines)]
  fn reconcile_preserves_ignored_and_unrelated_topmost_windows_alongside_docked_bar(
  ) {
    use tokio::sync::mpsc;
    use windows::{
      core::PCWSTR,
      Win32::{
        Foundation::{HWND, LPARAM, LRESULT, WPARAM},
        UI::WindowsAndMessaging::{
          CreateWindowExW, DefWindowProcW, DestroyWindow,
          GetWindowLongPtrW, RegisterClassW, UnregisterClassW,
          GWL_EXSTYLE, WNDCLASSW, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW,
          WS_EX_TOPMOST, WS_POPUP, WS_VISIBLE,
        },
      },
    };
    use wm_common::{GapsConfig, TilingDirection, WorkspaceConfig};
    use wm_platform::{
      EventLoop, NativeWindow, NativeWindowWindowsExt, Rect, RectDelta,
    };

    use crate::{
      commands::{
        container::{attach_container, set_focused_descendant},
        monitor::add_monitor,
      },
      models::{
        NativeMonitorProperties, NativeWindowProperties, TilingWindow,
        Workspace,
      },
    };

    unsafe extern "system" fn wnd_proc(
      hwnd: HWND,
      msg: u32,
      wparam: WPARAM,
      lparam: LPARAM,
    ) -> LRESULT {
      DefWindowProcW(hwnd, msg, wparam, lparam)
    }

    struct SynthWin {
      hwnd: HWND,
      class_name: Vec<u16>,
      native: NativeWindow,
    }

    impl SynthWin {
      fn new(name: &str, rect: &Rect, topmost: bool) -> Self {
        let class =
          format!("GlazeWmTopmostGuard-{name}-{}", uuid::Uuid::new_v4());
        let class_name =
          class.encode_utf16().chain(Some(0)).collect::<Vec<_>>();
        let wc = WNDCLASSW {
          lpfnWndProc: Some(wnd_proc),
          lpszClassName: PCWSTR(class_name.as_ptr()),
          ..Default::default()
        };
        assert_ne!(unsafe { RegisterClassW(&raw const wc) }, 0);
        let title = name.encode_utf16().chain(Some(0)).collect::<Vec<_>>();
        let mut ex = WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW;
        if topmost {
          ex |= WS_EX_TOPMOST;
        }
        let hwnd = unsafe {
          CreateWindowExW(
            ex,
            PCWSTR(class_name.as_ptr()),
            PCWSTR(title.as_ptr()),
            WS_POPUP | WS_VISIBLE,
            rect.left,
            rect.top,
            rect.width(),
            rect.height(),
            None,
            None,
            None,
            None,
          )
        };
        assert_ne!(hwnd.0, 0);
        Self {
          hwnd,
          class_name,
          native: NativeWindow::from_handle(hwnd.0),
        }
      }

      fn is_topmost(&self) -> bool {
        (unsafe { GetWindowLongPtrW(self.hwnd, GWL_EXSTYLE) }
          & isize::try_from(WS_EX_TOPMOST.0).unwrap_or_default())
          != 0
      }
    }

    impl Drop for SynthWin {
      fn drop(&mut self) {
        unsafe {
          let _ = DestroyWindow(self.hwnd);
          let _ = UnregisterClassW(PCWSTR(self.class_name.as_ptr()), None);
        }
      }
    }

    let _test_guard = lock_fullscreen_test();
    let (_event_loop, dispatcher) = EventLoop::new().expect("event loop");
    let (event_tx, _event_rx) = mpsc::unbounded_channel();
    let (exit_tx, _exit_rx) = mpsc::unbounded_channel();
    let mut state =
      crate::wm_state::WmState::new(dispatcher, event_tx, exit_tx);

    let display = state
      .dispatcher
      .sorted_displays()
      .expect("displays")
      .into_iter()
      .next()
      .expect("display");
    let mut monitor_properties =
      NativeMonitorProperties::try_from(&display).expect("monitor");
    let bounds = monitor_properties.bounds.clone();
    let bar_height = 26;
    monitor_properties.working_area = Rect::from_ltrb(
      bounds.left,
      bounds.top + bar_height,
      bounds.right,
      bounds.bottom,
    );
    let monitor = add_monitor(display, monitor_properties, &mut state)
      .expect("attach monitor");

    let workspace = Workspace::new(
      WorkspaceConfig {
        name: "topmost-preserve-test".into(),
        display_name: None,
        bind_to_monitor: None,
        keep_alive: true,
      },
      GapsConfig::default(),
      TilingDirection::Horizontal,
    );
    attach_container(&workspace.clone().into(), &monitor.into(), None)
      .expect("attach workspace");

    let bar_rect =
      Rect::from_xy(bounds.left, bounds.top, bounds.width(), bar_height);
    let tiled_rect = Rect::from_ltrb(
      bounds.left,
      bounds.top + bar_height,
      bounds.left + (bounds.width() / 2),
      bounds.bottom,
    );
    let unrel_rect = Rect::from_xy(bounds.left + 80, bounds.top, 200, 160);

    let bar_win = SynthWin::new("bar", &bar_rect, true);
    let topmost_game = SynthWin::new("topmost-game", &bounds, true);
    let unrelated_topmost =
      SynthWin::new("unrelated-top", &unrel_rect, true);
    let tiled_win = SynthWin::new("tiled", &tiled_rect, false);

    let tiled_props = NativeWindowProperties {
      title: "tiled".into(),
      class_name: "test".into(),
      process_name: "test".into(),
      process_path: None,
      frame: tiled_rect.clone(),
      is_minimized: false,
      is_maximized: false,
      is_resizable: true,
      shadow_borders: RectDelta::zero(),
    };
    let tiled = TilingWindow::new(
      None,
      tiled_win.native.clone(),
      tiled_props,
      None,
      RectDelta::zero(),
      tiled_rect,
      false,
      GapsConfig::default(),
      Vec::new(),
      None,
    );
    attach_container(
      &tiled.clone().into(),
      &workspace.clone().into(),
      None,
    )
    .expect("attach tiled");
    set_focused_descendant(&tiled.clone().into(), None);

    state.ignored_windows.push(bar_win.native.clone());
    state.ignored_windows.push(topmost_game.native.clone());

    state
      .pending_sync
      .queue_workspace_to_reorder(workspace.clone())
      .queue_stack_activation(
        &workspace,
        tiled.id(),
        crate::pending_sync::StackActivationReason::NativeActivation,
      );
    reconcile_workspace_stack(&workspace, &mut state, None);

    assert!(
      bar_win.is_topmost(),
      "promoted docked bar must remain topmost after workspace reconciliation"
    );
    assert!(
      topmost_game.is_topmost(),
      "ignored topmost fullscreen game must not be globally demoted"
    );
    assert!(
      unrelated_topmost.is_topmost(),
      "unrelated topmost window must not be globally demoted"
    );
  }

  #[test]
  fn reserved_edge_strip_classifier_distinguishes_docked_bars_from_content_and_offscreen_windows(
  ) {
    let bounds = Rect::from_ltrb(0, 0, 1620, 1080);
    let top_work = Rect::from_ltrb(0, 26, 1620, 1080);
    let bottom_work = Rect::from_ltrb(0, 0, 1620, 1040);
    let left_work = Rect::from_ltrb(40, 0, 1620, 1080);
    let right_work = Rect::from_ltrb(0, 0, 1580, 1080);

    // Docked bars occupying each reserved screen edge.
    assert!(is_in_reserved_edge_strip(
      &Rect::from_ltrb(0, 0, 1620, 26),
      &bounds,
      &top_work,
    ));
    assert!(is_in_reserved_edge_strip(
      &Rect::from_ltrb(0, 1040, 1620, 1080),
      &bounds,
      &bottom_work,
    ));
    assert!(is_in_reserved_edge_strip(
      &Rect::from_ltrb(0, 0, 40, 1080),
      &bounds,
      &left_work,
    ));
    assert!(is_in_reserved_edge_strip(
      &Rect::from_ltrb(1580, 0, 1620, 1080),
      &bounds,
      &right_work,
    ));

    // Ignored fullscreen game covers working area -> NOT a docked bar.
    assert!(!is_in_reserved_edge_strip(&bounds, &bounds, &top_work));
    // Normal floating/ignored window inside working area -> NOT a docked
    // bar.
    assert!(!is_in_reserved_edge_strip(
      &Rect::from_ltrb(100, 100, 900, 700),
      &bounds,
      &top_work,
    ));
    // Off-screen test window outside monitor bounds -> NOT a docked bar.
    assert!(!is_in_reserved_edge_strip(
      &Rect::from_xy(-32_000, -32_000, 160, 100),
      &bounds,
      &top_work,
    ));
    // Non-docked bar when working area equals monitor bounds -> NOT
    // excluded.
    assert!(!is_in_reserved_edge_strip(
      &Rect::from_ltrb(0, 0, 1620, 26),
      &bounds,
      &bounds,
    ));
  }

  static FULLSCREEN_TEST_LOCK: Mutex<()> = Mutex::new(());
  static FULLSCREEN_FOCUS_LOG: Mutex<Vec<String>> = Mutex::new(Vec::new());

  fn lock_fullscreen_test() -> std::sync::MutexGuard<'static, ()> {
    FULLSCREEN_TEST_LOCK
      .lock()
      .unwrap_or_else(std::sync::PoisonError::into_inner)
  }

  fn record_fullscreen_focus_op(line: &str) {
    let mut lines = FULLSCREEN_FOCUS_LOG
      .lock()
      .unwrap_or_else(std::sync::PoisonError::into_inner);
    lines.push(line.to_string());
  }

  fn fullscreen_mark_values(hwnd: isize) -> Vec<bool> {
    #[allow(clippy::cast_sign_loss)]
    let token = format!("hwnd={:#x}", hwnd as usize);
    FULLSCREEN_FOCUS_LOG
      .lock()
      .unwrap_or_else(std::sync::PoisonError::into_inner)
      .iter()
      .filter_map(|line| {
        if !line.contains("op=mark_fullscreen") || !line.contains(&token) {
          return None;
        }
        if line.contains("fullscreen=true") {
          Some(true)
        } else if line.contains("fullscreen=false") {
          Some(false)
        } else {
          None
        }
      })
      .collect()
  }

  fn clear_fullscreen_mark_log() {
    FULLSCREEN_FOCUS_LOG
      .lock()
      .unwrap_or_else(std::sync::PoisonError::into_inner)
      .clear();
  }

  /// Managed Super+F fullscreen that loses and regains focus.
  ///
  /// `shown_on_top` selects the topmost half of the scenario. Both values
  /// keep `WindowState::Fullscreen` and the native frame.
  struct FullscreenFocusFixture {
    state: WmState,
    config: UserConfig,
    workspace_name: String,
    fullscreen: crate::models::NonTilingWindow,
    tiled: crate::models::TilingWindow,
    floating: crate::models::NonTilingWindow,
    other: crate::models::TilingWindow,
    ignored: crate::test_utils::TestNativeWindow,
    unknown: crate::test_utils::TestNativeWindow,
    frame: Rect,
    shown_on_top: bool,
    // Keeps the real HWNDs alive for the fixture lifetime.
    _natives: Vec<crate::test_utils::TestNativeWindow>,
    _event_loop: EventLoop,
  }

  impl FullscreenFocusFixture {
    #[allow(clippy::too_many_lines)]
    fn new(shown_on_top: bool) -> Self {
      use tokio::sync::mpsc;
      use wm_common::{
        FloatingStateConfig, FullscreenStateConfig, GapsConfig,
        TilingDirection, WorkspaceConfig,
      };
      use wm_platform::{NativeWindowWindowsExt, RectDelta};

      use crate::{
        commands::{
          container::{attach_container, set_focused_descendant},
          monitor::add_monitor,
        },
        models::{
          NativeMonitorProperties, NativeWindowProperties,
          NonTilingWindow, TilingWindow, Workspace,
        },
      };

      let (event_loop, dispatcher) = EventLoop::new().expect("event loop");
      let (event_tx, _event_rx) = mpsc::unbounded_channel();
      let (exit_tx, _exit_rx) = mpsc::unbounded_channel();
      let mut state =
        crate::wm_state::WmState::new(dispatcher, event_tx, exit_tx);

      let display = state
        .dispatcher
        .sorted_displays()
        .expect("displays")
        .into_iter()
        .next()
        .expect("display");
      let monitor_properties =
        NativeMonitorProperties::try_from(&display).expect("monitor");
      let monitor =
        add_monitor(display, monitor_properties.clone(), &mut state)
          .expect("attach monitor");

      let workspace = Workspace::new(
        WorkspaceConfig {
          name: format!("fullscreen-focus-{shown_on_top}"),
          display_name: None,
          bind_to_monitor: None,
          keep_alive: true,
        },
        GapsConfig::default(),
        TilingDirection::Horizontal,
      );
      attach_container(&workspace.clone().into(), &monitor.into(), None)
        .expect("attach workspace");

      let mut other_props = monitor_properties;
      other_props.device_name = "GLAZEWM-TEST-MONITOR-2".into();
      other_props.handle = 0x7FFF_0002;
      let shift = other_props.bounds.width().saturating_add(200);
      other_props.bounds.left =
        other_props.bounds.left.saturating_add(shift);
      other_props.bounds.right =
        other_props.bounds.right.saturating_add(shift);
      other_props.working_area.left =
        other_props.working_area.left.saturating_add(shift);
      other_props.working_area.right =
        other_props.working_area.right.saturating_add(shift);
      let other_monitor = add_monitor(
        wm_platform::Display::from_raw_handle_for_test(other_props.handle),
        other_props,
        &mut state,
      )
      .expect("attach second monitor");
      let other_workspace = Workspace::new(
        WorkspaceConfig {
          name: format!("other-monitor-{shown_on_top}"),
          display_name: None,
          bind_to_monitor: None,
          keep_alive: true,
        },
        GapsConfig::default(),
        TilingDirection::Horizontal,
      );
      attach_container(
        &other_workspace.clone().into(),
        &other_monitor.into(),
        None,
      )
      .expect("attach other workspace");

      let fullscreen_native = crate::test_utils::TestNativeWindow::new();
      let tiled_native = crate::test_utils::TestNativeWindow::new();
      let floating_native = crate::test_utils::TestNativeWindow::new();
      let other_native = crate::test_utils::TestNativeWindow::new();
      let ignored = crate::test_utils::TestNativeWindow::new();
      let unknown = crate::test_utils::TestNativeWindow::new();

      let properties = |title: &str| NativeWindowProperties {
        title: title.into(),
        class_name: "test".into(),
        process_name: "test".into(),
        process_path: None,
        frame: Rect::from_xy(-32_000, -32_000, 160, 100),
        is_minimized: false,
        is_maximized: false,
        is_resizable: true,
        shadow_borders: RectDelta::zero(),
      };
      let placement = Rect::from_xy(-32_000, -32_000, 160, 100);
      let fullscreen = NonTilingWindow::new(
        None,
        fullscreen_native.native().clone(),
        properties("fullscreen"),
        WindowState::Fullscreen(FullscreenStateConfig {
          maximized: false,
          shown_on_top,
        }),
        Some(WindowState::Tiling),
        RectDelta::zero(),
        None,
        placement.clone(),
        false,
        Vec::new(),
        None,
      );
      let tiled = TilingWindow::new(
        None,
        tiled_native.native().clone(),
        properties("tiled"),
        None,
        RectDelta::zero(),
        placement.clone(),
        false,
        GapsConfig::default(),
        Vec::new(),
        None,
      );
      let floating = NonTilingWindow::new(
        None,
        floating_native.native().clone(),
        properties("floating"),
        WindowState::Floating(FloatingStateConfig::default()),
        Some(WindowState::Tiling),
        RectDelta::zero(),
        None,
        placement.clone(),
        false,
        Vec::new(),
        None,
      );
      let other = TilingWindow::new(
        None,
        other_native.native().clone(),
        properties("other-monitor"),
        None,
        RectDelta::zero(),
        placement,
        false,
        GapsConfig::default(),
        Vec::new(),
        None,
      );
      attach_container(
        &fullscreen.clone().into(),
        &workspace.clone().into(),
        None,
      )
      .expect("attach fullscreen");
      attach_container(
        &tiled.clone().into(),
        &workspace.clone().into(),
        None,
      )
      .expect("attach tiled");
      attach_container(
        &floating.clone().into(),
        &workspace.clone().into(),
        None,
      )
      .expect("attach floating");
      attach_container(
        &other.clone().into(),
        &other_workspace.into(),
        None,
      )
      .expect("attach other monitor window");
      set_focused_descendant(&fullscreen.clone().into(), None);
      state.ignored_windows.push(ignored.native().clone());
      state.pending_sync.clear();

      let config_path = std::env::temp_dir().join(format!(
        "glazewm-fullscreen-focus-{shown_on_top}-{}.yaml",
        uuid::Uuid::new_v4()
      ));
      let mut config =
        UserConfig::new(Some(config_path)).expect("test config");
      config.value.general.cursor_jump.enabled = false;
      for effect in [
        &mut config.value.window_effects.focused_window,
        &mut config.value.window_effects.other_windows,
      ] {
        effect.border.enabled = false;
        effect.hide_title_bar.enabled = false;
        effect.corner_style.enabled = false;
        effect.transparency.enabled = false;
      }

      // Super+F has already marked the shell and, when requested, raised
      // the window above ordinary topmost bars.
      fullscreen
        .native()
        .mark_fullscreen(true)
        .expect("seed shell fullscreen");
      if shown_on_top {
        fullscreen
          .native()
          .set_z_order(&WindowZOrder::TopMost)
          .expect("seed topmost");
      }
      let frame = fullscreen
        .native()
        .debug_info()
        .frame
        .expect("fullscreen frame");

      Self {
        state,
        config,
        workspace_name: workspace.config().name,
        fullscreen,
        tiled,
        floating,
        other,
        ignored,
        unknown,
        frame,
        shown_on_top,
        _natives: vec![
          fullscreen_native,
          tiled_native,
          floating_native,
          other_native,
        ],
        _event_loop: event_loop,
      }
    }

    fn focus(&mut self, native: &wm_platform::NativeWindow, label: &str) {
      self.state.set_focused_window_for_test(Some(native.clone()));
      clear_fullscreen_mark_log();
      handle_window_focused(
        native,
        None,
        &mut self.state,
        &mut self.config,
      )
      .unwrap_or_else(|err| panic!("{label}: {err}"));
      assert!(
        !self.state.pending_sync.needs_focus_update(),
        "{label}: alt-tab must not queue a focus steal"
      );
      platform_sync(&mut self.state, &self.config)
        .unwrap_or_else(|err| panic!("{label} sync: {err}"));
    }

    fn assert_fullscreen_preserved(&self, label: &str) {
      assert_eq!(
        self.fullscreen.state(),
        WindowState::Fullscreen(wm_common::FullscreenStateConfig {
          maximized: false,
          shown_on_top: self.shown_on_top,
        }),
        "{label}: fullscreen state must stay put"
      );
      assert_eq!(
        self.fullscreen.native().debug_info().frame,
        Some(self.frame.clone()),
        "{label}: fullscreen geometry must stay put"
      );
      assert!(
        self
          .state
          .workspace_by_name(&self.workspace_name)
          .expect("workspace")
          .is_displayed(),
        "{label}: fullscreen workspace must stay displayed"
      );
      let stack = self
        .state
        .normal_z_order_for_workspace(
          self
            .state
            .workspace_by_name(&self.workspace_name)
            .expect("workspace")
            .id(),
        )
        .unwrap_or_default();
      assert!(
        !stack.contains(&self.fullscreen.native().id()),
        "{label}: fullscreen stays outside the normal band: {stack:?}"
      );
    }

    fn assert_released(&self, label: &str) {
      let marks = fullscreen_mark_values(self.fullscreen.native().id().0);
      assert!(
        marks == [false],
        "{label}: unfocused fullscreen must be unmarked, log={marks:?} raw={:?}",
        FULLSCREEN_FOCUS_LOG.lock().expect("mark log")
      );
      assert_ne!(
        self.fullscreen.native().debug_info().is_topmost,
        Some(true),
        "{label}: unfocused fullscreen must not stay topmost"
      );
      self.assert_fullscreen_preserved(label);
    }

    fn assert_engaged(&self, label: &str) {
      let marks = fullscreen_mark_values(self.fullscreen.native().id().0);
      assert!(
        marks == [true],
        "{label}: focused fullscreen must be shell-marked, log={marks:?} raw={:?}",
        FULLSCREEN_FOCUS_LOG.lock().expect("mark log")
      );
      assert_eq!(
        self.fullscreen.native().debug_info().is_topmost,
        Some(self.shown_on_top),
        "{label}: topmost follows shown_on_top while focused"
      );
      self.assert_fullscreen_preserved(label);
      assert_eq!(
        self.state.focused_container().expect("focus").id(),
        self.fullscreen.id()
      );
    }
  }

  #[test]
  #[allow(clippy::too_many_lines)]
  fn managed_fullscreen_alt_tab_releases_topmost_and_shell_mark() {
    let _test_guard = lock_fullscreen_test();
    for shown_on_top in [false, true] {
      wm_platform::set_native_op_logger(record_fullscreen_focus_op);
      let mut fixture = FullscreenFocusFixture::new(shown_on_top);
      let tag = if shown_on_top {
        "shown_on_top"
      } else {
        "not_shown_on_top"
      };
      let tiled = fixture.tiled.native().clone();
      let floating = fixture.floating.native().clone();
      let other = fixture.other.native().clone();
      let ignored = fixture.ignored.native().clone();
      let unknown = fixture.unknown.native().clone();
      let fullscreen = fixture.fullscreen.native().clone();
      let fullscreen_id = fixture.fullscreen.id();
      let tiled_id = fixture.tiled.id();
      let floating_id = fixture.floating.id();
      let other_id = fixture.other.id();

      let transitions = [
        ("tiled", &tiled, Some(tiled_id)),
        ("floating", &floating, Some(floating_id)),
        ("ignored", &ignored, None),
        ("unknown", &unknown, None),
        ("other-monitor", &other, Some(other_id)),
        ("tiled-again", &tiled, Some(tiled_id)),
      ];
      for (name, native, focused_id) in transitions {
        let away = format!("{tag} {name} away");
        fixture.focus(native, &away);
        fixture.assert_released(&away);
        let logical_focus =
          fixture.state.focused_container().expect("focus").id();
        assert_eq!(
          logical_focus,
          focused_id.unwrap_or(fullscreen_id),
          "{away}: logical focus"
        );
        if name == "other-monitor" {
          assert_ne!(
            fixture
              .state
              .focused_container()
              .expect("focus")
              .workspace()
              .expect("workspace")
              .config()
              .name,
            fixture.workspace_name,
            "{away}: focus moved to the other monitor"
          );
        }
        if name == "tiled" {
          let stack = fixture
            .state
            .normal_z_order_for_workspace(
              fixture
                .state
                .workspace_by_name(&fixture.workspace_name)
                .expect("workspace")
                .id(),
            )
            .expect("normal band after tiled focus");
          assert!(
            stack.contains(&tiled.id()),
            "{away}: tiled window stays in the normal band: {stack:?}"
          );
        }

        let back = format!("{tag} {name} back");
        fixture.focus(&fullscreen, &back);
        fixture.assert_engaged(&back);
      }
    }
  }

  /// P4V-shaped fullscreen parent, unowned floating diff, and a tiled
  /// peer.
  ///
  /// The diff has no Win32 owner, matching a separate-process tool.
  /// Closing it must restore logical focus, native foreground,
  /// fullscreen state, geometry, and the shell mark without pulling
  /// fullscreen into the normal band.
  #[test]
  #[allow(clippy::too_many_lines)]
  fn unowned_diff_close_restores_fullscreen_parent() {
    use crate::{
      commands::{
        container::set_focused_descendant, window::unmanage_window_at,
      },
      wm_state::{arrange_fullscreen_diff_scene, FullscreenDiffOptions},
    };

    let _test_guard = lock_fullscreen_test();
    for shown_on_top in [false, true] {
      for foreground_first in [false, true] {
        wm_platform::set_native_op_logger(record_fullscreen_focus_op);
        let (event_loop, dispatcher) =
          EventLoop::new().expect("event loop");
        let (event_tx, _event_rx) = tokio::sync::mpsc::unbounded_channel();
        let (exit_tx, _exit_rx) = tokio::sync::mpsc::unbounded_channel();
        let mut state =
          crate::wm_state::WmState::new(dispatcher, event_tx, exit_tx);
        let scene = arrange_fullscreen_diff_scene(
          &mut state,
          FullscreenDiffOptions {
            shown_on_top,
            parent_minimized: false,
          },
        );
        let _event_loop = event_loop;
        let config_path = std::env::temp_dir().join(format!(
          "glazewm-bug3-diff-{}-{}-{}.yaml",
          shown_on_top,
          foreground_first,
          uuid::Uuid::new_v4()
        ));
        let mut config =
          UserConfig::new(Some(config_path)).expect("test config");
        config.value.general.cursor_jump.enabled = false;
        for effect in [
          &mut config.value.window_effects.focused_window,
          &mut config.value.window_effects.other_windows,
        ] {
          effect.border.enabled = false;
          effect.hide_title_bar.enabled = false;
          effect.corner_style.enabled = false;
          effect.transparency.enabled = false;
        }

        let label = format!(
          "shown_on_top={shown_on_top} foreground_first={foreground_first}"
        );
        set_focused_descendant(&scene.fullscreen.clone().into(), None);
        state.pending_sync.clear();
        state.set_focused_window_for_test(Some(
          scene.fullscreen.native().clone(),
        ));
        clear_fullscreen_mark_log();
        platform_sync(&mut state, &config).expect("engage fullscreen");
        assert_eq!(
          scene.fullscreen.state(),
          WindowState::Fullscreen(wm_common::FullscreenStateConfig {
            maximized: false,
            shown_on_top,
          }),
          "{label}: parent stays fullscreen"
        );
        let frame =
          scene.fullscreen.native().debug_info().frame.expect("frame");

        state
          .set_focused_window_for_test(Some(scene.diff.native().clone()));
        clear_fullscreen_mark_log();
        handle_window_focused(
          &scene.diff.native(),
          Some(4_000),
          &mut state,
          &mut config,
        )
        .expect("focus diff");
        platform_sync(&mut state, &config).expect("sync diff focus");
        assert_eq!(
          fullscreen_mark_values(scene.fullscreen.native().id().0),
          vec![false],
          "{label}: opening the diff releases the shell mark"
        );
        assert_ne!(
          scene.fullscreen.native().debug_info().is_topmost,
          Some(true),
          "{label}: unfocused fullscreen is not topmost"
        );

        let tick = 4_100;
        if foreground_first {
          state.set_focused_window_for_test(Some(
            scene.tiled.native().clone(),
          ));
          handle_window_focused(
            &scene.tiled.native(),
            Some(tick),
            &mut state,
            &mut config,
          )
          .expect("os foreground");
        }
        let frame_before_close = scene
          .fullscreen
          .native()
          .debug_info()
          .frame
          .expect("frame before close");
        assert_eq!(frame_before_close, frame, "{label}: frame drifted");

        state.set_focused_window_for_test(None);
        clear_fullscreen_mark_log();
        unmanage_window_at(
          scene.diff.clone().into(),
          Some(tick),
          &mut state,
        )
        .expect("close diff");
        platform_sync(&mut state, &config).expect("restore parent");

        assert_eq!(
          state.focused_container().expect("focus").id(),
          scene.fullscreen.id(),
          "{label}: logical focus returns to the fullscreen parent"
        );
        assert_eq!(
          scene.fullscreen.state(),
          WindowState::Fullscreen(wm_common::FullscreenStateConfig {
            maximized: false,
            shown_on_top,
          }),
          "{label}: fullscreen state is retained"
        );
        assert_eq!(
          scene.fullscreen.native().debug_info().frame,
          Some(frame.clone()),
          "{label}: fullscreen geometry is retained"
        );
        assert_eq!(
          fullscreen_mark_values(scene.fullscreen.native().id().0),
          vec![true],
          "{label}: shell mark is restored, log={:?}",
          FULLSCREEN_FOCUS_LOG.lock().expect("mark log")
        );
        assert_eq!(
          scene.fullscreen.native().debug_info().is_topmost,
          Some(shown_on_top),
          "{label}: topmost follows shown_on_top once focused"
        );
        let workspace_id = scene.workspace.id();
        let stack = state
          .normal_z_order_for_workspace(workspace_id)
          .unwrap_or_default();
        assert!(
          !stack.contains(&scene.fullscreen.native().id()),
          "{label}: fullscreen stays outside the normal band: {stack:?}"
        );
        assert!(
          !stack.contains(&scene.diff.native().id()),
          "{label}: closed diff leaves the normal band: {stack:?}"
        );
        assert_eq!(
          scene.diff.native().debug_info().owner_handle,
          None,
          "{label}: diff stayed unowned"
        );
      }
    }
  }

  fn gw_top_to_bottom(targets: &[isize]) -> Vec<isize> {
    use windows::Win32::UI::WindowsAndMessaging::{
      GetTopWindow, GetWindow, GW_HWNDNEXT,
    };

    let mut order = Vec::new();
    let mut hwnd = unsafe { GetTopWindow(None) };
    let mut guard = 0usize;
    while hwnd.0 != 0 && guard < 10_000 {
      if targets.contains(&hwnd.0) {
        order.push(hwnd.0);
      }
      hwnd = unsafe { GetWindow(hwnd, GW_HWNDNEXT) };
      guard = guard.saturating_add(1);
    }
    order
  }

  fn assert_above(
    order: &[isize],
    above: isize,
    below: isize,
    label: &str,
  ) {
    let above_at = order.iter().position(|hwnd| *hwnd == above);
    let below_at = order.iter().position(|hwnd| *hwnd == below);
    assert!(
      above_at.is_some_and(|above_at| {
        below_at.is_some_and(|below_at| above_at < below_at)
      }),
      "{label}: {above:#x} should be strictly above {below:#x} in {order:?}"
    );
  }

  /// Visible, uncloaked `Progman` / `WorkerW` / `GetShellWindow` handles.
  fn wallpaper_hwnds() -> Vec<isize> {
    use windows::Win32::{
      Foundation::HWND,
      Graphics::Dwm::{DwmGetWindowAttribute, DWMWA_CLOAKED},
      UI::WindowsAndMessaging::{
        GetClassNameW, GetShellWindow, GetTopWindow, GetWindow,
        GetWindowLongPtrW, IsWindowVisible, GWL_EXSTYLE, GW_HWNDNEXT,
        WS_EX_TOPMOST,
      },
    };

    fn class_name(hwnd: HWND) -> String {
      let mut buffer = [0u16; 64];
      let length = unsafe { GetClassNameW(hwnd, &mut buffer) };
      let Ok(length) = usize::try_from(length) else {
        return String::new();
      };
      if length == 0 {
        return String::new();
      }
      String::from_utf16_lossy(&buffer[..length])
    }

    fn is_topmost(hwnd: HWND) -> bool {
      let style = unsafe { GetWindowLongPtrW(hwnd, GWL_EXSTYLE) };
      let topmost = isize::try_from(WS_EX_TOPMOST.0).unwrap_or_default();
      (style & topmost) != 0
    }

    fn is_cloaked(hwnd: HWND) -> bool {
      let mut cloaked = 0u32;
      let size = u32::try_from(std::mem::size_of::<u32>()).unwrap_or(4);
      let hr = unsafe {
        DwmGetWindowAttribute(
          hwnd,
          DWMWA_CLOAKED,
          std::ptr::from_mut(&mut cloaked).cast(),
          size,
        )
      };
      hr.is_err() || cloaked != 0
    }

    fn is_wallpaper(hwnd: HWND) -> bool {
      if hwnd.0 == 0 || is_topmost(hwnd) {
        return false;
      }
      let is_shell_or_class = hwnd == unsafe { GetShellWindow() }
        || matches!(class_name(hwnd).as_str(), "Progman" | "WorkerW");
      if !is_shell_or_class {
        return false;
      }
      unsafe { IsWindowVisible(hwnd) }.as_bool() && !is_cloaked(hwnd)
    }

    let mut found = Vec::new();
    let shell = unsafe { GetShellWindow() };
    if is_wallpaper(shell) {
      found.push(shell.0);
    }
    let mut hwnd = unsafe { GetTopWindow(None) };
    let mut guard = 0usize;
    while hwnd.0 != 0 && guard < 10_000 {
      if is_wallpaper(hwnd) {
        found.push(hwnd.0);
      }
      hwnd = unsafe { GetWindow(hwnd, GW_HWNDNEXT) };
      guard = guard.saturating_add(1);
    }
    found.sort_unstable();
    found.dedup();
    found
  }

  fn assert_fullscreen_above_wallpaper(fullscreen: isize, label: &str) {
    let wallpaper = wallpaper_hwnds();
    if wallpaper.is_empty() {
      return;
    }
    let mut targets = wallpaper.clone();
    targets.push(fullscreen);
    let order = gw_top_to_bottom(&targets);
    for shell in wallpaper {
      if order.contains(&shell) {
        assert_above(order.as_slice(), fullscreen, shell, label);
      }
    }
  }

  fn drain_replay(runtime: &tokio::runtime::Runtime) {
    use windows::Win32::UI::WindowsAndMessaging::{
      DispatchMessageW, PeekMessageW, TranslateMessage, MSG, PM_REMOVE,
    };

    std::thread::sleep(std::time::Duration::from_millis(30));
    runtime.block_on(async {
      tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    });
    let mut message = MSG::default();
    for _ in 0..100 {
      let found =
        unsafe { PeekMessageW(&raw mut message, None, 0, 0, PM_REMOVE) };
      if !found.as_bool() {
        break;
      }
      unsafe {
        TranslateMessage(&raw const message);
        DispatchMessageW(&raw const message);
      }
    }
  }

  #[test]
  #[allow(clippy::too_many_lines)]
  fn unfocused_shown_on_top_fullscreen_stays_below_focus_and_docked_bar() {
    use std::sync::atomic::{AtomicU64, Ordering};

    use tokio::sync::mpsc;
    use windows::{
      core::PCWSTR,
      Win32::{
        Foundation::{HWND, LPARAM, LRESULT, WPARAM},
        UI::WindowsAndMessaging::{
          CreateWindowExW, DefWindowProcW, DestroyWindow, RegisterClassW,
          SetWindowPos, UnregisterClassW, HWND_TOP, SWP_NOACTIVATE,
          SWP_NOMOVE, SWP_NOSIZE, WNDCLASSW, WS_EX_NOACTIVATE,
          WS_EX_TOOLWINDOW, WS_POPUP, WS_VISIBLE,
        },
      },
    };
    use wm_common::{
      FullscreenStateConfig, GapsConfig, TilingDirection, WorkspaceConfig,
    };
    use wm_platform::{
      NativeWindow, NativeWindowWindowsExt, RectDelta, WindowZOrder,
    };

    use crate::{
      commands::{
        container::{attach_container, set_focused_descendant},
        monitor::add_monitor,
      },
      models::{
        NativeMonitorProperties, NativeWindowProperties, NonTilingWindow,
        TilingWindow, WindowContainer, Workspace,
      },
    };

    static NEXT_CLASS: AtomicU64 = AtomicU64::new(1);

    unsafe extern "system" fn wnd_proc(
      hwnd: HWND,
      msg: u32,
      wparam: WPARAM,
      lparam: LPARAM,
    ) -> LRESULT {
      DefWindowProcW(hwnd, msg, wparam, lparam)
    }

    struct OnScreenWindow {
      hwnd: HWND,
      class_name: Vec<u16>,
      native: NativeWindow,
    }

    impl OnScreenWindow {
      fn new(name: &str, rect: &Rect) -> Self {
        let id = NEXT_CLASS.fetch_add(1, Ordering::Relaxed);
        let class =
          format!("GlazeWmFsZOrder-{name}-{}-{id}", std::process::id());
        let class_name =
          class.encode_utf16().chain(Some(0)).collect::<Vec<_>>();
        let wc = WNDCLASSW {
          lpfnWndProc: Some(wnd_proc),
          lpszClassName: PCWSTR(class_name.as_ptr()),
          ..Default::default()
        };
        assert_ne!(unsafe { RegisterClassW(&raw const wc) }, 0, "{name}");
        let title = name.encode_utf16().chain(Some(0)).collect::<Vec<_>>();
        let hwnd = unsafe {
          CreateWindowExW(
            WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW,
            PCWSTR(class_name.as_ptr()),
            PCWSTR(title.as_ptr()),
            WS_POPUP | WS_VISIBLE,
            rect.left,
            rect.top,
            rect.width(),
            rect.height(),
            None,
            None,
            None,
            None,
          )
        };
        assert_ne!(hwnd.0, 0, "{name}");
        Self {
          hwnd,
          class_name,
          native: NativeWindow::from_handle(hwnd.0),
        }
      }
    }

    impl Drop for OnScreenWindow {
      fn drop(&mut self) {
        unsafe {
          let _ = DestroyWindow(self.hwnd);
          let _ = UnregisterClassW(PCWSTR(self.class_name.as_ptr()), None);
        }
      }
    }

    let _test_guard = lock_fullscreen_test();
    let runtime = tokio::runtime::Builder::new_current_thread()
      .enable_all()
      .build()
      .expect("runtime");
    let (event_loop, dispatcher) = EventLoop::new().expect("event loop");
    let _event_loop = event_loop;
    let (event_tx, _event_rx) = mpsc::unbounded_channel();
    let (exit_tx, _exit_rx) = mpsc::unbounded_channel();
    let mut state =
      crate::wm_state::WmState::new(dispatcher, event_tx, exit_tx);
    let display = state
      .dispatcher
      .sorted_displays()
      .expect("displays")
      .into_iter()
      .next()
      .expect("display");
    let mut monitor_properties =
      NativeMonitorProperties::try_from(&display).expect("monitor");
    let bounds = monitor_properties.bounds.clone();
    let bar_height = 26;
    monitor_properties.working_area = Rect::from_ltrb(
      bounds.left,
      bounds.top + bar_height,
      bounds.right,
      bounds.bottom,
    );
    let monitor = add_monitor(display, monitor_properties, &mut state)
      .expect("monitor");
    let workspace = Workspace::new(
      WorkspaceConfig {
        name: "fullscreen-z-order".into(),
        display_name: None,
        bind_to_monitor: None,
        keep_alive: true,
      },
      GapsConfig::default(),
      TilingDirection::Horizontal,
    );
    attach_container(&workspace.clone().into(), &monitor.into(), None)
      .expect("workspace");

    let bar_rect =
      Rect::from_xy(bounds.left, bounds.top, bounds.width(), bar_height);
    let tiled_rect = Rect::from_ltrb(
      bounds.left,
      bounds.top + bar_height,
      bounds.left + (bounds.width() / 2).max(80),
      bounds.bottom,
    );
    let bar = OnScreenWindow::new("dock", &bar_rect);
    let tiled_win = OnScreenWindow::new("tiled", &tiled_rect);
    let fullscreen_win = OnScreenWindow::new("fullscreen", &bounds);
    let properties = |title: &str, frame: Rect| NativeWindowProperties {
      title: title.into(),
      class_name: "test".into(),
      process_name: "test".into(),
      process_path: None,
      frame,
      is_minimized: false,
      is_maximized: false,
      is_resizable: true,
      shadow_borders: RectDelta::zero(),
    };
    let tiled = TilingWindow::new(
      None,
      tiled_win.native.clone(),
      properties("tiled", tiled_rect.clone()),
      None,
      RectDelta::zero(),
      tiled_rect,
      false,
      GapsConfig::default(),
      Vec::new(),
      None,
    );
    let fullscreen = NonTilingWindow::new(
      None,
      fullscreen_win.native.clone(),
      properties("fullscreen", bounds.clone()),
      WindowState::Fullscreen(FullscreenStateConfig {
        maximized: false,
        shown_on_top: true,
      }),
      Some(WindowState::Tiling),
      RectDelta::zero(),
      None,
      bounds.clone(),
      false,
      Vec::new(),
      None,
    );
    attach_container(
      &fullscreen.clone().into(),
      &workspace.clone().into(),
      None,
    )
    .expect("fullscreen");
    attach_container(&tiled.clone().into(), &workspace.into(), None)
      .expect("tiled");
    set_focused_descendant(&fullscreen.clone().into(), None);
    set_focused_descendant(&tiled.clone().into(), None);
    unsafe {
      let flags = SWP_NOACTIVATE | SWP_NOMOVE | SWP_NOSIZE;
      let _ = SetWindowPos(bar.hwnd, HWND_TOP, 0, 0, 0, 0, flags);
      let _ = SetWindowPos(tiled_win.hwnd, HWND_TOP, 0, 0, 0, 0, flags);
    }

    let targets = [bar.hwnd.0, tiled_win.hwnd.0, fullscreen_win.hwnd.0];
    {
      let _guard = runtime.enter();
      state
        .set_focused_window_for_test(Some(fullscreen_win.native.clone()));
      sync_fullscreen_focus_policy(&mut state);
      assert_eq!(
        fullscreen_win.native.debug_info().is_topmost,
        Some(true),
        "focus gain promotes shown_on_top fullscreen"
      );
      state.set_focused_window_for_test(Some(tiled_win.native.clone()));
      sync_fullscreen_focus_policy(&mut state);
    }
    drain_replay(&runtime);
    assert_ne!(
      fullscreen_win.native.debug_info().is_topmost,
      Some(true),
      "focus loss must not leave a replay restoring WS_EX_TOPMOST"
    );
    let order = gw_top_to_bottom(&targets);
    assert_above(
      order.as_slice(),
      tiled_win.hwnd.0,
      fullscreen_win.hwnd.0,
      "focused",
    );
    assert_above(
      order.as_slice(),
      bar.hwnd.0,
      fullscreen_win.hwnd.0,
      "docked bar",
    );
    assert_fullscreen_above_wallpaper(
      fullscreen_win.hwnd.0,
      "above wallpaper after focus loss",
    );

    // Re-enter focus-gain through the real policy (`mark_fullscreen(true)`
    // + `promote_fullscreen_topmost`) so Windows shell does not hold a
    // stale unmark against the monitor-sized HWND, then move focus back to
    // the tiled window before redraw runs.
    state.set_focused_window_for_test(Some(fullscreen_win.native.clone()));
    sync_fullscreen_focus_policy(&mut state);
    assert_eq!(
      fullscreen_win.native.debug_info().is_topmost,
      Some(true),
      "redraw starts while the unfocused fullscreen is still topmost; info={:?}",
      fullscreen_win.native.debug_info()
    );
    state.set_focused_window_for_test(Some(tiled_win.native.clone()));
    let config_path = std::env::temp_dir()
      .join(format!("glazewm-fs-zorder-{}.yaml", uuid::Uuid::new_v4()));
    let mut config = UserConfig::new(Some(config_path)).expect("config");
    config.value.general.cursor_jump.enabled = false;
    // Tool windows have no immersive application view, so cloaking
    // fails. Hide still runs the same `SetWindowPos` z-order flags.
    config.value.general.hide_method = HideMethod::Hide;
    let fullscreen_container: WindowContainer = fullscreen.clone().into();
    reposition_window(
      &fullscreen_container,
      HideCorner::BottomRight,
      &WindowZOrder::Normal,
      true,
      false,
      false,
      &config,
    )
    .expect("redraw unfocused fullscreen");
    state.set_focused_window_for_test(Some(tiled_win.native.clone()));
    sync_fullscreen_focus_policy(&mut state);
    drain_replay(&runtime);
    assert_ne!(
      fullscreen_win.native.debug_info().is_topmost,
      Some(true),
      "policy demotes after the redraw"
    );
    let order = gw_top_to_bottom(&targets);
    assert_above(
      order.as_slice(),
      tiled_win.hwnd.0,
      fullscreen_win.hwnd.0,
      "focused after redraw",
    );
    assert_above(
      order.as_slice(),
      bar.hwnd.0,
      fullscreen_win.hwnd.0,
      "docked bar after redraw",
    );
    assert_fullscreen_above_wallpaper(
      fullscreen_win.hwnd.0,
      "above wallpaper after redraw",
    );
    drain_replay(&runtime);
    assert_ne!(
      fullscreen_win.native.debug_info().is_topmost,
      Some(true),
      "redraw must not replay WS_EX_TOPMOST"
    );
    let order = gw_top_to_bottom(&targets);
    assert_above(
      order.as_slice(),
      tiled_win.hwnd.0,
      fullscreen_win.hwnd.0,
      "focused after redraw settled",
    );
    assert_above(
      order.as_slice(),
      bar.hwnd.0,
      fullscreen_win.hwnd.0,
      "docked bar after redraw settled",
    );
    assert_fullscreen_above_wallpaper(
      fullscreen_win.hwnd.0,
      "above wallpaper after redraw settled",
    );
  }
}

#[allow(clippy::too_many_lines)] // The display transition and Win32
                                 // geometry path stay together.
fn reposition_window(
  window: &WindowContainer,
  hide_corner: HideCorner,
  // LINT: `z_order` is only used on Windows.
  #[cfg_attr(not(target_os = "windows"), allow(unused_variables))]
  z_order: &WindowZOrder,
  is_visible: bool,
  is_show_desktop_minimized: bool,
  #[cfg_attr(not(target_os = "windows"), allow(unused_variables))]
  preserve_z_order: bool,
  config: &UserConfig,
) -> anyhow::Result<()> {
  #[cfg(target_os = "windows")]
  if !window.native().identity_is_current() {
    return Ok(());
  }

  // Show Desktop minimizes windows natively without changing their WM tree
  // state. A redraw must not restore or reposition those windows, or the
  // next focus/layout sync would undo Show Desktop.
  if is_show_desktop_minimized {
    return Ok(());
  }

  let rect = window
    .to_rect()?
    .apply_delta(&window.total_border_delta()?, None);

  // For `HideMethod::PlaceInCorner`, we need to reposition hidden windows
  // to the corner of the monitor.
  if config.value.general.hide_method == HideMethod::PlaceInCorner
    && !is_visible
  {
    const VISIBLE_SLIVER: i32 = 1;

    let monitor_rect = window
      .monitor()
      .context("No monitor.")?
      .native_properties()
      .working_area;

    let frame = window.native_properties().frame;

    let position_y = monitor_rect.bottom - VISIBLE_SLIVER;
    let position_x = match hide_corner {
      HideCorner::BottomLeft => {
        monitor_rect.left + VISIBLE_SLIVER - frame.width()
      }
      HideCorner::BottomRight => monitor_rect.right - VISIBLE_SLIVER,
    };

    // Even though the window size is unchanged, `NativeWindow::set_frame`
    // is used instead of `NativeWindow::reposition` because the latter
    // resulted in occasional incorrect positionings on macOS.
    window.native().set_frame(&Rect::from_xy(
      position_x,
      position_y,
      frame.width(),
      frame.height(),
    ))?;

    return Ok(());
  }

  if window.active_drag().is_some() {
    window.native().resize(rect.width(), rect.height())?;
  } else {
    #[cfg(target_os = "macos")]
    window.native().set_frame(&rect)?;

    #[cfg(target_os = "windows")]
    {
      use wm_platform::{
        SWP_ASYNCWINDOWPOS, SWP_FRAMECHANGED, SWP_NOACTIVATE,
        SWP_NOCOPYBITS, SWP_NOSENDCHANGING, WS_MAXIMIZEBOX,
      };

      // Restore window if it's minimized/maximized and shouldn't be. This
      // is needed to be able to move and resize it.
      let should_restore = match &window.state() {
        // Need to restore window if transitioning from maximized
        // fullscreen to non-maximized fullscreen.
        WindowState::Fullscreen(fullscreen) => {
          !fullscreen.maximized && window.native().is_maximized()?
        }
        // No need to restore window if it'll be minimized. Transitioning
        // from maximized to minimized works without having to
        // restore.
        WindowState::Minimized => false,
        _ => {
          window.native().is_minimized()?
            || window.native().is_maximized()?
        }
      };

      if should_restore {
        // Restoring to position has the same effect as `ShowWindow` with
        // `SW_RESTORE`, but doesn't cause a flicker.
        window.native().restore(Some(&rect))?;
      }

      let mut swp_flags = SWP_NOACTIVATE
        | SWP_NOCOPYBITS
        | SWP_NOSENDCHANGING
        | SWP_ASYNCWINDOWPOS;
      let needs_z_order_change = matches!(z_order, WindowZOrder::TopMost)
        || (window.native().debug_info().is_topmost == Some(true)
          && !preserve_z_order);
      // Unfocused `shown_on_top` fullscreen is still topmost until the
      // focus policy demotes it. `HWND_NOTOPMOST` would raise that
      // window above the focused window and any non-topmost docked bar.
      let defer_fullscreen_z_order = matches!(
        window.state(),
        WindowState::Fullscreen(config)
          if config.shown_on_top
            && !matches!(z_order, WindowZOrder::TopMost)
      );
      if preserve_z_order
        || !needs_z_order_change
        || defer_fullscreen_z_order
      {
        swp_flags |= SWP_NOZORDER;
      }

      match &window.state() {
        WindowState::Minimized => {
          if !window.native().is_minimized()? {
            window.native().minimize()?;
          }
        }
        WindowState::Fullscreen(fullscreen)
          if fullscreen.maximized
            && window.native().has_window_style(WS_MAXIMIZEBOX) =>
        {
          if !window.native().is_maximized()? {
            window.native().maximize()?;
          }

          window.native().set_window_pos(z_order, &rect, swp_flags)?;
        }
        _ => {
          swp_flags |= SWP_FRAMECHANGED;

          window.native().set_window_pos(z_order, &rect, swp_flags)?;

          // When there's a mismatch between the DPI of the monitor and the
          // window, the window might be sized incorrectly after the first
          // move. If we set the position twice, inconsistencies after the
          // first move are resolved.
          if window.has_pending_dpi_adjustment() {
            window.native().set_window_pos(z_order, &rect, swp_flags)?;
          }
        }
      }

      // Set visibility based on the hide method.
      //
      // An already-shown unfocused `shown_on_top` fullscreen window
      // must not be passed to `ShowWindow`. That call is asynchronous
      // and can be processed after the focus policy has placed the
      // window below the focused window and docked bars, which lifts
      // it back to the top of the normal band.
      let skip_redundant_show = defer_fullscreen_z_order
        && is_visible
        && window.native().is_visible().unwrap_or(false);
      if config.value.general.hide_method == HideMethod::Cloak {
        window.native().set_cloaked(!is_visible)?;
      } else if is_visible && !skip_redundant_show {
        window.native().show()?;
      } else if !is_visible {
        window.native().hide()?;
      }
    }
  }

  Ok(())
}

fn jump_cursor(
  focused_container: Container,
  state: &WmState,
  config: &UserConfig,
) -> anyhow::Result<()> {
  let cursor_jump = &config.value.general.cursor_jump;

  let jump_target = match cursor_jump.trigger {
    CursorJumpTrigger::WindowFocus => Some(focused_container),
    CursorJumpTrigger::MonitorFocus => {
      let target_monitor =
        focused_container.monitor().context("No monitor.")?;

      let cursor_monitor = state
        .dispatcher
        .cursor_position()
        .ok()
        .and_then(|pos| state.monitor_at_point(&pos));

      // Jump to the target monitor if the cursor is not already on it.
      cursor_monitor
        .filter(|monitor| monitor.id() != target_monitor.id())
        .map(|_| target_monitor.into())
    }
  };

  if let Some(jump_target) = jump_target {
    let center = jump_target.to_rect()?.center_point();

    if let Err(err) = state.dispatcher.set_cursor_position(&center) {
      tracing::warn!("Failed to set cursor position: {}", err);
    }
  }

  Ok(())
}

fn apply_window_effects(
  // LINT: `window` is only used on Windows.
  #[cfg_attr(not(target_os = "windows"), allow(unused_variables))]
  window: &WindowContainer,
  is_focused: bool,
  config: &UserConfig,
) {
  let window_effects = &config.value.window_effects;

  // LINT: `effect_config` is only used on Windows.
  #[cfg_attr(not(target_os = "windows"), allow(unused_variables))]
  let effect_config = if is_focused {
    &window_effects.focused_window
  } else {
    &window_effects.other_windows
  };

  // Skip if both focused + non-focused window effects are disabled.
  #[cfg(target_os = "windows")]
  if window_effects.focused_window.border.enabled
    || window_effects.other_windows.border.enabled
  {
    apply_border_effect(window, effect_config);
  }

  #[cfg(target_os = "windows")]
  if window_effects.focused_window.hide_title_bar.enabled
    || window_effects.other_windows.hide_title_bar.enabled
  {
    apply_hide_title_bar_effect(window, effect_config);
  }

  #[cfg(target_os = "windows")]
  if window_effects.focused_window.corner_style.enabled
    || window_effects.other_windows.corner_style.enabled
  {
    apply_corner_effect(window, effect_config);
  }

  #[cfg(target_os = "windows")]
  if window_effects.focused_window.transparency.enabled
    || window_effects.other_windows.transparency.enabled
  {
    apply_transparency_effect(window, effect_config);
  }
}

#[cfg(target_os = "windows")]
fn apply_border_effect(
  window: &WindowContainer,
  effect_config: &WindowEffectConfig,
) {
  let border_color = if effect_config.border.enabled {
    Some(&effect_config.border.color)
  } else {
    None
  };

  _ = window.native().set_border_color(border_color);

  let native = window.native().clone();
  let border_color = border_color.cloned();

  // Re-apply border color after a short delay to better handle
  // windows that change it themselves.
  tokio::task::spawn(async move {
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    _ = native.set_border_color(border_color.as_ref());
  });
}

#[cfg(target_os = "windows")]
fn apply_hide_title_bar_effect(
  window: &WindowContainer,
  effect_config: &WindowEffectConfig,
) {
  _ = window
    .native()
    .set_title_bar_visibility(!effect_config.hide_title_bar.enabled);
}

#[cfg(target_os = "windows")]
fn apply_corner_effect(
  window: &WindowContainer,
  effect_config: &WindowEffectConfig,
) {
  let corner_style = if effect_config.corner_style.enabled {
    &effect_config.corner_style.style
  } else {
    &CornerStyle::Default
  };

  _ = window.native().set_corner_style(corner_style);
}

#[cfg(target_os = "windows")]
fn apply_transparency_effect(
  window: &WindowContainer,
  effect_config: &WindowEffectConfig,
) {
  let transparency = if effect_config.transparency.enabled {
    &effect_config.transparency.opacity
  } else {
    // Reset the transparency to default.
    &OpacityValue::from_alpha(u8::MAX)
  };

  _ = window.native().set_transparency(transparency);
}
