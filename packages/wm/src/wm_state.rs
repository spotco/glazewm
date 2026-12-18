use std::{
  collections::{HashMap, HashSet, VecDeque},
  time::{Duration, Instant},
};

use anyhow::Context;
use tokio::sync::mpsc::{self};
use tracing::warn;
use uuid::Uuid;
use wm_common::{
  BindingModeConfig, HideCorner, LayoutSnapshot, TilingDirection,
  WindowState, WmEvent,
};
use wm_platform::{
  Direction, Dispatcher, Display, NativeWindow, Point, Rect, WindowId,
};
#[cfg(target_os = "windows")]
use wm_platform::{NativeWindowWindowsExt, OpacityValue};

#[cfg(target_os = "windows")]
use crate::normal_window_stack::{NormalWindowStack, StackOperation};
use crate::{
  commands::{
    container::set_focused_descendant,
    general::{platform_sync, LayoutHistory},
    monitor::{add_monitor, move_bounded_workspaces_to_new_monitor},
    window::{manage_window, unmanage_window},
  },
  deferred_drag_windows::{
    is_live_visible, is_native_in_movesize_loop, DeferredDragWindow,
    DeferredDragWindows,
  },
  diagnostic_history::{
    DiagnosticBody, DiagnosticHistory, DiagnosticRecord,
  },
  models::{
    Container, Monitor, NativeMonitorProperties, RootContainer,
    WindowContainer, Workspace, WorkspaceTarget,
  },
  pending_sync::PendingSync,
  traits::{CommonGetters, PositionGetters, WindowGetters},
  user_config::UserConfig,
};

pub(crate) const DEFAULT_GLOBAL_TILING_DIRECTION: TilingDirection =
  TilingDirection::Horizontal;

#[derive(Clone)]
struct LifecycleFocusRecovery {
  target: NativeWindow,
  expires_at: Instant,
  /// `dwEventTime` of the close, or the tick when recovery was armed.
  #[cfg(target_os = "windows")]
  armed_tick: u32,
  /// Normal-band window Windows activates when the closed window was
  /// foreground. A foreground event for this `HWND` in the close burst
  /// is not a user focus change.
  #[cfg(target_os = "windows")]
  os_successor: Option<WindowId>,
}

/// Last logical focus change, used to recognize an OS close fallback.
#[cfg(target_os = "windows")]
struct FocusHandoff {
  from_id: Uuid,
  to_id: Uuid,
  to_native: WindowId,
  event_time_ms: Option<u32>,
  /// Window behind `from` in focus order before the handoff.
  previous_mru: Option<Uuid>,
}

/// Result of treating a close as if the removed window were still focused.
#[cfg(target_os = "windows")]
pub(crate) struct CloseBurstRewrite {
  /// Previous focus to place ahead of the OS successor in MRU order.
  pub(crate) promote_mru: Option<Uuid>,
}

/// Hidden windows stamped with the foreground-event tick at the end of a
/// `platform_sync` that hid something.
///
/// The set includes windows that sync moved to `Hiding` and windows that
/// were already `Hidden` or `Hiding`. A cloak can foreground either one.
/// A later `EVENT_SYSTEM_FOREGROUND` for one of these windows, at or
/// before that tick, is the cloak echo. It is not a request to focus
/// that workspace.
#[cfg(target_os = "windows")]
struct HideEchoSuppression {
  native_ids: HashSet<WindowId>,
  sync_tick_ms: u32,
}

/// How early a foreground event may be, relative to the end of the hiding
/// sync, and still belong to that sync.
///
/// Events newer than the recorded tick are later activations. Those still
/// focus the hidden workspace.
#[cfg(target_os = "windows")]
pub(crate) const HIDE_ECHO_MAX_LEAD_MS: u32 = 5_000;

/// `dwEventTime` gap after a destroy that still belongs to that close.
///
/// Windows can foreground the z-order successor in the same gesture as
/// the destroy, or shortly after it. A foreground recorded strictly
/// before the destroy tick is a user focus and must be kept.
#[cfg(target_os = "windows")]
pub(crate) const OS_CLOSE_BURST_MS: u32 = 100;

#[allow(clippy::struct_excessive_bools)]
pub struct WmState {
  /// Root node of the container tree. Monitors are the children of the
  /// root node, followed by workspaces, then split containers/windows.
  pub root_container: RootContainer,

  pub dispatcher: Dispatcher,

  pub pending_sync: PendingSync,

  /// Name of the most recently focused workspace.
  ///
  /// Used for the `general.toggle_workspace_on_refocus` option on
  /// workspace focus.
  pub recent_workspace_name: Option<String>,

  /// The previously focused window that had focus effects applied.
  ///
  /// Used to efficiently update window effects by only removing focus
  /// effects from the previous window rather than all windows when focus
  /// changes.
  pub prev_effects_window: Option<WindowContainer>,

  /// Native window expected to receive focus from the current lifecycle
  /// recovery transaction. A matching event updates focus without
  /// implying a stacking activation.
  lifecycle_focus_recovery: Option<LifecycleFocusRecovery>,

  /// Latest logical focus handoff. See [`FocusHandoff`].
  #[cfg(target_os = "windows")]
  focus_handoff: Option<FocusHandoff>,

  /// Windows the in-progress sync has moved to `Hiding`.
  ///
  /// [`WmState::finish_hide_echo`] stamps this set. A sync that hides
  /// nothing leaves the previous stamp in place.
  #[cfg(target_os = "windows")]
  hide_echo_pending: HashSet<WindowId>,

  /// Latest completed hide echo. See [`HideEchoSuppression`].
  #[cfg(target_os = "windows")]
  hide_echo: Option<HideEchoSuppression>,

  /// Windows natively minimized by the active Show Desktop session. Their
  /// logical minimized transitions may temporarily simplify the live
  /// tree; the session snapshot restores the original topology
  /// afterward.
  show_desktop_minimized: HashSet<Uuid>,

  /// Last intended normal-window z-order for each workspace, top to
  /// bottom. This is transient native state, not layout state. It lets
  /// focus changes promote only the selected detached window while
  /// preserving the rest of the existing stack.
  #[cfg(target_os = "windows")]
  normal_z_order_by_workspace: HashMap<Uuid, NormalWindowStack>,
  #[cfg(not(target_os = "windows"))]
  normal_z_order_by_workspace: HashMap<Uuid, Vec<WindowId>>,

  /// Layout captured before Show Desktop temporarily minimizes managed
  /// windows. The snapshot is used to rebuild the exact tree after the
  /// last Show Desktop window is restored.
  show_desktop_snapshot: Option<LayoutSnapshot>,

  /// Configs of currently enabled binding modes.
  pub binding_modes: Vec<BindingModeConfig>,

  /// Windows that the WM should ignore. Windows can be added via the
  /// `ignore` command.
  pub ignored_windows: Vec<NativeWindow>,

  /// The next `platform_sync` must reconcile z-order even if an ignored
  /// window currently owns native foreground.
  ///
  /// Set for the initial load. A restart can leave Snipping Tool
  /// foreground and above the tiled group; the normal suspension would
  /// otherwise skip the repair.
  startup_z_order_pending: bool,

  /// Latest native foreground accepted by a focus event or focus sync.
  ///
  /// Fullscreen shell marking and `shown_on_top` z-order follow this
  /// window. It is cleared when focus is reset to the desktop.
  #[cfg(target_os = "windows")]
  native_foreground: Option<WindowId>,

  /// Last successful `mark_fullscreen` value for a managed window.
  ///
  /// Avoids repeating the shell call when focus changes among other
  /// windows. Entries are dropped when the window leaves the tree.
  #[cfg(target_os = "windows")]
  pub(crate) fullscreen_shell_marked: HashMap<WindowId, bool>,

  /// Ignored window that currently owns native foreground.
  ///
  /// Logical focus stays on the last managed container. While this is
  /// set, focus enforcement and normal z-order reconciliation are
  /// suspended so already-queued work cannot cover the ignored window.
  /// Cleared by the next non-ignored focus event, or when the OS
  /// foreground is a managed window or the desktop.
  pub ignored_native_foreground: Option<WindowId>,

  /// Test override for the OS foreground observation used while draining
  /// pending z-order work. Focus events are injected by tests, so they
  /// need an explicit matching native foreground observation when
  /// exercising the live `platform_sync` path.
  #[cfg(test)]
  test_focused_window: Option<NativeWindow>,

  /// Test override for primary mouse button pressed state so drag-window
  /// lifecycle tests do not inject real global mouse clicks on the host
  /// desktop.
  #[cfg(test)]
  test_primary_mouse_button_down: Option<bool>,

  /// WM-wide insertion / stack axis for directional moves (spotcobuild).
  pub global_tiling_direction: TilingDirection,

  /// Exact, bounded undo/redo history for structural tiling moves.
  pub layout_history: LayoutHistory,

  /// Bounded focus and z-order samples for a later state dump.
  diagnostic_history: DiagnosticHistory,

  /// Newly shown unmanaged windows whose management is deferred until an
  /// active drag gesture ends.
  deferred_drag_windows: DeferredDragWindows,

  /// Whether the WM is paused.
  pub is_paused: bool,

  /// Whether the OS focused window is the same as the WM focused window.
  pub is_focus_synced: bool,

  /// Whether the initial state has been populated.
  has_initialized: bool,

  /// Sender for emitting WM-related events.
  event_tx: mpsc::UnboundedSender<WmEvent>,

  /// Sender for gracefully shutting down the WM.
  exit_tx: mpsc::UnboundedSender<()>,
}

impl WmState {
  pub fn new(
    dispatcher: Dispatcher,
    event_tx: mpsc::UnboundedSender<WmEvent>,
    exit_tx: mpsc::UnboundedSender<()>,
  ) -> Self {
    Self {
      root_container: RootContainer::new(),
      dispatcher,
      pending_sync: PendingSync::default(),
      prev_effects_window: None,
      recent_workspace_name: None,
      lifecycle_focus_recovery: None,
      #[cfg(target_os = "windows")]
      focus_handoff: None,
      #[cfg(target_os = "windows")]
      hide_echo_pending: HashSet::new(),
      #[cfg(target_os = "windows")]
      hide_echo: None,
      show_desktop_minimized: HashSet::new(),
      normal_z_order_by_workspace: HashMap::new(),
      show_desktop_snapshot: None,
      binding_modes: Vec::new(),
      ignored_windows: Vec::new(),
      startup_z_order_pending: false,
      #[cfg(target_os = "windows")]
      native_foreground: None,
      #[cfg(target_os = "windows")]
      fullscreen_shell_marked: HashMap::new(),
      ignored_native_foreground: None,
      #[cfg(test)]
      test_focused_window: None,
      #[cfg(test)]
      test_primary_mouse_button_down: None,
      global_tiling_direction: DEFAULT_GLOBAL_TILING_DIRECTION,
      layout_history: LayoutHistory::default(),
      diagnostic_history: DiagnosticHistory::default(),
      deferred_drag_windows: DeferredDragWindows::default(),
      is_paused: false,
      is_focus_synced: false,
      has_initialized: false,
      event_tx,
      exit_tx,
    }
  }

  /// Populates the initial WM state by creating containers for all
  /// existing windows and monitors.
  pub fn populate(
    &mut self,
    config: &mut UserConfig,
  ) -> anyhow::Result<()> {
    // Get the originally focused window when the WM was started.
    let focused_window = self.dispatcher.focused_window().ok();

    // Create a monitor, and consequently a workspace, for each detected
    // native monitor.
    for native_display in self.dispatcher.sorted_displays()? {
      if let Ok(native_properties) =
        NativeMonitorProperties::try_from(&native_display)
      {
        let monitor =
          add_monitor(native_display, native_properties, self)?;
        move_bounded_workspaces_to_new_monitor(&monitor, self, config)?;
      }
    }

    // Manage windows in reverse z-order (bottom to top). This helps to
    // preserve the original stacking order.
    for native_window in
      self.dispatcher.visible_windows()?.into_iter().rev()
    {
      let nearest_workspace = self
        .nearest_monitor(&native_window)
        .and_then(|m| m.displayed_workspace());

      if let Some(workspace) = nearest_workspace {
        manage_window(
          native_window,
          Some(workspace.into()),
          self,
          config,
        )?;
      }
    }

    let container_to_focus = focused_window
      .and_then(|focused_window| {
        self.window_from_native(&focused_window).map(Into::into)
      })
      .or_else(|| self.windows().pop().map(Into::into))
      .or_else(|| self.workspaces().pop().map(Into::into))
      .context("Failed to get container to focus.")?;

    set_focused_descendant(&container_to_focus, None);
    self.is_focus_synced = true;

    self
      .pending_sync
      .queue_focus_change()
      .queue_all_effects_update();

    for workspace in self.workspaces() {
      self.pending_sync.queue_workspace_to_reorder(workspace);
    }

    self.startup_z_order_pending = true;
    platform_sync(self, config)?;
    crate::commands::general::layout_debug_log(
      "startup: z-order reconciled after initial window load",
    );
    self.has_initialized = true;

    Ok(())
  }

  pub fn monitors(&self) -> Vec<Monitor> {
    self.root_container.monitors()
  }

  pub fn workspaces(&self) -> Vec<Workspace> {
    self
      .monitors()
      .iter()
      .flat_map(Monitor::workspaces)
      .collect()
  }

  /// Gets workspaces sorted by their position in the user config.
  pub fn sorted_workspaces(&self, config: &UserConfig) -> Vec<Workspace> {
    let mut workspaces = self.workspaces();
    config.sort_workspaces(&mut workspaces);
    workspaces
  }

  pub fn windows(&self) -> Vec<WindowContainer> {
    self
      .root_container
      .descendants()
      .filter_map(|container| container.try_into().ok())
      .collect()
  }

  /// Gets the monitor that encompasses the largest portion of a given
  /// window.
  ///
  /// Defaults to the first monitor if the nearest monitor is invalid.
  pub fn nearest_monitor(
    &self,
    native_window: &NativeWindow,
  ) -> Option<Monitor> {
    self
      .monitor_from_native(
        &self.dispatcher.nearest_display(native_window).ok()?,
      )
      .or(self.monitors().first().cloned())
  }

  /// Gets monitor that corresponds to the given `Display`.
  pub fn monitor_from_native(
    &self,
    native_display: &Display,
  ) -> Option<Monitor> {
    self
      .monitors()
      .into_iter()
      .find(|monitor| monitor.native() == *native_display)
  }

  /// Gets the closest monitor in a given direction.
  ///
  /// Uses i3wm's algorithm for finding best guess.
  pub fn monitor_in_direction(
    &self,
    origin_monitor: &Monitor,
    direction: &Direction,
  ) -> anyhow::Result<Option<Monitor>> {
    let origin_rect = origin_monitor.native_properties().bounds;

    // Create a tuple of monitors and their rect.
    let monitors_with_rect = self
      .monitors()
      .into_iter()
      .map(|monitor| {
        let rect = monitor.native_properties().bounds;
        anyhow::Ok((monitor, rect))
      })
      .try_collect::<Vec<_>>()?;

    let closest_monitor = monitors_with_rect
      .into_iter()
      .filter(|(_, rect)| match direction {
        Direction::Right => {
          rect.x() > origin_rect.x() && rect.y_overlap(&origin_rect) > 0
        }
        Direction::Left => {
          rect.x() < origin_rect.x() && rect.y_overlap(&origin_rect) > 0
        }
        Direction::Down => {
          rect.y() > origin_rect.y() && rect.x_overlap(&origin_rect) > 0
        }
        Direction::Up => {
          rect.y() < origin_rect.y() && rect.x_overlap(&origin_rect) > 0
        }
      })
      .min_by(|(_, rect_a), (_, rect_b)| match direction {
        Direction::Right => rect_a.x().cmp(&rect_b.x()),
        Direction::Left => rect_b.x().cmp(&rect_a.x()),
        Direction::Down => rect_a.y().cmp(&rect_b.y()),
        Direction::Up => rect_b.y().cmp(&rect_a.y()),
      })
      .map(|(monitor, _)| monitor);

    Ok(closest_monitor)
  }

  /// Determines the preferred hide corner for each monitor. Used for
  /// [`HideMethod::PlaceInCorner`].
  ///
  /// The corner is chosen by simulating a 400x400 window frame in the
  /// bottom-left and bottom-right of the monitor's working area, then
  /// picking the side that overlaps the least with other monitors'
  /// working areas (ties favor bottom-right).
  pub fn monitors_by_hide_corner(&self) -> Vec<(Monitor, HideCorner)> {
    const TEST_FRAME_SIZE: i32 = 400;
    const VISIBLE_SLIVER: i32 = 1;

    let monitors = self.monitors();
    let working_areas = monitors
      .iter()
      .map(|monitor| monitor.native_properties().working_area)
      .collect::<Vec<_>>();

    monitors
      .into_iter()
      .enumerate()
      .map(|(idx, monitor)| {
        let monitor_rect = &working_areas[idx];
        let test_frame_y = monitor_rect.bottom - TEST_FRAME_SIZE;

        let left_test_frame = Rect::from_xy(
          monitor_rect.left - TEST_FRAME_SIZE + VISIBLE_SLIVER,
          test_frame_y,
          TEST_FRAME_SIZE,
          TEST_FRAME_SIZE,
        );

        let right_test_frame = Rect::from_xy(
          monitor_rect.right - VISIBLE_SLIVER,
          test_frame_y,
          TEST_FRAME_SIZE,
          TEST_FRAME_SIZE,
        );

        let overlap_area = |test_frame: &Rect| -> i32 {
          working_areas
            .iter()
            .enumerate()
            .filter(|(i, _)| *i != idx)
            .map(|(_, rect)| test_frame.intersection_area(rect))
            .sum()
        };

        let left_overlap = overlap_area(&left_test_frame);
        let right_overlap = overlap_area(&right_test_frame);

        let corner = if left_overlap < right_overlap {
          HideCorner::BottomLeft
        } else {
          HideCorner::BottomRight
        };

        (monitor, corner)
      })
      .collect()
  }

  /// Gets window that corresponds to the given `NativeWindow`.
  pub fn window_from_native(
    &self,
    native_window: &NativeWindow,
  ) -> Option<WindowContainer> {
    self
      .windows()
      .into_iter()
      .find(|window| &*window.native() == native_window)
  }

  pub fn workspace_by_name(
    &self,
    workspace_name: &str,
  ) -> Option<Workspace> {
    self
      .workspaces()
      .into_iter()
      .find(|workspace| workspace.config().name == workspace_name)
  }

  /// Gets a workspace and its name by the given target.
  ///
  /// Returns a tuple of the workspace name and the `Workspace` instance
  /// if active.
  #[allow(clippy::too_many_lines)]
  pub fn workspace_by_target(
    &self,
    origin_workspace: &Workspace,
    target: WorkspaceTarget,
    config: &UserConfig,
  ) -> anyhow::Result<(Option<String>, Option<Workspace>)> {
    let (name, workspace) = match target {
      WorkspaceTarget::Name(name) => {
        #[allow(clippy::match_bool)]
        match origin_workspace.config().name == name {
          false => (Some(name.clone()), self.workspace_by_name(&name)),
          // Toggle the workspace if it's already focused.
          true if config.value.general.toggle_workspace_on_refocus => (
            self.recent_workspace_name.clone(),
            self
              .recent_workspace_name
              .as_ref()
              .and_then(|name| self.workspace_by_name(name)),
          ),
          true => (None, None),
        }
      }
      WorkspaceTarget::Recent => (
        self.recent_workspace_name.clone(),
        self
          .recent_workspace_name
          .as_ref()
          .and_then(|name| self.workspace_by_name(name)),
      ),
      WorkspaceTarget::NextActive => {
        let active_workspaces = self.sorted_workspaces(config);
        let origin_index = active_workspaces
          .iter()
          .position(|workspace| workspace.id() == origin_workspace.id())
          .context("Failed to get index of given workspace.")?;

        let next_active_workspace = active_workspaces
          .get(origin_index + 1)
          .or_else(|| active_workspaces.first());

        (
          next_active_workspace.map(|workspace| workspace.config().name),
          next_active_workspace.cloned(),
        )
      }
      WorkspaceTarget::PreviousActive => {
        let active_workspaces = self.sorted_workspaces(config);
        let origin_index = active_workspaces
          .iter()
          .position(|workspace| workspace.id() == origin_workspace.id())
          .context("Failed to get index of given workspace.")?;

        let prev_active_workspace = active_workspaces.get(
          origin_index
            .checked_sub(1)
            .unwrap_or(active_workspaces.len() - 1),
        );

        (
          prev_active_workspace.map(|workspace| workspace.config().name),
          prev_active_workspace.cloned(),
        )
      }
      WorkspaceTarget::NextActiveInMonitor => {
        let monitor = origin_workspace
          .monitor()
          .context("No monitor in workspace")?;

        let mut workspace_in_monitor = monitor.workspaces();
        config.sort_workspaces(&mut workspace_in_monitor);

        let origin_index = workspace_in_monitor
          .iter()
          .position(|workspace| workspace.id() == origin_workspace.id())
          .context("Failed to get index of give workspace")?;

        let next_active_workspace_in_monitor = workspace_in_monitor
          .get(origin_index + 1)
          .or_else(|| workspace_in_monitor.first());

        (
          next_active_workspace_in_monitor
            .map(|workspace| workspace.config().name),
          next_active_workspace_in_monitor.cloned(),
        )
      }
      WorkspaceTarget::PreviousActiveInMonitor => {
        let monitor = origin_workspace
          .monitor()
          .context("No monitor in workspace")?;

        let mut workspace_in_monitor = monitor.workspaces();
        config.sort_workspaces(&mut workspace_in_monitor);

        let origin_index = workspace_in_monitor
          .iter()
          .position(|workspace| workspace.id() == origin_workspace.id())
          .context("Failed to get index of give workspace")?;

        let prev_active_workspace_in_monitor = workspace_in_monitor.get(
          origin_index
            .checked_sub(1)
            .unwrap_or(workspace_in_monitor.len() - 1),
        );

        (
          prev_active_workspace_in_monitor
            .map(|workspace| workspace.config().name),
          prev_active_workspace_in_monitor.cloned(),
        )
      }
      WorkspaceTarget::Next => {
        let workspaces = &config.value.workspaces;
        let origin_name = origin_workspace.config().name.clone();
        let origin_index = workspaces
          .iter()
          .position(|workspace| workspace.name == origin_name)
          .context("Failed to get index of given workspace.")?;

        let next_workspace_config = workspaces
          .get(origin_index + 1)
          .or_else(|| workspaces.first());

        let next_workspace_name =
          next_workspace_config.map(|config| config.name.clone());

        let next_workspace = next_workspace_name
          .as_ref()
          .and_then(|name| self.workspace_by_name(name));

        (next_workspace_name, next_workspace)
      }
      WorkspaceTarget::Previous => {
        let workspaces = &config.value.workspaces;
        let origin_name = origin_workspace.config().name.clone();
        let origin_index = workspaces
          .iter()
          .position(|workspace| workspace.name == origin_name)
          .context("Failed to get index of given workspace.")?;

        let previous_workspace_config = workspaces.get(
          origin_index.checked_sub(1).unwrap_or(workspaces.len() - 1),
        );

        let previous_workspace_name =
          previous_workspace_config.map(|config| config.name.clone());

        let previous_workspace = previous_workspace_name
          .as_ref()
          .and_then(|name| self.workspace_by_name(name));

        (previous_workspace_name, previous_workspace)
      }

      WorkspaceTarget::Direction(direction) => {
        let origin_monitor =
          origin_workspace.monitor().context("No focused monitor.")?;

        let target_workspace = self
          .monitor_in_direction(&origin_monitor, &direction)?
          .and_then(|monitor| monitor.displayed_workspace());

        (
          target_workspace
            .as_ref()
            .map(|workspace| workspace.config().name),
          target_workspace,
        )
      }
    };

    Ok((name, workspace))
  }

  /// Gets windows that should be redrawn.
  ///
  /// When redrawing after a command that changes a window's type (e.g.
  /// tiling -> floating), the original detached window might still be
  /// queued for a redraw and should be filtered out.
  pub fn windows_to_redraw(&self) -> Vec<WindowContainer> {
    self
      .pending_sync
      .containers_to_redraw()
      .values()
      .flat_map(CommonGetters::self_and_descendants)
      .filter(|container| !container.is_detached())
      .filter_map(|container| container.try_into().ok())
      .collect()
  }

  /// Gets the logically focused container. This can either be a window or
  /// a workspace without any descendant windows.
  pub fn focused_container(&self) -> Option<Container> {
    self.root_container.descendant_focus_order().next()
  }

  /// Gets the container that is safe to focus natively.
  ///
  /// Logical focus remains on a minimized window so minimize/removal logic
  /// can identify the window that was focused. Native focus must instead
  /// go to its workspace, which resets focus to the desktop without
  /// restoring the minimized window.
  pub fn native_focus_target(&self) -> Option<Container> {
    let focused_container = self.focused_container()?;
    if let Ok(window) = focused_container.as_window_container() {
      if window.state() == WindowState::Minimized {
        return window.workspace().map(Into::into);
      }
    }
    Some(focused_container)
  }

  pub fn mark_show_desktop_minimized(&mut self, window_id: Uuid) {
    self.show_desktop_minimized.insert(window_id);
  }

  pub fn is_show_desktop_minimized(&self, window_id: Uuid) -> bool {
    self.show_desktop_minimized.contains(&window_id)
  }

  pub fn clear_show_desktop_minimized(&mut self, window_id: Uuid) {
    self.show_desktop_minimized.remove(&window_id);
  }

  pub fn show_desktop_minimized_count(&self) -> usize {
    self.show_desktop_minimized.len()
  }

  pub fn show_desktop_session_active(&self) -> bool {
    self.show_desktop_snapshot.is_some()
  }

  pub fn begin_show_desktop_session(&mut self, snapshot: LayoutSnapshot) {
    self.show_desktop_snapshot = Some(snapshot);
  }

  pub fn take_show_desktop_snapshot(&mut self) -> Option<LayoutSnapshot> {
    self.show_desktop_snapshot.take()
  }

  pub fn clear_show_desktop_session(&mut self) {
    self.show_desktop_snapshot = None;
  }

  pub fn normal_z_order_for_workspace(
    &self,
    workspace_id: Uuid,
  ) -> Option<Vec<WindowId>> {
    #[cfg(target_os = "windows")]
    {
      let stack = self.normal_z_order_by_workspace.get(&workspace_id)?;
      let workspace = self
        .workspaces()
        .into_iter()
        .find(|workspace| workspace.id() == workspace_id)?;
      let tiled_ids = workspace
        .descendant_focus_order()
        .filter_map(|container| container.as_window_container().ok())
        .filter(|window| window.state() == WindowState::Tiling)
        .map(|window| window.native().id())
        .collect::<Vec<_>>();
      Some(stack.materialize(&tiled_ids))
    }
    #[cfg(not(target_os = "windows"))]
    self.normal_z_order_by_workspace.get(&workspace_id).cloned()
  }

  #[cfg(target_os = "windows")]
  pub(crate) fn normal_stack_for_workspace(
    &self,
    workspace_id: Uuid,
  ) -> Option<&NormalWindowStack> {
    self.normal_z_order_by_workspace.get(&workspace_id)
  }

  #[cfg(target_os = "windows")]
  pub(crate) fn apply_normal_stack_operation(
    &mut self,
    workspace_id: Uuid,
    operation: StackOperation,
  ) -> bool {
    self
      .normal_z_order_by_workspace
      .entry(workspace_id)
      .or_insert_with(|| NormalWindowStack::new(workspace_id))
      .apply(operation)
  }

  #[must_use]
  pub fn startup_z_order_pending(&self) -> bool {
    self.startup_z_order_pending
  }

  #[must_use]
  pub fn show_desktop_minimized_ids(&self) -> Vec<Uuid> {
    let mut ids: Vec<Uuid> =
      self.show_desktop_minimized.iter().copied().collect();
    ids.sort();
    ids
  }

  pub fn push_diagnostic(&mut self, body: DiagnosticBody) {
    self.diagnostic_history.push(body);
  }

  pub(crate) fn arm_lifecycle_focus_recovery(
    &mut self,
    focus_target: Option<&Container>,
  ) {
    self.arm_focus_recovery(focus_target, None, None);
  }

  /// Arms focus recovery for a window close.
  ///
  /// `os_successor` is the normal-band window Windows activates on its
  /// own. `armed_tick` is the close event's `dwEventTime` when the
  /// platform supplied one.
  pub(crate) fn arm_focus_recovery(
    &mut self,
    focus_target: Option<&Container>,
    os_successor: Option<WindowId>,
    armed_tick: Option<u32>,
  ) {
    #[cfg(not(target_os = "windows"))]
    let _ = (os_successor, armed_tick);
    self.lifecycle_focus_recovery = focus_target
      .and_then(|target| target.as_window_container().ok())
      .map(|window| LifecycleFocusRecovery {
        target: window.native().clone(),
        expires_at: Instant::now() + Duration::from_secs(1),
        #[cfg(target_os = "windows")]
        armed_tick: armed_tick
          .unwrap_or_else(wm_platform::foreground_event_tick),
        #[cfg(target_os = "windows")]
        os_successor,
      });
  }

  pub(crate) fn consume_lifecycle_focus_recovery(
    &mut self,
    native_window: &NativeWindow,
  ) -> bool {
    let Some(recovery) = self.lifecycle_focus_recovery.clone() else {
      return false;
    };
    if Instant::now() >= recovery.expires_at {
      self.lifecycle_focus_recovery = None;
      return false;
    }
    if recovery.target.id() == native_window.id()
      && recovery.target.identity_is_current()
      && native_window.identity_is_current()
    {
      self.lifecycle_focus_recovery = None;
      return true;
    }

    // A different valid foreground transition may be the removed dialog's
    // real owner. Keep the recovery token until the event handler
    // classifies that transition instead of spending it on an
    // unrelated HWND.
    false
  }

  pub(crate) fn clear_lifecycle_focus_recovery(&mut self) {
    self.lifecycle_focus_recovery = None;
  }

  pub(crate) fn has_pending_lifecycle_focus_recovery(&self) -> bool {
    self.lifecycle_focus_recovery.is_some()
  }

  /// Returns `true` when an unexpired lifecycle focus recovery is steering
  /// focus toward a window other than `native_window`.
  pub(crate) fn lifecycle_recovery_prefers_other_window(
    &self,
    native_window: &NativeWindow,
  ) -> bool {
    let Some(recovery) = &self.lifecycle_focus_recovery else {
      return false;
    };
    Instant::now() < recovery.expires_at
      && recovery.target.id() != native_window.id()
  }

  /// Records a logical focus change before focus order is updated.
  #[cfg(target_os = "windows")]
  pub(crate) fn note_focus_handoff(
    &mut self,
    from: &WindowContainer,
    to: &WindowContainer,
    event_time_ms: Option<u32>,
  ) {
    let previous_mru = from.workspace().and_then(|workspace| {
      workspace
        .descendant_focus_order()
        .nth(1)
        .map(|container| container.id())
    });
    self.focus_handoff = Some(FocusHandoff {
      from_id: from.id(),
      to_id: to.id(),
      to_native: to.native().id(),
      event_time_ms,
      previous_mru,
    });
  }

  /// Drops a handoff that started at `window_id`.
  #[cfg(target_os = "windows")]
  pub(crate) fn clear_focus_handoff_from(&mut self, window_id: Uuid) {
    if self
      .focus_handoff
      .as_ref()
      .is_some_and(|handoff| handoff.from_id == window_id)
    {
      self.focus_handoff = None;
    }
  }

  /// Whether `native_window` is the OS z-order fallback for an open
  /// recovery.
  ///
  /// Swallow only while recovery is aimed at a target other than the OS
  /// successor, and only when this foreground follows the destroy tick
  /// by at most [`OS_CLOSE_BURST_MS`]. An earlier tick, a different
  /// window, or a recovery that already selected the successor is a
  /// user focus. The caller drops the recovery in those cases.
  #[cfg(target_os = "windows")]
  pub(crate) fn foreground_is_os_close_successor(
    &self,
    native_window: &NativeWindow,
    event_time_ms: Option<u32>,
  ) -> bool {
    let Some(recovery) = &self.lifecycle_focus_recovery else {
      return false;
    };
    if Instant::now() >= recovery.expires_at {
      return false;
    }
    let Some(successor) = recovery.os_successor else {
      return false;
    };
    if successor != native_window.id() {
      return false;
    }
    if recovery.target.id() == successor {
      return false;
    }
    let Some(focused) = self.focused_container() else {
      return false;
    };
    let Ok(focused_window) = focused.as_window_container() else {
      return false;
    };
    if focused_window.native().id() != recovery.target.id() {
      return false;
    }
    let Some(event_tick) = event_time_ms else {
      return false;
    };
    foreground_follows_destroy(recovery.armed_tick, event_tick)
  }

  /// Returns the MRU window to restore when this close is an OS fallback.
  ///
  /// `None` means the current focus was not produced by the close gesture.
  /// The OS emits the successor foreground and the destroy on one
  /// `dwEventTime`. That handoff is stored as `FocusOutcome::ManualFocus`
  /// because the destroy has not been processed yet, and it is rewritten.
  /// A handoff on a strictly earlier tick is a real manual focus of the
  /// successor and is kept. `Some` means selection should run as if
  /// `removed` were still focused, promoting the pre-handoff MRU window
  /// when one was recorded.
  #[cfg(target_os = "windows")]
  pub(crate) fn close_burst_rewrite(
    &self,
    removed: &WindowContainer,
    destroy_event_time_ms: Option<u32>,
  ) -> Option<CloseBurstRewrite> {
    if self.focused_container().as_ref().map(CommonGetters::id)
      == Some(removed.id())
    {
      return None;
    }
    let destroy_tick = destroy_event_time_ms?;
    let handoff = self.focus_handoff.as_ref()?;
    if handoff.from_id != removed.id() {
      return None;
    }
    let focus_tick = handoff.event_time_ms?;
    // Same tick only. `focus_tick < destroy_tick` is a manual focus that
    // already landed on the successor. A later tick is not this gesture;
    // a foreground that arrives after the destroy is handled by
    // `foreground_is_os_close_successor`.
    if focus_tick != destroy_tick {
      return None;
    }
    let focused = self.focused_container()?;
    if focused.id() != handoff.to_id {
      return None;
    }
    if self.os_close_successor(removed) != Some(handoff.to_native) {
      return None;
    }
    Some(CloseBurstRewrite {
      promote_mru: handoff.previous_mru,
    })
  }

  /// First eligible normal-band window below `removed`.
  ///
  /// This is the window Windows activates when `removed` was foreground
  /// and had no owner relationship the shell honored.
  #[cfg(target_os = "windows")]
  pub(crate) fn os_close_successor(
    &self,
    removed: &WindowContainer,
  ) -> Option<WindowId> {
    let workspace = removed.workspace()?;
    let stack = self.normal_z_order_for_workspace(workspace.id())?;
    let removed_id = removed.native().id();
    let removed_index = stack
      .iter()
      .position(|window_id| *window_id == removed_id)?;
    stack
      .iter()
      .skip(removed_index.saturating_add(1))
      .find(|window_id| {
        **window_id != removed_id
          && workspace.descendant_focus_order().any(|container| {
            container.as_window_container().is_ok_and(|candidate| {
              candidate.native().id() == **window_id
                && eligible_recovery_window(&candidate)
            })
          })
      })
      .copied()
  }

  /// Remember a window this sync is moving from shown to `Hiding`.
  #[cfg(target_os = "windows")]
  pub(crate) fn note_hide_echo_window(&mut self, native_id: WindowId) {
    self.hide_echo_pending.insert(native_id);
  }

  /// Stamp this sync's hide with `sync_tick_ms`.
  ///
  /// An empty note leaves the previous stamp in place, so a sync that
  /// hides nothing does not drop an echo that has not been handled yet.
  /// When this sync did hide windows, every window that is already
  /// `Hidden` or `Hiding` is included. Cloaking can foreground one of
  /// those as well as the window that just left the screen.
  #[cfg(target_os = "windows")]
  pub(crate) fn finish_hide_echo(&mut self, sync_tick_ms: u32) {
    if self.hide_echo_pending.is_empty() {
      return;
    }
    let mut native_ids = std::mem::take(&mut self.hide_echo_pending);
    for window in self.windows() {
      if matches!(
        window.display_state(),
        wm_common::DisplayState::Hidden | wm_common::DisplayState::Hiding
      ) {
        native_ids.insert(window.native().id());
      }
    }
    self.hide_echo = Some(HideEchoSuppression {
      native_ids,
      sync_tick_ms,
    });
  }

  /// Whether `event_time_ms` is a foreground event from the sync that hid
  /// `native_id`.
  ///
  /// Returns false when no hide has been recorded, the window was not
  /// hidden at that sync, or `event_time_ms` is after the sync tick.
  /// Events before the tick count only within [`HIDE_ECHO_MAX_LEAD_MS`].
  #[cfg(target_os = "windows")]
  pub(crate) fn hide_echo_matches(
    &self,
    native_id: WindowId,
    event_time_ms: u32,
  ) -> bool {
    let Some(echo) = &self.hide_echo else {
      return false;
    };
    echo.native_ids.contains(&native_id)
      && echo.sync_tick_ms.wrapping_sub(event_time_ms)
        <= HIDE_ECHO_MAX_LEAD_MS
  }

  /// Tick recorded for the latest hide echo, when one exists.
  #[cfg(all(test, target_os = "windows"))]
  pub(crate) fn hide_echo_sync_tick(&self) -> Option<u32> {
    self.hide_echo.as_ref().map(|echo| echo.sync_tick_ms)
  }

  #[must_use]
  pub fn diagnostic_records(&self) -> &VecDeque<DiagnosticRecord> {
    self.diagnostic_history.records()
  }

  /// Emits a WM event through an MSPC channel.
  ///
  /// Does not emit events while the WM is paused or populating initial
  /// state. This is to prevent events (e.g. workspace activation events)
  /// from being emitted via IPC server before the initial state is
  /// prepared.
  pub fn emit_event(&self, event: WmEvent) {
    if self.has_initialized
      && (!self.is_paused || matches!(event, WmEvent::PauseChanged { .. }))
    {
      if let Err(err) = self.event_tx.send(event) {
        warn!("Failed to send event: {}", err);
      }
    }
  }

  /// Starts graceful shutdown via an MSPC channel.
  pub fn emit_exit(&self) -> anyhow::Result<()> {
    self.exit_tx.send(())?;
    Ok(())
  }

  pub fn container_by_id(&self, id: Uuid) -> Option<Container> {
    self
      .root_container
      .self_and_descendants()
      .find(|container| container.id() == id)
  }

  /// Gets container to focus after the given window is unmanaged,
  /// minimized, or moved to another workspace.
  pub fn focus_target_after_removal(
    &self,
    removed_window: &WindowContainer,
  ) -> Option<Container> {
    self.focus_target_after_removal_inner(removed_window, false, None)
  }

  /// Selects a focus target after `removed_window` leaves the workspace.
  ///
  /// `assume_focused` runs selection when an OS close fallback already
  /// moved logical focus off `removed_window`. `promote_mru` is the
  /// pre-handoff focus window and is placed first in MRU order.
  pub(crate) fn focus_target_after_removal_inner(
    &self,
    removed_window: &WindowContainer,
    assume_focused: bool,
    promote_mru: Option<Uuid>,
  ) -> Option<Container> {
    if !assume_focused
      && self.focused_container() != Some(removed_window.clone().into())
    {
      return None;
    }

    // Get descendant focus order excluding the removed container.
    let workspace = removed_window.workspace()?;
    let mut descendant_focus_order = workspace
      .descendant_focus_order()
      .filter(|descendant| descendant.id() != removed_window.id())
      .collect::<Vec<_>>();
    if let Some(promoted_id) = promote_mru {
      if let Some(index) = descendant_focus_order
        .iter()
        .position(|container| container.id() == promoted_id)
      {
        let promoted = descendant_focus_order.remove(index);
        descendant_focus_order.insert(0, promoted);
      }
    }

    #[cfg(target_os = "windows")]
    {
      let owner_handle = removed_window
        .native()
        .identity_is_current()
        .then(|| removed_window.native().debug_info().owner_handle)
        .flatten();
      let stack_order = self.normal_z_order_for_workspace(workspace.id());
      focus_target_after_removal_windows(
        removed_window,
        &workspace,
        &descendant_focus_order,
        owner_handle,
        stack_order.as_deref(),
        eligible_recovery_window,
      )
    }

    #[cfg(not(target_os = "windows"))]
    {
      // Keep non-Windows focus selection unchanged.
      if matches!(removed_window.state(), WindowState::Floating(_)) {
        let previous_focus =
          descendant_focus_order.iter().find(|descendant| {
            descendant.as_window_container().map_or(true, |window| {
              window.state() != WindowState::Minimized
            })
          });
        return previous_focus
          .cloned()
          .or_else(|| Some(workspace.clone().into()));
      }

      let focus_target_of_type = descendant_focus_order
        .iter()
        .filter_map(|descendant| descendant.as_window_container().ok())
        .find(|descendant| {
          matches!(
            (descendant.state(), removed_window.state()),
            (WindowState::Tiling, WindowState::Tiling)
              | (WindowState::Floating(_), WindowState::Floating(_))
              | (WindowState::Fullscreen(_), WindowState::Fullscreen(_))
          )
        })
        .map(Into::into);
      if focus_target_of_type.is_some() {
        return focus_target_of_type;
      }
      let non_minimized_focus_target = descendant_focus_order
        .iter()
        .filter_map(|descendant| descendant.as_window_container().ok())
        .find(|descendant| descendant.state() != WindowState::Minimized)
        .map(Into::into);
      non_minimized_focus_target.or(Some(workspace.into()))
    }
  }

  /// Returns all containers that contain the given point.
  #[allow(clippy::unused_self)]
  pub fn containers_at_point(
    &self,
    origin_container: &Container,
    point: &Point,
  ) -> Vec<Container> {
    origin_container
      .descendants()
      .filter(|descendant| {
        descendant
          .to_rect()
          .is_ok_and(|rect| rect.contains_point(point))
      })
      .collect()
  }

  /// Returns the monitor that contains the given point.
  pub fn monitor_at_point(&self, point: &Point) -> Option<Monitor> {
    self
      .monitors()
      .iter()
      .find(|monitor| {
        monitor
          .to_rect()
          .is_ok_and(|rect| rect.contains_point(point))
      })
      .cloned()
  }

  /// Records that `native_window` owns native foreground and cancels
  /// pending focus or z-order work.
  ///
  /// A new reconciliation for this window's displayed workspace replaces
  /// only that workspace's retry generation. Promotion retries also stop
  /// as soon as native foreground leaves their requested chain.
  pub fn suspend_z_order_for_ignored_foreground(
    &mut self,
    native_window: &NativeWindow,
  ) {
    let window_id = native_window.id();
    let dropped_foreground_work =
      self.pending_sync.has_foreground_assertions();

    self.ignored_native_foreground = Some(window_id);
    self.pending_sync.cancel_foreground_assertions();
    // Promote after cancelling pending focus work, so the saved chain
    // matches the window the user just Alt-Tabbed to.
    crate::commands::general::promote_ignored_window(self, native_window);

    if dropped_foreground_work
      && crate::commands::general::verbose_z_order_enabled()
    {
      crate::commands::general::layout_debug_log(format!(
        "ignored foreground suspended z-order handle={window_id:?}"
      ));
    }
  }

  /// Returns whether z-order and focus enforcement must not run.
  ///
  /// The suspension flag covers work that is drained immediately after
  /// the ignored-focus event. The live foreground check covers a
  /// reconciliation that was already inside `platform_sync` when native
  /// focus changed, and any later redraw while that window is still
  /// foreground. An unrelated unmanaged foreground window does not clear
  /// the flag; only a managed window or the desktop does.
  pub fn ignored_foreground_suspends_z_order(&mut self) -> bool {
    if self.startup_z_order_pending {
      self.startup_z_order_pending = false;
      self.ignored_native_foreground = None;
      crate::commands::general::layout_debug_log(
        "startup: forcing z-order reconcile over ignored foreground",
      );
      return false;
    }

    let foreground = self.live_native_foreground();

    if let Some(foreground) = foreground {
      if self
        .ignored_windows
        .iter()
        .any(|window| window == &foreground)
      {
        self.suspend_z_order_for_ignored_foreground(&foreground);
        return true;
      }

      let foreground_is_managed =
        self.window_from_native(&foreground).is_some();
      let foreground_is_desktop =
        foreground.is_desktop_window().unwrap_or(false);

      if foreground_is_managed || foreground_is_desktop {
        if self.ignored_native_foreground.take().is_some()
          && crate::commands::general::verbose_z_order_enabled()
        {
          crate::commands::general::layout_debug_log(
            "ignored foreground suspension cleared by native focus",
          );
        }
        return false;
      }
    }

    if self.ignored_native_foreground.is_some() {
      let dropped_foreground_work =
        self.pending_sync.has_foreground_assertions();
      self.pending_sync.cancel_foreground_assertions();
      if dropped_foreground_work
        && crate::commands::general::verbose_z_order_enabled()
      {
        crate::commands::general::layout_debug_log(
          "skipped z-order reconcile while ignored window owns native foreground",
        );
      }
      return true;
    }

    false
  }

  #[cfg(test)]
  pub(crate) fn set_focused_window_for_test(
    &mut self,
    native_window: Option<NativeWindow>,
  ) {
    self.test_focused_window = native_window;
  }

  /// Overrides the primary mouse button state for tests.
  #[cfg(test)]
  pub(crate) fn set_primary_mouse_button_down_for_test(
    &mut self,
    is_down: Option<bool>,
  ) {
    self.test_primary_mouse_button_down = is_down;
  }

  /// Returns whether the primary mouse button used for dragging is
  /// currently pressed.
  #[must_use]
  pub(crate) fn is_primary_mouse_button_down(&self) -> bool {
    #[cfg(test)]
    if let Some(is_down) = self.test_primary_mouse_button_down {
      return is_down;
    }

    self.dispatcher.is_primary_mouse_button_down()
  }

  /// Returns whether any newly shown windows are currently deferred
  /// waiting for a drag gesture to end.
  #[must_use]
  pub(crate) fn has_deferred_drag_windows(&self) -> bool {
    !self.deferred_drag_windows.is_empty()
  }

  /// Defers managing a newly shown window while a drag gesture is active.
  pub(crate) fn defer_drag_window(
    &mut self,
    native_window: NativeWindow,
    in_movesize: bool,
  ) {
    self.deferred_drag_windows.defer(native_window, in_movesize);
  }

  /// Removes a deferred drag window by handle ID.
  pub(crate) fn remove_deferred_drag_window(
    &mut self,
    window_id: WindowId,
  ) -> Option<DeferredDragWindow> {
    self.deferred_drag_windows.remove(window_id)
  }

  /// Records that a deferred drag window entered an OS move/size loop.
  pub(crate) fn mark_deferred_drag_movesize_start(
    &mut self,
    window_id: WindowId,
  ) -> bool {
    self.deferred_drag_windows.mark_movesize_start(window_id)
  }

  /// Handles `EVENT_SYSTEM_MOVESIZEEND` for a deferred drag window.
  ///
  /// Returns `Some(entry)` when the primary mouse button is already up and
  /// the window should be managed immediately.
  pub(crate) fn take_deferred_drag_on_movesize_end(
    &mut self,
    window_id: WindowId,
  ) -> Option<DeferredDragWindow> {
    let primary_down = self.is_primary_mouse_button_down();
    self
      .deferred_drag_windows
      .take_on_movesize_end(window_id, primary_down)
  }

  /// Removes and returns all deferred drag windows ready to be managed.
  pub(crate) fn take_ready_deferred_drag_windows(
    &mut self,
  ) -> Vec<DeferredDragWindow> {
    let primary_down = self.is_primary_mouse_button_down();
    self.deferred_drag_windows.take_ready(
      primary_down,
      Instant::now(),
      is_live_visible,
      is_native_in_movesize_loop,
    )
  }

  /// Returns the live OS foreground window (`GetForegroundWindow` on
  /// Windows), honoring `test_focused_window` when pinned in tests.
  pub(crate) fn live_native_foreground(&self) -> Option<NativeWindow> {
    #[cfg(test)]
    {
      self
        .test_focused_window
        .clone()
        .or_else(|| self.dispatcher.focused_window().ok())
    }
    #[cfg(not(test))]
    {
      self.dispatcher.focused_window().ok()
    }
  }

  /// Returns the currently displayed managed window owning live OS
  /// foreground, if any.
  ///
  /// Windows on hidden workspaces or with stale native identities are
  /// excluded so a transient workspace switch or recycled handle never
  /// hijacks logical focus.
  pub(crate) fn displayed_managed_native_foreground(
    &self,
  ) -> Option<WindowContainer> {
    let foreground = self.live_native_foreground()?;
    let window = self.window_from_native(&foreground)?;
    #[cfg(target_os = "windows")]
    if !window.native().identity_is_current() {
      return None;
    }
    let on_displayed_workspace = window
      .workspace()
      .is_some_and(|workspace| workspace.is_displayed());
    let is_shown = matches!(
      window.display_state(),
      wm_common::DisplayState::Shown | wm_common::DisplayState::Showing
    );
    (on_displayed_workspace && is_shown).then_some(window)
  }

  /// Native foreground used for fullscreen shell and topmost updates.
  ///
  /// Tests pin this with `set_focused_window_for_test` because synthetic
  /// windows are not the OS foreground.
  #[cfg(target_os = "windows")]
  pub(crate) fn observed_native_foreground_id(&self) -> Option<WindowId> {
    #[cfg(test)]
    if let Some(window) = &self.test_focused_window {
      return Some(window.id());
    }
    self.native_foreground
  }

  /// Records the native window that just became foreground.
  #[cfg(target_os = "windows")]
  pub(crate) fn note_native_foreground(&mut self, window_id: WindowId) {
    self.native_foreground = Some(window_id);
  }

  /// Clears the recorded native foreground.
  ///
  /// Used when focus is reset to the desktop.
  #[cfg(target_os = "windows")]
  pub(crate) fn clear_native_foreground(&mut self) {
    self.native_foreground = None;
  }

  /// Best-effort: manage any currently visible top-level windows that are
  /// not already in the container tree (e.g. after uncloaking orphans).
  pub fn manage_new_visible_windows(
    &mut self,
    config: &mut UserConfig,
  ) -> anyhow::Result<()> {
    for native_window in
      self.dispatcher.visible_windows()?.into_iter().rev()
    {
      if self.window_from_native(&native_window).is_some()
        || self.deferred_drag_windows.contains(native_window.id())
      {
        continue;
      }
      let nearest_workspace = self
        .nearest_monitor(&native_window)
        .and_then(|m| m.displayed_workspace());
      if let Some(workspace) = nearest_workspace {
        manage_window(
          native_window,
          Some(workspace.into()),
          self,
          config,
        )?;
      }
    }
    Ok(())
  }

  /// Cleans up windows that are no longer alive.
  ///
  /// This addresses the "ghost window" issue where applications may
  /// terminate without sending window destroy events, leaving invalid
  /// windows in WM state.
  ///
  /// See: <https://github.com/glzr-io/glazewm/issues/1219>
  pub fn cleanup_invalid_windows(&mut self) -> anyhow::Result<()> {
    self.deferred_drag_windows.prune_invalid();

    let invalid_windows = self.windows().into_iter().filter(|window| {
      #[cfg(target_os = "windows")]
      {
        !window.native().is_valid()
          || !window.native().identity_is_current()
      }
      #[cfg(not(target_os = "windows"))]
      {
        !window.native().is_valid()
      }
    });

    for window in invalid_windows {
      tracing::info!("Removing invalid window: {}", window);
      unmanage_window(window, self)?;
    }

    Ok(())
  }
}

/// Applies the Windows fallback order while keeping eligibility injectable
/// for pure selection tests.
#[cfg(target_os = "windows")]
fn focus_target_after_removal_windows(
  removed_window: &WindowContainer,
  workspace: &Workspace,
  descendant_focus_order: &[Container],
  owner_handle: Option<isize>,
  stack_order: Option<&[WindowId]>,
  is_eligible: impl Fn(&WindowContainer) -> bool,
) -> Option<Container> {
  // A real Win32 owner takes precedence over the saved stack slot.
  if let Some(owner_handle) = owner_handle {
    if let Some(owner_target) = managed_owner_focus_target(
      descendant_focus_order,
      workspace,
      owner_handle,
    ) {
      if owner_target
        .as_window_container()
        .is_ok_and(|window| is_eligible(&window))
      {
        return Some(owner_target);
      }
    }
  }

  // Managed fullscreen is outside the normal band. A floating tool
  // opened over it is in the band, so the walk below would land on a
  // background tiled or floating peer. Keep the previous fullscreen
  // focus when it is eligible and absent from that band.
  if matches!(removed_window.state(), WindowState::Floating(_)) {
    if let Some(previous_focus) = descendant_focus_order
      .iter()
      .filter_map(|descendant| descendant.as_window_container().ok())
      .find(|candidate| is_eligible(candidate))
    {
      let outside_normal_band = match stack_order {
        Some(order) => !order.contains(&previous_focus.native().id()),
        None => true,
      };
      if outside_normal_band
        && matches!(previous_focus.state(), WindowState::Fullscreen(_))
      {
        return Some(previous_focus.into());
      }
    }
  }

  // Otherwise select the first eligible window below the removed atom.
  // If the removed HWND was not in the saved stack, do not guess at a
  // slot.
  if let Some(stack_order) = stack_order {
    let removed_handle = removed_window.native().id();
    if let Some(removed_index) = stack_order
      .iter()
      .position(|window_id| *window_id == removed_handle)
    {
      if let Some(target) = stack_order
        .iter()
        .skip(removed_index.saturating_add(1))
        .filter_map(|window_id| {
          descendant_focus_order
            .iter()
            .filter_map(|container| container.as_window_container().ok())
            .find(|candidate| candidate.native().id() == *window_id)
        })
        .find(|candidate| is_eligible(candidate))
      {
        return Some(target.into());
      }
    }
  }

  // A floating tool may have been opened over a tiled app. Preserve the
  // prior eligible focus choice before considering general state matching.
  if matches!(removed_window.state(), WindowState::Floating(_)) {
    let previous_focus = descendant_focus_order
      .iter()
      .filter_map(|descendant| descendant.as_window_container().ok())
      .find(|candidate| is_eligible(candidate));
    return previous_focus
      .map(Into::into)
      .or_else(|| Some(workspace.clone().into()));
  }

  let focus_target_of_type = descendant_focus_order
    .iter()
    .filter_map(|descendant| descendant.as_window_container().ok())
    .find(|candidate| {
      is_eligible(candidate)
        && matches!(
          (candidate.state(), removed_window.state()),
          (WindowState::Tiling, WindowState::Tiling)
            | (WindowState::Floating(_), WindowState::Floating(_))
            | (WindowState::Fullscreen(_), WindowState::Fullscreen(_))
        )
    })
    .map(Into::into);
  if focus_target_of_type.is_some() {
    return focus_target_of_type;
  }

  descendant_focus_order
    .iter()
    .filter_map(|descendant| descendant.as_window_container().ok())
    .find(|candidate| is_eligible(candidate))
    .map(Into::into)
    .or_else(|| Some(workspace.clone().into()))
}

/// Finds a managed window matching the removed window's explicit native
/// owner handle in the same workspace. Native liveness and visibility are
/// checked by the caller's eligibility predicate.
#[cfg(target_os = "windows")]
fn managed_owner_focus_target(
  descendants: &[Container],
  workspace: &Workspace,
  owner_handle: isize,
) -> Option<Container> {
  descendants
    .iter()
    .filter_map(|descendant| descendant.as_window_container().ok())
    .find(|candidate| {
      candidate.native().id().0 == owner_handle
        && candidate.workspace().is_some_and(|candidate_workspace| {
          candidate_workspace.id() == workspace.id()
        })
    })
    .map(Into::into)
}

/// Whether `event_tick` is `destroy_tick` or at most [`OS_CLOSE_BURST_MS`]
/// later.
///
/// A tick strictly before the destroy belongs to an earlier gesture.
#[cfg(target_os = "windows")]
fn foreground_follows_destroy(destroy_tick: u32, event_tick: u32) -> bool {
  event_tick.wrapping_sub(destroy_tick) <= OS_CLOSE_BURST_MS
}

#[cfg(target_os = "windows")]
fn eligible_recovery_window(window: &WindowContainer) -> bool {
  window.state() != WindowState::Minimized
    && window.native().is_valid()
    && window.native().identity_is_current()
    && window.native().is_visible().unwrap_or(false)
    && !window.native().is_minimized().unwrap_or(true)
    && window
      .workspace()
      .is_some_and(|workspace| workspace.is_displayed())
}

impl Drop for WmState {
  fn drop(&mut self) {
    let managed_windows = self.windows();

    for window in &managed_windows {
      // Redraw windows to their intended positions. On macOS, this will
      // unhide windows that are on other workspaces.
      if let Ok(rect) = window.to_rect() {
        if let Err(err) = window.native().set_frame(&rect) {
          warn!("Failed to redraw window on cleanup: {:?}", err);
        }
      }

      // Reset any effects on Windows.
      #[cfg(target_os = "windows")]
      {
        if let Err(err) = window.native().show() {
          warn!("Failed to show window: {:?}", err);
        }

        let _ = window.native().set_taskbar_visibility(true);
        let _ = window.native().set_border_color(None);
        let _ = window
          .native()
          .set_transparency(&OpacityValue::from_alpha(u8::MAX));
      }
    }
  }
}

#[cfg(all(test, target_os = "windows"))]
mod tests {
  use std::collections::HashMap;

  use tokio::sync::mpsc;
  use wm_common::{
    FullscreenStateConfig, GapsConfig, TilingDirection, WindowState,
    WorkspaceConfig,
  };
  use wm_platform::{
    EventLoop, NativeWindow, NativeWindowWindowsExt, Rect, RectDelta,
  };

  use super::*;
  use crate::{
    commands::{
      container::{attach_container, set_focused_descendant},
      monitor::add_monitor,
    },
    models::{
      Container, NativeMonitorProperties, NativeWindowProperties,
      NonTilingWindow, TilingWindow, WindowContainer, Workspace,
    },
    normal_window_stack::StackOperation,
    traits::CommonGetters,
  };

  fn test_properties(title: &str) -> NativeWindowProperties {
    NativeWindowProperties {
      title: title.into(),
      class_name: "test".into(),
      process_name: "test".into(),
      process_path: None,
      frame: Rect::from_xy(0, 0, 100, 100),
      is_minimized: false,
      is_maximized: false,
      is_resizable: true,
      shadow_borders: RectDelta::zero(),
    }
  }

  pub(crate) struct FullscreenDiffScene {
    pub workspace: Workspace,
    pub fullscreen: NonTilingWindow,
    pub tiled: TilingWindow,
    pub peer: NonTilingWindow,
    pub diff: NonTilingWindow,
    pub natives: Vec<crate::test_utils::TestNativeWindow>,
  }

  #[derive(Clone, Copy)]
  pub(crate) struct FullscreenDiffOptions {
    pub shown_on_top: bool,
    pub parent_minimized: bool,
  }

  /// Fullscreen parent, unowned floating diff, tiled peer, and a lower
  /// floating peer. The normal band is diff, tiled, floating peer.
  /// The parent is focused, then the diff.
  #[allow(clippy::too_many_lines)]
  pub(crate) fn arrange_fullscreen_diff_scene(
    state: &mut WmState,
    options: FullscreenDiffOptions,
  ) -> FullscreenDiffScene {
    let shown_on_top = options.shown_on_top;
    let display = state
      .dispatcher
      .sorted_displays()
      .expect("test display")
      .into_iter()
      .next()
      .expect("at least one display");
    let monitor_properties = NativeMonitorProperties::try_from(&display)
      .expect("monitor properties");
    let monitor = add_monitor(display, monitor_properties, state)
      .expect("attach test monitor");
    let workspace = Workspace::new(
      WorkspaceConfig {
        name: format!("fullscreen-diff-{shown_on_top}"),
        display_name: None,
        bind_to_monitor: None,
        keep_alive: true,
      },
      GapsConfig::default(),
      TilingDirection::Horizontal,
    );
    attach_container(&workspace.clone().into(), &monitor.into(), None)
      .expect("attach workspace");

    let fullscreen_native = crate::test_utils::TestNativeWindow::new();
    let tiled_native = crate::test_utils::TestNativeWindow::new();
    let peer_native = crate::test_utils::TestNativeWindow::new();
    let diff_native = crate::test_utils::TestNativeWindow::new();
    let placement = Rect::from_xy(-32_000, -32_000, 160, 100);
    let properties = |title: &str| NativeWindowProperties {
      title: title.into(),
      class_name: "test".into(),
      process_name: "test".into(),
      process_path: None,
      frame: placement.clone(),
      is_minimized: false,
      is_maximized: false,
      is_resizable: true,
      shadow_borders: RectDelta::zero(),
    };
    let parent_state = if options.parent_minimized {
      WindowState::Minimized
    } else {
      WindowState::Fullscreen(FullscreenStateConfig {
        maximized: false,
        shown_on_top,
      })
    };
    let fullscreen = NonTilingWindow::new(
      None,
      fullscreen_native.native().clone(),
      properties("fullscreen parent"),
      parent_state,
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
      properties("tiled peer"),
      None,
      RectDelta::zero(),
      placement.clone(),
      false,
      GapsConfig::default(),
      Vec::new(),
      None,
    );
    let peer = NonTilingWindow::new(
      None,
      peer_native.native().clone(),
      properties("floating peer"),
      WindowState::Floating(wm_common::FloatingStateConfig::default()),
      Some(WindowState::Tiling),
      RectDelta::zero(),
      None,
      placement.clone(),
      false,
      Vec::new(),
      None,
    );
    let diff = NonTilingWindow::new(
      None,
      diff_native.native().clone(),
      properties("unowned diff"),
      WindowState::Floating(wm_common::FloatingStateConfig::default()),
      Some(WindowState::Tiling),
      RectDelta::zero(),
      None,
      placement,
      false,
      Vec::new(),
      None,
    );
    let workspace_container: Container = workspace.clone().into();
    attach_container(
      &fullscreen.clone().into(),
      &workspace_container,
      None,
    )
    .expect("attach fullscreen");
    attach_container(&tiled.clone().into(), &workspace_container, None)
      .expect("attach tiled");
    attach_container(&peer.clone().into(), &workspace_container, None)
      .expect("attach floating peer");
    attach_container(&diff.clone().into(), &workspace_container, None)
      .expect("attach diff");
    set_focused_descendant(&fullscreen.clone().into(), None);
    set_focused_descendant(&diff.clone().into(), None);
    state.apply_normal_stack_operation(
      workspace.id(),
      StackOperation::Reconcile {
        tiled_window_ids: vec![tiled.native().id()],
        detached_window_ids: vec![diff.native().id(), peer.native().id()],
        owner_by_window: HashMap::new(),
        native_order: vec![
          diff.native().id(),
          tiled.native().id(),
          peer.native().id(),
        ],
      },
    );
    let stack = state
      .normal_z_order_for_workspace(workspace.id())
      .expect("normal band");
    assert_eq!(
      stack,
      vec![diff.native().id(), tiled.native().id(), peer.native().id()],
      "diff stays above the background peers"
    );
    assert!(
      !stack.contains(&fullscreen.native().id()),
      "fullscreen stays outside the normal band"
    );
    assert_eq!(
      diff.native().debug_info().owner_handle,
      None,
      "the diff is an unowned top-level window"
    );

    FullscreenDiffScene {
      workspace,
      fullscreen,
      tiled,
      peer,
      diff,
      natives: vec![
        fullscreen_native,
        tiled_native,
        peer_native,
        diff_native,
      ],
    }
  }

  #[test]
  #[allow(clippy::too_many_lines)] // Assemble a full workspace tree to
                                   // verify recovery selection order.
  fn transient_owned_popup_removal_prefers_managed_owner() {
    let (_event_loop, dispatcher) = EventLoop::new().expect("event loop");
    let (event_tx, _event_rx) = mpsc::unbounded_channel();
    let (exit_tx, _exit_rx) = mpsc::unbounded_channel();
    let mut state = WmState::new(dispatcher, event_tx, exit_tx);

    let display = state
      .dispatcher
      .sorted_displays()
      .expect("test display")
      .into_iter()
      .next()
      .expect("at least one display");
    let monitor_properties = NativeMonitorProperties::try_from(&display)
      .expect("monitor properties");
    let monitor = add_monitor(display, monitor_properties, &mut state)
      .expect("attach test monitor");

    let workspace = Workspace::new(
      WorkspaceConfig {
        name: "owned-popup-removal-test".into(),
        display_name: None,
        bind_to_monitor: None,
        keep_alive: false,
      },
      GapsConfig::default(),
      TilingDirection::Horizontal,
    );
    let workspace_container: Container = workspace.clone().into();
    attach_container(&workspace_container, &monitor.clone().into(), None)
      .expect("attach workspace");

    let owner = TilingWindow::new(
      None,
      NativeWindow::from_handle(1),
      test_properties("managed owner"),
      None,
      RectDelta::zero(),
      Rect::from_xy(0, 0, 100, 100),
      false,
      GapsConfig::default(),
      Vec::new(),
      None,
    );
    let popup = NonTilingWindow::new(
      None,
      NativeWindow::from_handle(3),
      test_properties("owned popup"),
      WindowState::Floating(wm_common::FloatingStateConfig::default()),
      Some(WindowState::Tiling),
      RectDelta::zero(),
      None,
      Rect::from_xy(0, 0, 100, 100),
      false,
      Vec::new(),
      None,
    );
    let detached_peer = NonTilingWindow::new(
      None,
      NativeWindow::from_handle(2),
      test_properties("detached peer"),
      WindowState::Floating(wm_common::FloatingStateConfig::default()),
      Some(WindowState::Tiling),
      RectDelta::zero(),
      None,
      Rect::from_xy(0, 0, 100, 100),
      false,
      Vec::new(),
      None,
    );

    attach_container(&owner.clone().into(), &workspace_container, None)
      .expect("attach owner");
    attach_container(&popup.clone().into(), &workspace_container, None)
      .expect("attach popup");
    attach_container(
      &detached_peer.clone().into(),
      &workspace_container,
      None,
    )
    .expect("attach detached peer");

    let descendants =
      workspace.descendant_focus_order().collect::<Vec<_>>();
    let target = managed_owner_focus_target(&descendants, &workspace, 1)
      .expect("managed owner target");

    assert_eq!(target.id(), owner.id());
    assert_ne!(target.id(), detached_peer.id());

    let removed: WindowContainer = popup.clone().into();
    let stack = [
      popup.native().id(),
      owner.native().id(),
      detached_peer.native().id(),
    ];
    let owner_target = focus_target_after_removal_windows(
      &removed,
      &workspace,
      &descendants,
      Some(owner.native().id().0),
      Some(&stack),
      |_| true,
    )
    .expect("eligible native owner takes precedence");
    assert_eq!(owner_target.id(), owner.id());

    let below_target = focus_target_after_removal_windows(
      &removed,
      &workspace,
      &descendants,
      Some(owner.native().id().0),
      Some(&stack),
      |candidate| candidate.id() != owner.id(),
    )
    .expect("ineligible owner falls through to the saved stack");
    assert_eq!(below_target.id(), detached_peer.id());
  }

  #[test]
  fn recovery_selection_validates_owner_then_walks_saved_stack() {
    let workspace = Workspace::new(
      WorkspaceConfig {
        name: "recovery-order".into(),
        display_name: None,
        bind_to_monitor: None,
        keep_alive: false,
      },
      GapsConfig::default(),
      TilingDirection::Horizontal,
    );
    let workspace_container: Container = workspace.clone().into();
    let owner = TilingWindow::new(
      None,
      NativeWindow::from_handle(1),
      test_properties("owner"),
      None,
      RectDelta::zero(),
      Rect::from_xy(0, 0, 100, 100),
      false,
      GapsConfig::default(),
      Vec::new(),
      None,
    );
    let peer = NonTilingWindow::new(
      None,
      NativeWindow::from_handle(2),
      test_properties("peer"),
      WindowState::Floating(wm_common::FloatingStateConfig::default()),
      Some(WindowState::Tiling),
      RectDelta::zero(),
      None,
      Rect::from_xy(0, 0, 100, 100),
      false,
      Vec::new(),
      None,
    );
    let removed = NonTilingWindow::new(
      None,
      NativeWindow::from_handle(3),
      test_properties("dialog"),
      WindowState::Floating(wm_common::FloatingStateConfig::default()),
      Some(WindowState::Tiling),
      RectDelta::zero(),
      None,
      Rect::from_xy(0, 0, 100, 100),
      false,
      Vec::new(),
      None,
    );
    attach_container(&owner.clone().into(), &workspace_container, None)
      .expect("attach owner");
    attach_container(&peer.clone().into(), &workspace_container, None)
      .expect("attach peer");
    attach_container(&removed.clone().into(), &workspace_container, None)
      .expect("attach removed dialog");

    let removed: WindowContainer = removed.into();
    let descendants = workspace
      .descendant_focus_order()
      .filter(|container| container.id() != removed.id())
      .collect::<Vec<_>>();
    let stack = [
      removed.native().id(),
      owner.native().id(),
      peer.native().id(),
    ];

    let owner_target = focus_target_after_removal_windows(
      &removed,
      &workspace,
      &descendants,
      Some(owner.native().id().0),
      Some(&stack),
      |_| true,
    )
    .expect("eligible owner is preferred");
    assert_eq!(owner_target.id(), owner.id());

    let next_below = focus_target_after_removal_windows(
      &removed,
      &workspace,
      &descendants,
      Some(owner.native().id().0),
      Some(&stack),
      |candidate| candidate.id() != owner.id(),
    )
    .expect("ineligible owner is skipped");
    assert_eq!(next_below.id(), peer.id());

    let missing_removed = focus_target_after_removal_windows(
      &removed,
      &workspace,
      &descendants,
      None,
      Some(&[owner.native().id(), peer.native().id()]),
      |_| true,
    )
    .expect("focus history is used when the removed atom is absent");
    assert_eq!(missing_removed.id(), owner.id());
  }

  /// Fullscreen parent, unowned floating diff, and a background tiled
  /// peer.
  ///
  /// The diff sits in the normal band above the peer. The fullscreen
  /// window is outside that band, but it is the previous focus.
  #[test]
  fn closing_unowned_floating_over_fullscreen_prefers_fullscreen_parent() {
    use wm_common::FullscreenStateConfig;

    let workspace = Workspace::new(
      WorkspaceConfig {
        name: "fullscreen-diff-close".into(),
        display_name: None,
        bind_to_monitor: None,
        keep_alive: false,
      },
      GapsConfig::default(),
      TilingDirection::Horizontal,
    );
    let workspace_container: Container = workspace.clone().into();
    let fullscreen = NonTilingWindow::new(
      None,
      NativeWindow::from_handle(1),
      test_properties("fullscreen parent"),
      WindowState::Fullscreen(FullscreenStateConfig {
        maximized: false,
        shown_on_top: false,
      }),
      Some(WindowState::Tiling),
      RectDelta::zero(),
      None,
      Rect::from_xy(0, 0, 100, 100),
      false,
      Vec::new(),
      None,
    );
    let tiled = TilingWindow::new(
      None,
      NativeWindow::from_handle(2),
      test_properties("tiled peer"),
      None,
      RectDelta::zero(),
      Rect::from_xy(0, 0, 100, 100),
      false,
      GapsConfig::default(),
      Vec::new(),
      None,
    );
    let diff = NonTilingWindow::new(
      None,
      NativeWindow::from_handle(3),
      test_properties("unowned diff"),
      WindowState::Floating(wm_common::FloatingStateConfig::default()),
      Some(WindowState::Tiling),
      RectDelta::zero(),
      None,
      Rect::from_xy(0, 0, 100, 100),
      false,
      Vec::new(),
      None,
    );
    attach_container(
      &fullscreen.clone().into(),
      &workspace_container,
      None,
    )
    .expect("attach fullscreen");
    attach_container(&tiled.clone().into(), &workspace_container, None)
      .expect("attach tiled peer");
    attach_container(&diff.clone().into(), &workspace_container, None)
      .expect("attach diff");
    set_focused_descendant(&fullscreen.clone().into(), None);
    set_focused_descendant(&diff.clone().into(), None);

    let removed: WindowContainer = diff.into();
    let descendants = workspace
      .descendant_focus_order()
      .filter(|descendant| descendant.id() != removed.id())
      .collect::<Vec<_>>();
    // Normal band: unowned diff above the tiled peer. Fullscreen is
    // absent.
    let stack = [removed.native().id(), tiled.native().id()];
    let target = focus_target_after_removal_windows(
      &removed,
      &workspace,
      &descendants,
      None,
      Some(&stack),
      |_| true,
    )
    .expect("focus target");

    assert_eq!(target.id(), fullscreen.id());
    assert_ne!(target.id(), tiled.id());
  }

  #[test]
  fn closing_unowned_floating_over_fullscreen_prefers_parent_over_floating_peer(
  ) {
    use wm_common::FullscreenStateConfig;

    let workspace = Workspace::new(
      WorkspaceConfig {
        name: "fullscreen-floating-peer".into(),
        display_name: None,
        bind_to_monitor: None,
        keep_alive: false,
      },
      GapsConfig::default(),
      TilingDirection::Horizontal,
    );
    let workspace_container: Container = workspace.clone().into();
    let fullscreen = NonTilingWindow::new(
      None,
      NativeWindow::from_handle(1),
      test_properties("fullscreen parent"),
      WindowState::Fullscreen(FullscreenStateConfig {
        maximized: false,
        shown_on_top: false,
      }),
      Some(WindowState::Tiling),
      RectDelta::zero(),
      None,
      Rect::from_xy(0, 0, 100, 100),
      false,
      Vec::new(),
      None,
    );
    let peer = NonTilingWindow::new(
      None,
      NativeWindow::from_handle(2),
      test_properties("floating peer"),
      WindowState::Floating(wm_common::FloatingStateConfig::default()),
      Some(WindowState::Tiling),
      RectDelta::zero(),
      None,
      Rect::from_xy(0, 0, 100, 100),
      false,
      Vec::new(),
      None,
    );
    let diff = NonTilingWindow::new(
      None,
      NativeWindow::from_handle(3),
      test_properties("unowned diff"),
      WindowState::Floating(wm_common::FloatingStateConfig::default()),
      Some(WindowState::Tiling),
      RectDelta::zero(),
      None,
      Rect::from_xy(0, 0, 100, 100),
      false,
      Vec::new(),
      None,
    );
    attach_container(
      &fullscreen.clone().into(),
      &workspace_container,
      None,
    )
    .expect("attach fullscreen");
    attach_container(&peer.clone().into(), &workspace_container, None)
      .expect("attach peer");
    attach_container(&diff.clone().into(), &workspace_container, None)
      .expect("attach diff");
    set_focused_descendant(&fullscreen.clone().into(), None);
    set_focused_descendant(&diff.clone().into(), None);

    let removed: WindowContainer = diff.into();
    let descendants = workspace
      .descendant_focus_order()
      .filter(|descendant| descendant.id() != removed.id())
      .collect::<Vec<_>>();
    let stack = [removed.native().id(), peer.native().id()];
    let target = focus_target_after_removal_windows(
      &removed,
      &workspace,
      &descendants,
      None,
      Some(&stack),
      |_| true,
    )
    .expect("focus target");

    assert_eq!(target.id(), fullscreen.id());
    assert_ne!(target.id(), peer.id());
  }

  #[test]
  fn normal_stack_fallback_wins_when_mru_is_in_the_stack() {
    let workspace = Workspace::new(
      WorkspaceConfig {
        name: "normal-stack-fallback".into(),
        display_name: None,
        bind_to_monitor: None,
        keep_alive: false,
      },
      GapsConfig::default(),
      TilingDirection::Horizontal,
    );
    let workspace_container: Container = workspace.clone().into();
    let tiled = TilingWindow::new(
      None,
      NativeWindow::from_handle(1),
      test_properties("mru tiled"),
      None,
      RectDelta::zero(),
      Rect::from_xy(0, 0, 100, 100),
      false,
      GapsConfig::default(),
      Vec::new(),
      None,
    );
    let peer = NonTilingWindow::new(
      None,
      NativeWindow::from_handle(2),
      test_properties("stack peer"),
      WindowState::Floating(wm_common::FloatingStateConfig::default()),
      Some(WindowState::Tiling),
      RectDelta::zero(),
      None,
      Rect::from_xy(0, 0, 100, 100),
      false,
      Vec::new(),
      None,
    );
    let diff = NonTilingWindow::new(
      None,
      NativeWindow::from_handle(3),
      test_properties("diff"),
      WindowState::Floating(wm_common::FloatingStateConfig::default()),
      Some(WindowState::Tiling),
      RectDelta::zero(),
      None,
      Rect::from_xy(0, 0, 100, 100),
      false,
      Vec::new(),
      None,
    );
    attach_container(&tiled.clone().into(), &workspace_container, None)
      .expect("attach tiled");
    attach_container(&peer.clone().into(), &workspace_container, None)
      .expect("attach peer");
    attach_container(&diff.clone().into(), &workspace_container, None)
      .expect("attach diff");
    // Tiled is the MRU window and is in the normal band, but the band
    // slot directly under the diff is the floating peer.
    set_focused_descendant(&tiled.clone().into(), None);
    set_focused_descendant(&diff.clone().into(), None);

    let removed: WindowContainer = diff.into();
    let descendants = workspace
      .descendant_focus_order()
      .filter(|descendant| descendant.id() != removed.id())
      .collect::<Vec<_>>();
    let stack = [
      removed.native().id(),
      peer.native().id(),
      tiled.native().id(),
    ];
    let target = focus_target_after_removal_windows(
      &removed,
      &workspace,
      &descendants,
      None,
      Some(&stack),
      |_| true,
    )
    .expect("focus target");

    assert_eq!(target.id(), peer.id());
    assert_ne!(target.id(), tiled.id());
  }

  #[test]
  fn owned_dialog_prefers_fullscreen_owner_over_stack_peer() {
    use wm_common::FullscreenStateConfig;

    let workspace = Workspace::new(
      WorkspaceConfig {
        name: "owned-fullscreen".into(),
        display_name: None,
        bind_to_monitor: None,
        keep_alive: false,
      },
      GapsConfig::default(),
      TilingDirection::Horizontal,
    );
    let workspace_container: Container = workspace.clone().into();
    let owner = NonTilingWindow::new(
      None,
      NativeWindow::from_handle(1),
      test_properties("fullscreen owner"),
      WindowState::Fullscreen(FullscreenStateConfig {
        maximized: false,
        shown_on_top: false,
      }),
      Some(WindowState::Tiling),
      RectDelta::zero(),
      None,
      Rect::from_xy(0, 0, 100, 100),
      false,
      Vec::new(),
      None,
    );
    let peer = TilingWindow::new(
      None,
      NativeWindow::from_handle(2),
      test_properties("tiled peer"),
      None,
      RectDelta::zero(),
      Rect::from_xy(0, 0, 100, 100),
      false,
      GapsConfig::default(),
      Vec::new(),
      None,
    );
    let dialog = NonTilingWindow::new(
      None,
      NativeWindow::from_handle(3),
      test_properties("owned dialog"),
      WindowState::Floating(wm_common::FloatingStateConfig::default()),
      Some(WindowState::Tiling),
      RectDelta::zero(),
      None,
      Rect::from_xy(0, 0, 100, 100),
      false,
      Vec::new(),
      None,
    );
    attach_container(&owner.clone().into(), &workspace_container, None)
      .expect("attach owner");
    attach_container(&peer.clone().into(), &workspace_container, None)
      .expect("attach peer");
    attach_container(&dialog.clone().into(), &workspace_container, None)
      .expect("attach dialog");
    set_focused_descendant(&peer.clone().into(), None);
    set_focused_descendant(&dialog.clone().into(), None);

    let removed: WindowContainer = dialog.into();
    let descendants = workspace
      .descendant_focus_order()
      .filter(|descendant| descendant.id() != removed.id())
      .collect::<Vec<_>>();
    let stack = [removed.native().id(), peer.native().id()];
    let target = focus_target_after_removal_windows(
      &removed,
      &workspace,
      &descendants,
      Some(owner.native().id().0),
      Some(&stack),
      |_| true,
    )
    .expect("focus target");

    assert_eq!(target.id(), owner.id());
    assert_ne!(target.id(), peer.id());
  }

  #[test]
  fn minimized_or_stale_fullscreen_is_skipped_for_stack_peer() {
    use wm_common::FullscreenStateConfig;

    let workspace = Workspace::new(
      WorkspaceConfig {
        name: "skip-stale-fullscreen".into(),
        display_name: None,
        bind_to_monitor: None,
        keep_alive: false,
      },
      GapsConfig::default(),
      TilingDirection::Horizontal,
    );
    let workspace_container: Container = workspace.clone().into();
    let fullscreen = NonTilingWindow::new(
      None,
      NativeWindow::from_handle(1),
      test_properties("fullscreen parent"),
      WindowState::Fullscreen(FullscreenStateConfig {
        maximized: false,
        shown_on_top: false,
      }),
      Some(WindowState::Tiling),
      RectDelta::zero(),
      None,
      Rect::from_xy(0, 0, 100, 100),
      false,
      Vec::new(),
      None,
    );
    let tiled = TilingWindow::new(
      None,
      NativeWindow::from_handle(2),
      test_properties("tiled peer"),
      None,
      RectDelta::zero(),
      Rect::from_xy(0, 0, 100, 100),
      false,
      GapsConfig::default(),
      Vec::new(),
      None,
    );
    let diff = NonTilingWindow::new(
      None,
      NativeWindow::from_handle(3),
      test_properties("unowned diff"),
      WindowState::Floating(wm_common::FloatingStateConfig::default()),
      Some(WindowState::Tiling),
      RectDelta::zero(),
      None,
      Rect::from_xy(0, 0, 100, 100),
      false,
      Vec::new(),
      None,
    );
    attach_container(
      &fullscreen.clone().into(),
      &workspace_container,
      None,
    )
    .expect("attach fullscreen");
    attach_container(&tiled.clone().into(), &workspace_container, None)
      .expect("attach tiled");
    attach_container(&diff.clone().into(), &workspace_container, None)
      .expect("attach diff");
    set_focused_descendant(&fullscreen.clone().into(), None);
    set_focused_descendant(&diff.clone().into(), None);

    let removed: WindowContainer = diff.into();
    let descendants = workspace
      .descendant_focus_order()
      .filter(|descendant| descendant.id() != removed.id())
      .collect::<Vec<_>>();
    let stack = [removed.native().id(), tiled.native().id()];
    let fullscreen_id = fullscreen.id();
    let minimized = focus_target_after_removal_windows(
      &removed,
      &workspace,
      &descendants,
      None,
      Some(&stack),
      |candidate| candidate.id() != fullscreen_id,
    )
    .expect("minimized fullscreen is skipped");
    assert_eq!(minimized.id(), tiled.id());

    let stale = focus_target_after_removal_windows(
      &removed,
      &workspace,
      &descendants,
      None,
      Some(&stack),
      |candidate| {
        candidate.id() != fullscreen_id
          && candidate.state() != WindowState::Minimized
      },
    )
    .expect("stale fullscreen is skipped");
    assert_eq!(stale.id(), tiled.id());
  }

  #[test]
  fn closing_floating_diff_returns_to_previous_tiled_focus() {
    let (_event_loop, dispatcher) = EventLoop::new().expect("event loop");
    let (event_tx, _event_rx) = mpsc::unbounded_channel();
    let (exit_tx, _exit_rx) = mpsc::unbounded_channel();
    let mut state = WmState::new(dispatcher, event_tx, exit_tx);

    let display = state
      .dispatcher
      .sorted_displays()
      .expect("test display")
      .into_iter()
      .next()
      .expect("at least one display");
    let monitor_properties = NativeMonitorProperties::try_from(&display)
      .expect("monitor properties");
    let monitor = add_monitor(display, monitor_properties, &mut state)
      .expect("attach test monitor");

    let workspace = Workspace::new(
      WorkspaceConfig {
        name: "p4diff-close-focus".into(),
        display_name: None,
        bind_to_monitor: None,
        keep_alive: false,
      },
      GapsConfig::default(),
      TilingDirection::Horizontal,
    );
    let workspace_container: Container = workspace.clone().into();
    attach_container(&workspace_container, &monitor.clone().into(), None)
      .expect("attach workspace");

    let p4v = TilingWindow::new(
      None,
      NativeWindow::from_handle(1),
      test_properties("p4v"),
      None,
      RectDelta::zero(),
      Rect::from_xy(0, 0, 100, 100),
      false,
      GapsConfig::default(),
      Vec::new(),
      None,
    );
    let visual_studio = NonTilingWindow::new(
      None,
      NativeWindow::from_handle(2),
      test_properties("devenv"),
      WindowState::Floating(wm_common::FloatingStateConfig::default()),
      Some(WindowState::Tiling),
      RectDelta::zero(),
      None,
      Rect::from_xy(0, 0, 100, 100),
      false,
      Vec::new(),
      None,
    );
    let p4merge = NonTilingWindow::new(
      None,
      NativeWindow::from_handle(3),
      test_properties("p4merge"),
      WindowState::Floating(wm_common::FloatingStateConfig::default()),
      Some(WindowState::Tiling),
      RectDelta::zero(),
      None,
      Rect::from_xy(0, 0, 100, 100),
      false,
      Vec::new(),
      None,
    );

    attach_container(&p4v.clone().into(), &workspace_container, None)
      .expect("attach p4v");
    attach_container(
      &visual_studio.clone().into(),
      &workspace_container,
      None,
    )
    .expect("attach visual studio");
    attach_container(&p4merge.clone().into(), &workspace_container, None)
      .expect("attach p4merge");

    // Visual Studio was focused earlier. P4V is focused, then P4Merge
    // opens on top. Closing P4Merge must return to P4V, not Visual Studio.
    set_focused_descendant(&visual_studio.clone().into(), None);
    set_focused_descendant(&p4v.clone().into(), None);
    set_focused_descendant(&p4merge.clone().into(), None);

    let removed: WindowContainer = p4merge.into();
    let descendants = workspace
      .descendant_focus_order()
      .filter(|descendant| descendant.id() != removed.id())
      .collect::<Vec<_>>();
    let target = focus_target_after_removal_windows(
      &removed,
      &workspace,
      &descendants,
      None,
      None,
      |_| true,
    )
    .expect("focus target");

    assert_eq!(target.id(), p4v.id());
    assert_ne!(target.id(), visual_studio.id());
  }

  #[test]
  fn startup_z_order_reconcile_is_not_suspended() {
    let (_event_loop, dispatcher) = EventLoop::new().expect("event loop");
    let (event_tx, _event_rx) = mpsc::unbounded_channel();
    let (exit_tx, _exit_rx) = mpsc::unbounded_channel();
    let mut state = WmState::new(dispatcher, event_tx, exit_tx);
    state
      .ignored_windows
      .push(NativeWindow::from_handle(2_688_654));
    state.ignored_native_foreground = Some(WindowId(2_688_654));
    state.startup_z_order_pending = true;

    assert!(!state.ignored_foreground_suspends_z_order());
    assert!(!state.startup_z_order_pending);
    assert_eq!(state.ignored_native_foreground, None);
  }
}

#[cfg(all(test, target_os = "windows"))]
pub(crate) use tests::{
  arrange_fullscreen_diff_scene, FullscreenDiffOptions,
};
