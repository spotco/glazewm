use std::collections::VecDeque;

use anyhow::Context;
use tracing::info;
use uuid::Uuid;
use wm_common::{try_warn, WindowRuleEvent, WindowState, WmEvent};
use wm_platform::{NativeWindow, RectDelta};

use crate::{
  commands::{
    container::{attach_container, set_focused_descendant},
    window::run_window_rules,
  },
  models::{
    Container, Monitor, NativeWindowProperties, NonTilingWindow,
    TilingWindow, WindowContainer,
  },
  traits::{CommonGetters, PositionGetters, WindowGetters},
  user_config::UserConfig,
  wm_state::WmState,
};

pub fn manage_window(
  native_window: NativeWindow,
  target_parent: Option<Container>,
  state: &mut WmState,
  config: &mut UserConfig,
) -> anyhow::Result<()> {
  let Some(native_properties) =
    check_is_manageable(&native_window).unwrap_or(None)
  else {
    return Ok(());
  };

  manage_window_with_properties(
    native_window,
    native_properties,
    target_parent,
    state,
    config,
  )
}

fn manage_window_with_properties(
  native_window: NativeWindow,
  native_properties: NativeWindowProperties,
  target_parent: Option<Container>,
  state: &mut WmState,
  config: &mut UserConfig,
) -> anyhow::Result<()> {
  let prev_focused = state.focused_container();
  let prev_workspace_id = prev_focused
    .as_ref()
    .and_then(|container| container.workspace().map(|ws| ws.id()));

  // Create the window instance. This may fail if the window handle has
  // already been destroyed.
  let window = try_warn!(create_window(
    native_window,
    native_properties,
    target_parent,
    state,
    config
  ));

  // Snapshot pre-manage focus order on all ancestors of the newly attached
  // window before `set_focused_descendant` runs. A `Manage` window rule
  // can move the window out of its initial parent (e.g. `initial_state:
  // tiling` + `set-floating` moving a window out of a `SplitContainer`
  // onto the workspace, `ignore`, or `move --workspace`), and that
  // transient tiling attachment must not leave the initial split container
  // promoted ahead of the previously focused window (such as a fullscreen
  // parent).
  let initial_window_id = window.id();
  let ancestor_focus_snapshots: Vec<(Container, Vec<Uuid>)> = window
    .ancestors()
    .map(|ancestor| {
      let saved_order = ancestor
        .borrow_child_focus_order()
        .iter()
        .copied()
        .filter(|id| *id != initial_window_id)
        .collect();
      (ancestor, saved_order)
    })
    .collect();

  // Set the newly added window as focus descendant. This means the window
  // rules will be run as if the window is focused.
  set_focused_descendant(&window.clone().into(), None);

  // Window might be detached if `ignore` command has been invoked.
  let updated_window = run_window_rules(
    window.clone(),
    &WindowRuleEvent::Manage,
    state,
    config,
  )?;

  let post_rule_focused = state.focused_container();

  // Restore pre-manage relative focus order on surviving ancestors before
  // applying the post-rule focus target.
  restore_post_manage_focus(
    &ancestor_focus_snapshots,
    prev_focused,
    prev_workspace_id,
    updated_window.as_ref(),
    post_rule_focused,
    state,
  );

  if let Some(window) = updated_window {
    state.layout_history.clear("window managed");
    info!("New window managed: {window}");
    let native_debug = window.native().debug_info();
    crate::commands::general::layout_debug_log(format!(
      "window managed handle={:?} title={:?} class={:?} owner={:?} state={:?}",
      window.native().id(),
      native_debug.title,
      native_debug.class_name,
      native_debug.owner_handle,
      window.state(),
    ));

    state.emit_event(WmEvent::WindowManaged {
      managed_window: window.to_dto()?,
    });

    // OS focus should be set to the newly added window in case it's not
    // already focused.
    state.pending_sync.queue_focus_change();

    // Normally, a `PlatformEvent::WindowFocused` event is what triggers
    // focus effects and workspace reordering to be applied. However, when
    // a window is first launched, this event can come before the
    // window is managed, and so we need to force an update here.
    state.pending_sync.queue_focused_effect_update();
    state.pending_sync.queue_workspace_to_reorder(
      window.workspace().context("No workspace.")?,
    );
    if let Some(workspace) = window.workspace() {
      state.pending_sync.queue_stack_activation(
        &workspace,
        window.id(),
        crate::pending_sync::StackActivationReason::NewWindow,
      );
    }

    // Sibling containers need to be redrawn if the window is tiling.
    state.pending_sync.queue_container_to_redraw(
      if window.state() == WindowState::Tiling {
        window.parent().context("No parent.")?
      } else {
        window.into()
      },
    );
  }

  Ok(())
}

/// Restores pre-manage ancestor focus order and re-applies the post-rule
/// focus target so transient tiling attachment during `Manage` rules
/// cannot leave a split container promoted ahead of the previously focused
/// container.
fn restore_post_manage_focus(
  ancestor_focus_snapshots: &[(Container, Vec<Uuid>)],
  prev_focused: Option<Container>,
  prev_workspace_id: Option<Uuid>,
  updated_window: Option<&WindowContainer>,
  post_rule_focused: Option<Container>,
  state: &mut WmState,
) {
  for (ancestor, saved_order) in ancestor_focus_snapshots {
    restore_container_focus_order(ancestor, saved_order);
  }

  if let Some(window) = updated_window {
    let post_rule_focus_is_new_window = post_rule_focused
      .as_ref()
      .is_some_and(|focused| focused.id() == window.id());

    if post_rule_focus_is_new_window {
      set_focused_descendant(&window.clone().into(), None);
    } else if let Some(focused) = post_rule_focused {
      let moved_off_prev_workspace = prev_workspace_id.is_some()
        && window.workspace().map(|ws| ws.id()) != prev_workspace_id;
      let focused_on_prev_workspace = prev_workspace_id.is_some()
        && focused.workspace().map(|ws| ws.id()) == prev_workspace_id;

      if moved_off_prev_workspace && focused_on_prev_workspace {
        // Commands like `move --workspace <other>` retain focus on the
        // source workspace using `focus_target_after_removal`, which ran
        // while the transient tiling split was still promoted ahead of
        // `prev_focused`.
        if let Some(prev_focused) =
          prev_focused.filter(|container| !container.is_detached())
        {
          set_focused_descendant(&prev_focused, None);
          if state.has_pending_lifecycle_focus_recovery() {
            state.arm_lifecycle_focus_recovery(Some(&prev_focused));
          }
        } else if !focused.is_detached() {
          set_focused_descendant(&focused, None);
        }
      } else if !focused.is_detached() {
        set_focused_descendant(&focused, None);
      }
    }
  } else if let Some(prev_focused) =
    prev_focused.filter(|container| !container.is_detached())
  {
    set_focused_descendant(&prev_focused, None);
  }
}

/// Restores the relative focus order of pre-existing children on
/// `container` while preserving any newly introduced children.
fn restore_container_focus_order(
  container: &Container,
  saved_order: &[Uuid],
) {
  if container.is_detached() {
    return;
  }

  let mut focus_order = container.borrow_child_focus_order_mut();
  let mut restored = VecDeque::with_capacity(focus_order.len());

  for id in saved_order {
    if focus_order.contains(id) {
      restored.push_back(*id);
    }
  }

  for id in focus_order.iter() {
    if !restored.contains(id) {
      restored.push_back(*id);
    }
  }

  *focus_order = restored;
}

/// Checks if a window is manageable and retrieves its native properties.
///
/// Returns `Ok(Some(properties))` if the window is manageable and its
/// properties were retrieved successfully.
pub(crate) fn check_is_manageable(
  native_window: &NativeWindow,
) -> anyhow::Result<Option<NativeWindowProperties>> {
  if !native_window.is_visible()? {
    return Ok(None);
  }

  #[cfg(target_os = "macos")]
  {
    use wm_platform::NativeWindowExtMacOs;

    let is_standard_window = native_window.role()? == "AXWindow"
      && native_window.subrole()? == "AXStandardWindow";

    if !is_standard_window {
      return Ok(None);
    }
  }

  // Ensure window has a valid process name, title, etc.
  let native_properties = NativeWindowProperties::try_from(native_window)?;

  #[cfg(target_os = "windows")]
  {
    use wm_platform::{
      NativeWindowWindowsExt, WS_CAPTION, WS_CHILD, WS_EX_NOACTIVATE,
      WS_EX_TOOLWINDOW,
    };

    // TODO: Temporary fix for managing Flow Launcher until a force manage
    // command is added.
    let is_flow_launcher = native_properties.process_name
      == "Flow.Launcher"
      && native_properties.title == "Flow.Launcher";

    if !is_flow_launcher {
      // Ensure window is top-level (i.e. not a child window). Ignore
      // windows that cannot be focused or if they're unavailable in
      // task switcher (alt+tab menu).
      if native_window.has_window_style(WS_CHILD)
        || native_window
          .has_window_style_ex(WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW)
      {
        return Ok(None);
      }

      // Some applications spawn top-level windows for menus that
      // should be ignored. This includes the autocomplete popup in
      // Notepad++ and title bar menu in Keepass. Although not
      // foolproof, these can typically be identified by having an
      // owner window and no title bar.
      if native_window.has_owner_window()
        && !native_window.has_window_style(WS_CAPTION)
      {
        return Ok(None);
      }
    }
  }

  Ok(Some(native_properties))
}

fn create_window(
  native_window: NativeWindow,
  native_properties: NativeWindowProperties,
  target_parent: Option<Container>,
  state: &mut WmState,
  config: &UserConfig,
) -> anyhow::Result<WindowContainer> {
  let nearest_monitor = state
    .nearest_monitor(&native_window)
    .context("No nearest monitor.")?;

  let nearest_workspace = nearest_monitor
    .displayed_workspace()
    .context("No nearest workspace.")?;

  let gaps_config = config.value.gaps.clone();
  let window_state =
    window_state_to_create(&native_properties, &nearest_monitor, config)?;

  // Attach the new window as the first child of the target parent (if
  // provided), otherwise, add as a sibling of the focused container.
  let (target_parent, target_index) = match target_parent {
    Some(parent) => (parent, 0),
    None => insertion_target(&window_state, state)?,
  };

  let target_workspace =
    target_parent.workspace().context("No target workspace.")?;

  let prefers_centered = config
    .value
    .window_behavior
    .state_defaults
    .floating
    .centered;

  // Calculate where window should be placed when floating is enabled. Use
  // the original width/height of the window and optionally position it in
  // the center of the workspace.
  let is_same_workspace = nearest_workspace.id() == target_workspace.id();
  let floating_placement = {
    let placement = if !is_same_workspace || prefers_centered {
      native_properties
        .frame
        .translate_to_center(&target_workspace.to_rect()?)
    } else {
      native_properties.frame.clone()
    };

    // Clamp the window size to be within the workspace's outer gaps. 10px
    // is arbitrary - helps differentiate from tiling windows.
    let max_workspace_rect = target_workspace.max_workspace_rect()?;
    placement.clamp_size(
      max_workspace_rect.width() - 10,
      max_workspace_rect.height() - 10,
    )
  };

  // Window has no border delta unless it's later changed via the
  // `adjust_borders` command.
  let border_delta = RectDelta::zero();

  let window_container: WindowContainer = match window_state {
    WindowState::Tiling => TilingWindow::new(
      None,
      native_window,
      native_properties,
      None,
      border_delta,
      floating_placement,
      false,
      gaps_config,
      Vec::new(),
      None,
    )
    .into(),
    _ => NonTilingWindow::new(
      None,
      native_window,
      native_properties,
      window_state,
      None,
      border_delta,
      None,
      floating_placement,
      !prefers_centered,
      Vec::new(),
      None,
    )
    .into(),
  };

  attach_container(
    &window_container.clone().into(),
    &target_parent,
    Some(target_index),
  )?;

  // The OS might spawn the window on a different monitor to the target
  // parent, so adjustments might need to be made because of DPI.
  if nearest_monitor
    .has_dpi_difference(&window_container.clone().into())?
  {
    window_container.set_has_pending_dpi_adjustment(true);
  }

  Ok(window_container)
}

/// Gets the initial state for a window based on its native state.
///
/// Note that maximized windows are initialized as tiling.
fn window_state_to_create(
  native_properties: &NativeWindowProperties,
  nearest_monitor: &Monitor,
  config: &UserConfig,
) -> anyhow::Result<WindowState> {
  if native_properties.is_minimized {
    return Ok(WindowState::Minimized);
  }

  let nearest_workspace = nearest_monitor
    .displayed_workspace()
    .context("No workspace.")?;

  // Only initialize as fullscreen if the window *exceeds* the workspace
  // bounds (due to the 1px inset).
  //
  // For example, with 0px outer gaps and a window that covers the entire
  // workspace, it would still not be initialized as fullscreen. The window
  // needs to be within the workspace's outer gaps by at least 1px on each
  // side.
  if !native_properties.is_maximized
    && native_properties
      .frame
      .inset(1)
      .contains_rect(&nearest_workspace.max_workspace_rect()?)
  {
    return Ok(WindowState::Fullscreen(
      config
        .value
        .window_behavior
        .state_defaults
        .fullscreen
        .clone(),
    ));
  }

  // Initialize windows that can't be resized as floating.
  if !native_properties.is_resizable {
    return Ok(WindowState::Floating(
      config.value.window_behavior.state_defaults.floating.clone(),
    ));
  }

  Ok(WindowState::default_from_config(&config.value))
}

/// Gets where to insert a new window in the container tree.
///
/// Rules:
/// - For non-tiling windows: Always append to the workspace.
/// - For tiling windows:
///   1. Try to insert after the focused tiling window if one exists.
///   2. If a non-tiling window is focused, try to insert after the first
///      tiling window found.
///   3. If no tiling windows exist, append to the workspace.
///
/// Returns tuple of (parent container, insertion index).
fn insertion_target(
  window_state: &WindowState,
  state: &WmState,
) -> anyhow::Result<(Container, usize)> {
  let focused_container =
    state.focused_container().context("No focused container.")?;

  let focused_workspace =
    focused_container.workspace().context("No workspace.")?;

  // For tiling windows, try to find a suitable tiling window to insert
  // next to.
  if *window_state == WindowState::Tiling {
    let sibling = match focused_container {
      Container::TilingWindow(_) => Some(focused_container),
      _ => focused_workspace
        .descendant_focus_order()
        .find(Container::is_tiling_window),
    };

    if let Some(sibling) = sibling {
      return Ok((
        sibling.parent().context("No parent.")?,
        sibling.index() + 1,
      ));
    }
  }

  // Default to appending to workspace.
  Ok((
    focused_workspace.clone().into(),
    focused_workspace.child_count(),
  ))
}

#[cfg(all(test, target_os = "windows"))]
mod tests {
  use tokio::sync::mpsc;
  use wm_common::{
    FloatingStateConfig, FullscreenStateConfig, GapsConfig,
    TilingDirection, WindowState, WorkspaceConfig,
  };
  use wm_platform::{EventLoop, Rect, RectDelta};

  use super::*;
  use crate::{
    commands::{
      container::attach_container, monitor::add_monitor,
      window::unmanage_window_at,
    },
    events::handle_window_focused,
    models::{NativeMonitorProperties, SplitContainer, Workspace},
    test_utils::TestNativeWindow,
  };

  struct P4vWorkspaceScene {
    workspace: Workspace,
    split_terminal: SplitContainer,
    split_tools: SplitContainer,
    terminal: TilingWindow,
    p4d: TilingWindow,
    p4v: NonTilingWindow,
    _natives: Vec<TestNativeWindow>,
  }

  fn test_state() -> (EventLoop, WmState) {
    let (event_loop, dispatcher) = EventLoop::new().expect("event loop");
    let (event_tx, _event_rx) = mpsc::unbounded_channel();
    let (exit_tx, _exit_rx) = mpsc::unbounded_channel();
    (event_loop, WmState::new(dispatcher, event_tx, exit_tx))
  }

  fn test_config_with_rules(rules_yaml: &str) -> UserConfig {
    let path = std::env::temp_dir().join(format!(
      "glazewm-manage-window-test-{}.yaml",
      uuid::Uuid::new_v4()
    ));
    let rules_block = if rules_yaml.trim().is_empty() {
      "window_rules: []".to_string()
    } else {
      format!("window_rules:\n{rules_yaml}")
    };
    let yaml = format!(
      "general:\n  cursor_jump:\n    enabled: false\nwindow_behavior:\n  initial_state: tiling\nworkspaces:\n  - name: '1'\n    keep_alive: true\n  - name: '2'\n    keep_alive: true\n{rules_block}\n"
    );
    std::fs::write(&path, yaml).expect("write test config");
    let config = UserConfig::new(Some(path.clone())).expect("test config");
    let _ = std::fs::remove_file(&path);
    config
  }

  fn window_properties(
    process_name: &str,
    title: &str,
    class_name: &str,
  ) -> NativeWindowProperties {
    NativeWindowProperties {
      title: title.into(),
      class_name: class_name.into(),
      process_name: process_name.into(),
      process_path: None,
      frame: Rect::from_xy(100, 100, 800, 600),
      is_minimized: false,
      is_maximized: false,
      is_resizable: true,
      shadow_borders: RectDelta::zero(),
    }
  }

  /// Arranges a workspace matching the real ASUS P4V layout:
  /// two tiled `SplitContainer`s plus a focused fullscreen `p4v` window.
  #[allow(clippy::too_many_lines)]
  fn arrange_p4v_with_tiled_splits(
    state: &mut WmState,
    p4v_state: WindowState,
  ) -> P4vWorkspaceScene {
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
        name: "1".into(),
        display_name: None,
        bind_to_monitor: None,
        keep_alive: true,
      },
      GapsConfig::default(),
      TilingDirection::Horizontal,
    );
    attach_container(&workspace.clone().into(), &monitor.into(), None)
      .expect("attach workspace");

    let split_tools = SplitContainer::new(
      TilingDirection::Vertical,
      GapsConfig::default(),
    );
    let split_terminal = SplitContainer::new(
      TilingDirection::Vertical,
      GapsConfig::default(),
    );
    let workspace_container: Container = workspace.clone().into();
    attach_container(
      &split_tools.clone().into(),
      &workspace_container,
      None,
    )
    .expect("attach tools split");
    attach_container(
      &split_terminal.clone().into(),
      &workspace_container,
      None,
    )
    .expect("attach terminal split");

    let notepad_native = TestNativeWindow::new();
    let server_native = TestNativeWindow::new();
    let terminal_native = TestNativeWindow::new();
    let p4v_native = TestNativeWindow::new();
    let placement = Rect::from_xy(100, 100, 800, 600);

    let notepad = TilingWindow::new(
      None,
      notepad_native.native().clone(),
      window_properties("Notepad", "notes.txt", "Notepad"),
      None,
      RectDelta::zero(),
      placement.clone(),
      false,
      GapsConfig::default(),
      Vec::new(),
      None,
    );
    let p4d = TilingWindow::new(
      None,
      server_native.native().clone(),
      window_properties(
        "WindowsTerminal",
        "p4d.exe",
        "CASCADIA_HOSTING_WINDOW_CLASS",
      ),
      None,
      RectDelta::zero(),
      placement.clone(),
      false,
      GapsConfig::default(),
      Vec::new(),
      None,
    );
    let terminal = TilingWindow::new(
      None,
      terminal_native.native().clone(),
      window_properties(
        "WindowsTerminal",
        "glazewm",
        "CASCADIA_HOSTING_WINDOW_CLASS",
      ),
      None,
      RectDelta::zero(),
      placement.clone(),
      false,
      GapsConfig::default(),
      Vec::new(),
      None,
    );
    let p4v = NonTilingWindow::new(
      None,
      p4v_native.native().clone(),
      window_properties("p4v", "Perforce P4V", "Qt686QWindowIcon"),
      p4v_state,
      Some(WindowState::Floating(FloatingStateConfig::default())),
      RectDelta::zero(),
      None,
      placement,
      false,
      Vec::new(),
      None,
    );

    attach_container(&notepad.into(), &split_tools.clone().into(), None)
      .expect("attach notepad");
    attach_container(
      &p4d.clone().into(),
      &split_tools.clone().into(),
      None,
    )
    .expect("attach p4d");
    attach_container(
      &terminal.clone().into(),
      &split_terminal.clone().into(),
      None,
    )
    .expect("attach terminal");
    attach_container(&p4v.clone().into(), &workspace_container, None)
      .expect("attach p4v");

    // Establish MRU order: p4v focused, then terminal split, then tools
    // split.
    set_focused_descendant(&p4d.clone().into(), None);
    set_focused_descendant(&terminal.clone().into(), None);
    set_focused_descendant(&p4v.clone().into(), None);

    P4vWorkspaceScene {
      workspace,
      split_terminal,
      split_tools,
      terminal,
      p4d,
      p4v,
      _natives: vec![
        notepad_native,
        server_native,
        terminal_native,
        p4v_native,
      ],
    }
  }

  fn focused_id(state: &WmState) -> uuid::Uuid {
    state.focused_container().expect("focused container").id()
  }

  fn p4merge_set_floating_rules() -> &'static str {
    "  - commands: ['set-floating']\n    match:\n      - window_process: { equals: 'p4merge' }"
  }

  #[test]
  fn manage_p4merge_set_floating_rule_over_fullscreen_p4v_with_tiled_splits_restores_p4v_on_close(
  ) {
    let (_event_loop, mut state) = test_state();
    let mut config = test_config_with_rules(p4merge_set_floating_rules());
    let scene = arrange_p4v_with_tiled_splits(
      &mut state,
      WindowState::Fullscreen(FullscreenStateConfig {
        maximized: false,
        shown_on_top: false,
      }),
    );

    let p4merge_native = TestNativeWindow::new();
    manage_window_with_properties(
      p4merge_native.native().clone(),
      window_properties(
        "p4merge",
        "Get-NetworkHost.ps1#1 and Get-NetworkHost.ps1 (workspace file) - Perforce P4Merge",
        "Qt686QWindowIcon",
      ),
      None,
      &mut state,
      &mut config,
    )
    .expect("manage p4merge");

    let p4merge = state
      .window_from_native(p4merge_native.native())
      .expect("p4merge managed");
    assert!(
      matches!(p4merge.state(), WindowState::Floating(_)),
      "p4merge should be converted to floating by its Manage rule"
    );
    assert_eq!(focused_id(&state), p4merge.id());

    let workspace_focus_order: Vec<_> = scene
      .workspace
      .borrow_child_focus_order()
      .iter()
      .copied()
      .collect();
    assert_eq!(
      workspace_focus_order,
      vec![
        p4merge.id(),
        scene.p4v.id(),
        scene.split_terminal.id(),
        scene.split_tools.id(),
      ],
      "transient tiling attachment during Manage must not bump the tiled split ahead of fullscreen p4v"
    );

    unmanage_window_at(p4merge, Some(1_000), &mut state)
      .expect("close p4merge");

    assert_eq!(focused_id(&state), scene.p4v.id());
    assert_ne!(focused_id(&state), scene.terminal.id());
    assert_ne!(focused_id(&state), scene.p4d.id());
    assert!(matches!(scene.p4v.state(), WindowState::Fullscreen(_)));
  }

  #[test]
  fn manage_p4merge_set_floating_rule_os_foreground_then_destroy_restores_p4v(
  ) {
    let (_event_loop, mut state) = test_state();
    let mut config = test_config_with_rules(p4merge_set_floating_rules());
    let scene = arrange_p4v_with_tiled_splits(
      &mut state,
      WindowState::Fullscreen(FullscreenStateConfig {
        maximized: false,
        shown_on_top: false,
      }),
    );

    let p4merge_native = TestNativeWindow::new();
    manage_window_with_properties(
      p4merge_native.native().clone(),
      window_properties(
        "p4merge",
        "Get-NetworkHost.ps1#1 and Get-NetworkHost.ps1 (workspace file) - Perforce P4Merge",
        "Qt686QWindowIcon",
      ),
      None,
      &mut state,
      &mut config,
    )
    .expect("manage p4merge");

    let p4merge = state
      .window_from_native(p4merge_native.native())
      .expect("p4merge managed");
    state.apply_normal_stack_operation(
      scene.workspace.id(),
      crate::normal_window_stack::StackOperation::Reconcile {
        tiled_window_ids: vec![
          scene.terminal.native().id(),
          scene.p4d.native().id(),
        ],
        detached_window_ids: vec![p4merge.native().id()],
        owner_by_window: std::collections::HashMap::new(),
        native_order: vec![
          p4merge.native().id(),
          scene.terminal.native().id(),
          scene.p4d.native().id(),
        ],
      },
    );
    let tick = 1_000;

    // Simulate Windows activating the tiled terminal during the close
    // burst right before P4Merge's destroy event arrives.
    handle_window_focused(
      &scene.terminal.native(),
      Some(tick),
      &mut state,
      &mut config,
    )
    .expect("os close-burst foreground");
    unmanage_window_at(p4merge, Some(tick), &mut state)
      .expect("destroy p4merge");

    assert_eq!(focused_id(&state), scene.p4v.id());
  }

  #[test]
  fn manage_set_floating_rule_over_focused_floating_window_with_tiled_splits_restores_floating_on_close(
  ) {
    let (_event_loop, mut state) = test_state();
    let mut config = test_config_with_rules(p4merge_set_floating_rules());
    let scene = arrange_p4v_with_tiled_splits(
      &mut state,
      WindowState::Floating(FloatingStateConfig::default()),
    );

    let p4merge_native = TestNativeWindow::new();
    manage_window_with_properties(
      p4merge_native.native().clone(),
      window_properties("p4merge", "Diff", "Qt686QWindowIcon"),
      None,
      &mut state,
      &mut config,
    )
    .expect("manage p4merge");

    let p4merge = state
      .window_from_native(p4merge_native.native())
      .expect("p4merge managed");
    unmanage_window_at(p4merge, Some(1_000), &mut state)
      .expect("close p4merge");

    assert_eq!(focused_id(&state), scene.p4v.id());
  }

  #[test]
  fn manage_tiling_window_without_floating_rule_keeps_tiling_split_focused(
  ) {
    let (_event_loop, mut state) = test_state();
    let mut config = test_config_with_rules("");
    let scene = arrange_p4v_with_tiled_splits(
      &mut state,
      WindowState::Fullscreen(FullscreenStateConfig {
        maximized: false,
        shown_on_top: false,
      }),
    );

    let editor_native = TestNativeWindow::new();
    manage_window_with_properties(
      editor_native.native().clone(),
      window_properties("Code", "main.rs", "Chrome_WidgetWin_1"),
      None,
      &mut state,
      &mut config,
    )
    .expect("manage tiling editor");

    let editor = state
      .window_from_native(editor_native.native())
      .expect("editor managed");
    assert_eq!(editor.state(), WindowState::Tiling);
    assert_eq!(focused_id(&state), editor.id());
    assert_eq!(
      scene.workspace.borrow_child_focus_order().front().copied(),
      Some(scene.split_terminal.id()),
      "a window that remains tiling inside the split legitimately focuses that split"
    );
  }

  #[test]
  fn manage_ignored_window_over_fullscreen_p4v_with_tiled_splits_preserves_p4v_focus(
  ) {
    let (_event_loop, mut state) = test_state();
    let mut config = test_config_with_rules(
      "  - commands: ['ignore']\n    match:\n      - window_process: { equals: 'helper' }",
    );
    let scene = arrange_p4v_with_tiled_splits(
      &mut state,
      WindowState::Fullscreen(FullscreenStateConfig {
        maximized: false,
        shown_on_top: false,
      }),
    );

    let helper_native = TestNativeWindow::new();
    manage_window_with_properties(
      helper_native.native().clone(),
      window_properties("helper", "Helper Popup", "HelperClass"),
      None,
      &mut state,
      &mut config,
    )
    .expect("manage ignored helper");

    assert!(state.window_from_native(helper_native.native()).is_none());
    assert_eq!(focused_id(&state), scene.p4v.id());
    assert_eq!(
      scene
        .workspace
        .borrow_child_focus_order()
        .iter()
        .copied()
        .collect::<Vec<_>>(),
      vec![
        scene.p4v.id(),
        scene.split_terminal.id(),
        scene.split_tools.id(),
      ]
    );
  }

  #[test]
  fn manage_move_to_other_workspace_rule_over_fullscreen_p4v_preserves_p4v_focus(
  ) {
    let (_event_loop, mut state) = test_state();
    let mut config = test_config_with_rules(
      "  - commands: ['move --workspace 2']\n    match:\n      - window_process: { equals: 'bg_app' }",
    );
    let scene = arrange_p4v_with_tiled_splits(
      &mut state,
      WindowState::Fullscreen(FullscreenStateConfig {
        maximized: false,
        shown_on_top: false,
      }),
    );

    let bg_native = TestNativeWindow::new();
    manage_window_with_properties(
      bg_native.native().clone(),
      window_properties("bg_app", "Background Tool", "BgClass"),
      None,
      &mut state,
      &mut config,
    )
    .expect("manage bg_app");

    let bg_window = state
      .window_from_native(bg_native.native())
      .expect("bg_app managed");
    assert_eq!(
      bg_window.workspace().expect("bg workspace").config().name,
      "2"
    );
    assert_eq!(focused_id(&state), scene.p4v.id());
    assert_eq!(
      scene
        .workspace
        .borrow_child_focus_order()
        .iter()
        .copied()
        .collect::<Vec<_>>(),
      vec![
        scene.p4v.id(),
        scene.split_terminal.id(),
        scene.split_tools.id(),
      ]
    );
  }

  #[test]
  fn manage_move_and_focus_other_workspace_rule_preserves_source_workspace_order(
  ) {
    let (_event_loop, mut state) = test_state();
    let mut config = test_config_with_rules(
      "  - commands: ['move --workspace 2', 'focus --workspace 2']\n    match:\n      - window_process: { equals: 'ws2_app' }",
    );
    let scene = arrange_p4v_with_tiled_splits(
      &mut state,
      WindowState::Fullscreen(FullscreenStateConfig {
        maximized: false,
        shown_on_top: false,
      }),
    );

    let app_native = TestNativeWindow::new();
    manage_window_with_properties(
      app_native.native().clone(),
      window_properties("ws2_app", "Workspace 2 App", "Ws2Class"),
      None,
      &mut state,
      &mut config,
    )
    .expect("manage ws2_app");

    let app_window = state
      .window_from_native(app_native.native())
      .expect("ws2_app managed");
    assert_eq!(
      app_window.workspace().expect("ws2 workspace").config().name,
      "2"
    );
    assert_eq!(focused_id(&state), app_window.id());
    assert_eq!(
      scene
        .workspace
        .borrow_child_focus_order()
        .iter()
        .copied()
        .collect::<Vec<_>>(),
      vec![
        scene.p4v.id(),
        scene.split_terminal.id(),
        scene.split_tools.id(),
      ]
    );
  }
}
