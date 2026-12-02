use anyhow::Context;
use wm_common::{WindowState, WmEvent};
use wm_platform::WindowId;

use crate::{
  commands::container::{
    detach_container, flatten_child_split_containers,
    set_focused_descendant,
  },
  models::WindowContainer,
  traits::{CommonGetters, WindowGetters},
  wm_state::WmState,
};

#[allow(clippy::needless_pass_by_value)]
pub fn unmanage_window(
  window: WindowContainer,
  state: &mut WmState,
) -> anyhow::Result<()> {
  unmanage_window_at(window, None, state)
}

/// Unmanages `window` using `destroy_event_time_ms` for close-burst focus.
///
/// `destroy_event_time_ms` is the platform `dwEventTime` when the window
/// was destroyed or hidden. `None` skips OS close-fallback rewriting.
#[allow(clippy::needless_pass_by_value)]
pub fn unmanage_window_at(
  window: WindowContainer,
  destroy_event_time_ms: Option<u32>,
  state: &mut WmState,
) -> anyhow::Result<()> {
  // A window can be destroyed while it is part of a Show Desktop session.
  // Do not leave a dead window keeping that transient session alive.
  state.clear_show_desktop_minimized(window.id());
  if state.show_desktop_minimized_count() == 0 {
    state.clear_show_desktop_session();
  }

  state.layout_history.clear("window unmanaged");
  // Create iterator of parent, grandparent, and great-grandparent.
  let ancestors = window.ancestors().take(3).collect::<Vec<_>>();

  // Get container to switch focus to after the window has been removed.
  // A close burst rewrites an OS z-order fallback that already stole
  // logical focus from this window.
  let rewrite =
    removal_focus_rewrite(state, &window, destroy_event_time_ms);
  #[cfg(target_os = "windows")]
  state.clear_focus_handoff_from(window.id());
  let focus_target = state.focus_target_after_removal_inner(
    &window,
    rewrite.assume_focused,
    rewrite.promote_mru,
  );
  let native_debug = window.native().debug_info();
  crate::commands::general::layout_debug_log(format!(
    "window removed handle={:?} title={:?} class={:?} owner={:?} state={:?} focus_target={:?}",
    window.native().id(),
    native_debug.title,
    native_debug.class_name,
    native_debug.owner_handle,
    window.state(),
    focus_target.as_ref().map(CommonGetters::id),
  ));

  detach_container(window.clone().into())?;

  // After detaching the container, flatten any redundant split containers.
  // For example, in the layout V[1 H[2]] where container 1 is detached to
  // become V[H[2]], this will then need to be flattened to V[2].
  for ancestor in ancestors.iter().rev() {
    flatten_child_split_containers(ancestor)?;
  }

  state.emit_event(WmEvent::WindowUnmanaged {
    unmanaged_id: window.id(),
    #[allow(clippy::cast_possible_wrap, clippy::unnecessary_cast)]
    unmanaged_handle: window.native().id().0 as isize,
  });

  // Reassign focus to suitable target.
  if let Some(focus_target) = focus_target {
    set_focused_descendant(&focus_target, None);
    state.pending_sync.queue_focus_change();
    state.arm_focus_recovery(
      Some(&focus_target),
      rewrite.os_successor,
      destroy_event_time_ms,
    );
  }

  // Sibling containers need to be redrawn if the window was tiling.
  if window.state() == WindowState::Tiling {
    let ancestor_to_redraw = ancestors
      .into_iter()
      .find(|ancestor| !ancestor.is_detached())
      .context("No ancestor to redraw.")?;

    state
      .pending_sync
      .queue_containers_to_redraw(ancestor_to_redraw.tiling_children());
  }

  Ok(())
}

struct RemovalFocusRewrite {
  assume_focused: bool,
  promote_mru: Option<uuid::Uuid>,
  os_successor: Option<WindowId>,
}

fn removal_focus_rewrite(
  state: &WmState,
  window: &WindowContainer,
  destroy_event_time_ms: Option<u32>,
) -> RemovalFocusRewrite {
  #[cfg(target_os = "windows")]
  {
    let rewrite = state.close_burst_rewrite(window, destroy_event_time_ms);
    RemovalFocusRewrite {
      assume_focused: rewrite.is_some(),
      promote_mru: rewrite
        .as_ref()
        .and_then(|rewrite| rewrite.promote_mru),
      os_successor: state.os_close_successor(window),
    }
  }
  #[cfg(not(target_os = "windows"))]
  {
    let _ = (state, window, destroy_event_time_ms);
    RemovalFocusRewrite {
      assume_focused: false,
      promote_mru: None,
      os_successor: None,
    }
  }
}

#[cfg(all(test, target_os = "windows"))]
mod tests {
  use tokio::sync::mpsc;
  use wm_platform::EventLoop;

  use super::unmanage_window_at;
  use crate::{
    events::handle_window_focused,
    traits::{CommonGetters, WindowGetters},
    user_config::UserConfig,
    wm_state::{
      arrange_fullscreen_diff_scene, FullscreenDiffOptions, WmState,
    },
  };

  fn test_state() -> (EventLoop, WmState) {
    let (event_loop, dispatcher) = EventLoop::new().expect("event loop");
    let (event_tx, _event_rx) = mpsc::unbounded_channel();
    let (exit_tx, _exit_rx) = mpsc::unbounded_channel();
    (event_loop, WmState::new(dispatcher, event_tx, exit_tx))
  }

  fn test_config() -> UserConfig {
    let path = std::env::temp_dir().join(format!(
      "glazewm-bug3-unmanage-{}.yaml",
      uuid::Uuid::new_v4()
    ));
    let mut config = UserConfig::new(Some(path)).expect("test config");
    config.value.general.cursor_jump.enabled = false;
    config
  }

  fn shown_parent() -> FullscreenDiffOptions {
    FullscreenDiffOptions {
      shown_on_top: false,
      parent_minimized: false,
    }
  }

  fn focused_id(state: &WmState) -> uuid::Uuid {
    state.focused_container().expect("focused container").id()
  }

  #[test]
  fn unmanage_unowned_diff_focuses_fullscreen_parent() {
    let (_event_loop, mut state) = test_state();
    let scene = arrange_fullscreen_diff_scene(&mut state, shown_parent());
    let diff = scene.diff.clone().into();

    unmanage_window_at(diff, Some(1_000), &mut state)
      .expect("unmanage diff");

    assert_eq!(focused_id(&state), scene.fullscreen.id());
    assert_ne!(focused_id(&state), scene.tiled.id());
    assert_ne!(focused_id(&state), scene.peer.id());
  }

  #[test]
  fn os_foreground_then_destroy_restores_fullscreen_parent() {
    let (_event_loop, mut state) = test_state();
    let mut config = test_config();
    let scene = arrange_fullscreen_diff_scene(&mut state, shown_parent());
    let tick = 1_000;

    handle_window_focused(
      &scene.tiled.native(),
      Some(tick),
      &mut state,
      &mut config,
    )
    .expect("os foreground");
    assert_eq!(focused_id(&state), scene.tiled.id());

    unmanage_window_at(scene.diff.clone().into(), Some(tick), &mut state)
      .expect("destroy diff");

    assert_eq!(focused_id(&state), scene.fullscreen.id());
  }

  #[test]
  fn manual_focus_of_successor_before_destroy_is_preserved() {
    use crate::diagnostic_history::{DiagnosticBody, FocusOutcome};

    let (_event_loop, mut state) = test_state();
    let mut config = test_config();
    let scene = arrange_fullscreen_diff_scene(&mut state, shown_parent());
    let destroy_tick = 5_000;
    let handoff_tick = destroy_tick - 50;

    handle_window_focused(
      &scene.tiled.native(),
      Some(handoff_tick),
      &mut state,
      &mut config,
    )
    .expect("manual focus of z-order successor");

    let outcome =
      state.diagnostic_records().iter().rev().find_map(|record| {
        match &record.body {
          DiagnosticBody::Focus { outcome, .. } => Some(*outcome),
          DiagnosticBody::ZOrderReconcile { .. } => None,
        }
      });
    assert!(
      matches!(outcome, Some(FocusOutcome::ManualFocus)),
      "the earlier successor focus is a real manual focus, got {outcome:?}"
    );
    assert_eq!(focused_id(&state), scene.tiled.id());

    unmanage_window_at(
      scene.diff.clone().into(),
      Some(destroy_tick),
      &mut state,
    )
    .expect("destroy after manual focus");

    assert_eq!(focused_id(&state), scene.tiled.id());
    assert_ne!(focused_id(&state), scene.fullscreen.id());
  }

  #[test]
  fn user_focus_before_close_is_preserved() {
    let (_event_loop, mut state) = test_state();
    let mut config = test_config();
    let scene = arrange_fullscreen_diff_scene(&mut state, shown_parent());

    handle_window_focused(
      &scene.tiled.native(),
      Some(1_000),
      &mut state,
      &mut config,
    )
    .expect("user focus");

    unmanage_window_at(scene.diff.clone().into(), Some(2_000), &mut state)
      .expect("later close");

    assert_eq!(focused_id(&state), scene.tiled.id());
  }

  #[test]
  fn unrelated_focus_during_close_burst_is_preserved() {
    let (_event_loop, mut state) = test_state();
    let mut config = test_config();
    let scene = arrange_fullscreen_diff_scene(&mut state, shown_parent());
    let tick = 3_000;

    handle_window_focused(
      &scene.peer.native(),
      Some(tick),
      &mut state,
      &mut config,
    )
    .expect("user focus");

    unmanage_window_at(scene.diff.clone().into(), Some(tick), &mut state)
      .expect("close during that focus");

    assert_eq!(focused_id(&state), scene.peer.id());
    assert_ne!(focused_id(&state), scene.fullscreen.id());
  }

  #[test]
  fn minimized_fullscreen_parent_is_not_refocused() {
    let (_event_loop, mut state) = test_state();
    let scene = arrange_fullscreen_diff_scene(
      &mut state,
      FullscreenDiffOptions {
        shown_on_top: false,
        parent_minimized: true,
      },
    );

    unmanage_window_at(scene.diff.clone().into(), Some(1_000), &mut state)
      .expect("unmanage diff");

    assert_eq!(focused_id(&state), scene.tiled.id());
    assert_ne!(focused_id(&state), scene.fullscreen.id());
  }

  #[test]
  #[allow(clippy::too_many_lines)]
  fn owned_dialog_unmanage_prefers_fullscreen_owner() {
    use std::collections::HashMap;

    use wm_common::{
      FullscreenStateConfig, GapsConfig, TilingDirection, WindowState,
      WorkspaceConfig,
    };
    use wm_platform::{Rect, RectDelta};

    use crate::{
      commands::{
        container::{attach_container, set_focused_descendant},
        monitor::add_monitor,
      },
      models::{
        NativeMonitorProperties, NativeWindowProperties, NonTilingWindow,
        TilingWindow, Workspace,
      },
      normal_window_stack::StackOperation,
      test_utils::TestNativeWindow,
    };

    let (_event_loop, mut state) = test_state();
    let display = state
      .dispatcher
      .sorted_displays()
      .expect("display")
      .into_iter()
      .next()
      .expect("display");
    let monitor_properties = NativeMonitorProperties::try_from(&display)
      .expect("monitor properties");
    let monitor = add_monitor(display, monitor_properties, &mut state)
      .expect("monitor");
    let workspace = Workspace::new(
      WorkspaceConfig {
        name: "owned-dialog-close".into(),
        display_name: None,
        bind_to_monitor: None,
        keep_alive: true,
      },
      GapsConfig::default(),
      TilingDirection::Horizontal,
    );
    attach_container(&workspace.clone().into(), &monitor.into(), None)
      .expect("workspace");

    let owner_native = TestNativeWindow::new();
    let tiled_native = TestNativeWindow::new();
    let dialog_native =
      TestNativeWindow::with_owner(owner_native.native());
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
    let owner = NonTilingWindow::new(
      None,
      owner_native.native().clone(),
      properties("fullscreen owner"),
      WindowState::Fullscreen(FullscreenStateConfig {
        maximized: false,
        shown_on_top: false,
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
      properties("tiled peer"),
      None,
      RectDelta::zero(),
      placement.clone(),
      false,
      GapsConfig::default(),
      Vec::new(),
      None,
    );
    let dialog = NonTilingWindow::new(
      None,
      dialog_native.native().clone(),
      properties("owned dialog"),
      WindowState::Floating(wm_common::FloatingStateConfig::default()),
      Some(WindowState::Tiling),
      RectDelta::zero(),
      None,
      placement,
      false,
      Vec::new(),
      None,
    );
    assert_eq!(
      dialog.native().debug_info().owner_handle,
      Some(owner.native().id().0),
      "dialog keeps its Win32 owner"
    );
    attach_container(
      &owner.clone().into(),
      &workspace.clone().into(),
      None,
    )
    .expect("owner");
    attach_container(
      &tiled.clone().into(),
      &workspace.clone().into(),
      None,
    )
    .expect("tiled");
    attach_container(
      &dialog.clone().into(),
      &workspace.clone().into(),
      None,
    )
    .expect("dialog");
    set_focused_descendant(&tiled.clone().into(), None);
    set_focused_descendant(&dialog.clone().into(), None);
    state.apply_normal_stack_operation(
      workspace.id(),
      StackOperation::Reconcile {
        tiled_window_ids: vec![tiled.native().id()],
        detached_window_ids: vec![dialog.native().id()],
        owner_by_window: HashMap::new(),
        native_order: vec![dialog.native().id(), tiled.native().id()],
      },
    );

    unmanage_window_at(dialog.into(), Some(1_000), &mut state)
      .expect("close dialog");

    assert_eq!(focused_id(&state), owner.id());
    assert_ne!(focused_id(&state), tiled.id());
    let _keep_alive = (owner_native, tiled_native, dialog_native);
  }

  #[test]
  fn stale_fullscreen_parent_is_not_refocused() {
    let (_event_loop, mut state) = test_state();
    let mut scene =
      arrange_fullscreen_diff_scene(&mut state, shown_parent());
    drop(scene.natives.remove(0));

    unmanage_window_at(scene.diff.clone().into(), Some(1_000), &mut state)
      .expect("unmanage diff");

    assert_eq!(focused_id(&state), scene.tiled.id());
    assert_ne!(focused_id(&state), scene.fullscreen.id());
  }
}
