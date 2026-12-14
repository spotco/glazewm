use tracing::info;
use wm_common::{DisplayState, HideMethod};
use wm_platform::NativeWindow;

use crate::{
  commands::window::{check_is_manageable, manage_window},
  deferred_drag_windows::{
    is_live_visible, is_native_in_movesize_loop, DeferredDragWindow,
  },
  traits::{CommonGetters, WindowGetters},
  user_config::UserConfig,
  wm_state::WmState,
};

/// Handles a platform `WindowEvent::Shown` notification.
///
/// Newly shown unmanaged windows created while the primary mouse button is
/// held down (or already inside an OS modal move/size loop) are deferred
/// until the drag finishes so transient tear-off windows (such as dragged
/// browser tabs) do not reflow and oscillate the workspace mid-drag.
pub fn handle_window_shown(
  native_window: NativeWindow,
  state: &mut WmState,
  config: &mut UserConfig,
) -> anyhow::Result<()> {
  let found_window = state.window_from_native(&native_window);

  if let Some(window) = found_window {
    info!("Window shown: {window}");

    // Update display state if window is already managed.
    if config.value.general.hide_method != HideMethod::PlaceInCorner
      && window.display_state() == DisplayState::Showing
    {
      window.set_display_state(DisplayState::Shown);
    } else {
      state.pending_sync.queue_container_to_redraw(window);
    }
  } else {
    let in_movesize = is_native_in_movesize_loop(&native_window);
    let should_defer = !state.is_paused
      && !state.ignored_windows.contains(&native_window)
      && (state.is_primary_mouse_button_down() || in_movesize);

    if should_defer {
      if check_is_manageable(&native_window)
        .unwrap_or(None)
        .is_some()
      {
        info!(
          "Deferring management of newly shown window during active drag: {:?}",
          native_window.id()
        );
        state.defer_drag_window(native_window, in_movesize);
      }
      return Ok(());
    }

    state.remove_deferred_drag_window(native_window.id());

    // If the window is not managed, manage it.
    manage_window(native_window, None, state, config)?;
  }

  Ok(())
}

/// Manages a previously deferred drag-created window once its drag has
/// completed.
///
/// If the window was interactively dragged onto a different monitor than
/// the currently focused container, it is attached to that monitor's
/// displayed workspace instead of snapping back to the source monitor.
pub fn manage_deferred_drag_window(
  entry: DeferredDragWindow,
  state: &mut WmState,
  config: &mut UserConfig,
) -> anyhow::Result<()> {
  if state.window_from_native(&entry.native).is_some()
    || !is_live_visible(&entry.native)
  {
    return Ok(());
  }

  let target_parent = if entry.saw_movesize {
    let focused_monitor_id = state
      .focused_container()
      .and_then(|container| container.monitor())
      .map(|monitor| monitor.id());
    state
      .nearest_monitor(&entry.native)
      .filter(|monitor| Some(monitor.id()) != focused_monitor_id)
      .and_then(|monitor| monitor.displayed_workspace())
      .map(Into::into)
  } else {
    None
  };

  manage_window(entry.native, target_parent, state, config)
}

/// Flushes all deferred drag-created windows whose drag gesture has
/// completed.
pub fn flush_deferred_drag_windows(
  state: &mut WmState,
  config: &mut UserConfig,
) -> anyhow::Result<()> {
  let ready = state.take_ready_deferred_drag_windows();
  for entry in ready {
    manage_deferred_drag_window(entry, state, config)?;
  }

  Ok(())
}

#[cfg(all(test, target_os = "windows"))]
mod tests {
  use tokio::sync::mpsc;
  use wm_common::{
    GapsConfig, TilingDirection, WindowState, WorkspaceConfig,
  };
  use wm_platform::{
    EventLoop, MouseButton, MouseEvent, PlatformEvent, Point,
    PressedButtons, Rect, WindowEvent, WindowEventNotification,
  };

  use crate::{
    commands::{
      container::{attach_container, set_focused_descendant},
      general::platform_sync,
      monitor::add_monitor,
    },
    models::{NativeMonitorProperties, Workspace},
    test_utils::TestNativeWindow,
    traits::{CommonGetters, WindowGetters},
    user_config::UserConfig,
    wm::WindowManager,
    wm_state::WmState,
  };

  struct DockedBrowserFixture {
    wm: WindowManager,
    config: UserConfig,
    workspace: Workspace,
    work_width: i32,
    left_tile: TestNativeWindow,
    browser_tile: TestNativeWindow,
    right_tile: TestNativeWindow,
    _event_loop: EventLoop,
  }

  fn test_tiling_config() -> UserConfig {
    let config_path = std::env::temp_dir().join(format!(
      "glazewm-tabdrag-test-{}.yaml",
      uuid::Uuid::new_v4()
    ));
    let yaml = concat!(
      "general:\n",
      "  cursor_jump:\n",
      "    enabled: false\n",
      "  hide_method: 'cloak'\n",
      "gaps:\n",
      "  inner_gap: '0px'\n",
      "  outer_gap:\n",
      "    top: '0px'\n",
      "    right: '0px'\n",
      "    bottom: '0px'\n",
      "    left: '0px'\n",
      "window_effects:\n",
      "  focused_window:\n",
      "    border:\n",
      "      enabled: false\n",
      "  other_windows:\n",
      "    border:\n",
      "      enabled: false\n",
      "window_behavior:\n",
      "  initial_state: tiling\n",
      "workspaces:\n",
      "  - name: '1'\n",
      "    keep_alive: true\n",
      "window_rules: []\n",
    );
    std::fs::write(&config_path, yaml).expect("write config");
    let config =
      UserConfig::new(Some(config_path.clone())).expect("config");
    let _ = std::fs::remove_file(&config_path);
    config
  }

  impl DockedBrowserFixture {
    fn new() -> Self {
      let (event_loop, dispatcher) = EventLoop::new().expect("event loop");
      let (event_tx, event_rx) = mpsc::unbounded_channel();
      let (exit_tx, exit_rx) = mpsc::unbounded_channel();
      let mut state = WmState::new(dispatcher, event_tx, exit_tx);

      let display = state
        .dispatcher
        .sorted_displays()
        .expect("displays")
        .into_iter()
        .next()
        .expect("primary display");
      let monitor_props =
        NativeMonitorProperties::try_from(&display).expect("monitor");
      let work_area = monitor_props.working_area.clone();
      let work_width = work_area.width();
      let monitor =
        add_monitor(display, monitor_props, &mut state).expect("monitor");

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

      let mut config = test_tiling_config();

      let mut wm = WindowManager {
        event_rx,
        exit_rx,
        state,
      };

      // Create 3 real manageable overlapped windows and tile them into
      // 3 horizontal columns: [left_tile, browser_tile, right_tile].
      let spawn_rect =
        Rect::from_xy(work_area.left + 80, work_area.top + 80, 400, 300);
      let left_tile = TestNativeWindow::new_manageable(&spawn_rect);
      let browser_tile = TestNativeWindow::new_manageable(&spawn_rect);
      let right_tile = TestNativeWindow::new_manageable(&spawn_rect);

      // Manage left, then browser, then right so browser is column 1
      // (middle column), matching the real 3-column desktop layout.
      wm.state.set_primary_mouse_button_down_for_test(Some(false));
      for native in [
        left_tile.native(),
        browser_tile.native(),
        right_tile.native(),
      ] {
        wm.process_event(
          PlatformEvent::Window(WindowEvent::Shown {
            window: native.clone(),
            notification: WindowEventNotification(None),
          }),
          &mut config,
        )
        .expect("manage initial window");
      }

      // Focus the middle browser window before starting the tab drag.
      let browser_container = wm
        .state
        .window_from_native(browser_tile.native())
        .expect("browser managed");
      set_focused_descendant(&browser_container.into(), None);
      wm.state
        .set_focused_window_for_test(Some(browser_tile.native().clone()));
      wm.state
        .pending_sync
        .queue_container_to_redraw(workspace.clone());
      platform_sync(&mut wm.state, &config).expect("initial sync");

      Self {
        wm,
        config,
        workspace,
        work_width,
        left_tile,
        browser_tile,
        right_tile,
        _event_loop: event_loop,
      }
    }

    fn tiling_count(&self) -> usize {
      self.workspace.tiling_children().count()
    }
  }

  /// Reproduces the Brave vertical-tab drag storm:
  ///
  /// 1. 3 horizontal tiled columns `[Left, Browser, Right]` on the live
  ///    monitor.
  /// 2. User drags a vertical tab across Browser's left edge while holding
  ///    LMB (`drag_cursor_x` sits in the left-shift band).
  /// 3. Browser detaches the tab into a new top-level window (`SHOW` fires
  ///    before `MOVESIZESTART`).
  /// 4. Buggy GlazeWM immediately tiles the detached window into column 2,
  ///    shifting `Browser`'s left edge (and vertical tab strip) leftward
  ///    directly under `drag_cursor_x`.
  /// 5. Browser immediately re-attaches the tab and hides/destroys the
  ///    detached window -> GlazeWM untiles back to 3 columns -> `Browser`
  ///    jumps right off `drag_cursor_x` -> Browser detaches again in an
  ///    infinite ~4–5 Hz storm.
  #[test]
  #[allow(clippy::too_many_lines)]
  fn vertical_tab_drag_detach_while_mouse_down_does_not_oscillate_or_shift_browser(
  ) {
    let mut fixture = DockedBrowserFixture::new();
    assert_eq!(fixture.tiling_count(), 3, "three initial tiled columns");

    let initial_browser_frame = fixture
      .browser_tile
      .native()
      .frame()
      .expect("browser frame");
    let left_frame =
      fixture.left_tile.native().frame().expect("left tile frame");
    let right_frame = fixture
      .right_tile
      .native()
      .frame()
      .expect("right tile frame");
    assert!(
      left_frame.left < initial_browser_frame.left
        && initial_browser_frame.left < right_frame.left,
      "browser must be the middle column: left={left_frame:?} browser={initial_browser_frame:?} right={right_frame:?}"
    );

    // Vertical tab strip sits along Browser's left edge. Place the held
    // cursor just left of the initial strip, inside the band that a
    // 3->4 column reflow shifts the strip into (work_width / 12).
    let strip_width = (initial_browser_frame.width() / 5).max(120);
    let left_offset =
      (fixture.work_width / 24).clamp(20, strip_width - 10);
    let drag_cursor_x = initial_browser_frame.left - left_offset;

    let strip_contains = |frame: &Rect, x: i32| -> bool {
      x >= frame.left && x <= frame.left + strip_width
    };
    assert!(
      !strip_contains(&initial_browser_frame, drag_cursor_x),
      "cursor starts outside initial vertical tab strip"
    );

    // Hold primary mouse button down for the entire tab drag.
    fixture
      .wm
      .state
      .set_primary_mouse_button_down_for_test(Some(true));

    let mut detach_cycles = 0usize;
    let mut survived_detached: Option<TestNativeWindow> = None;

    for _ in 0..5 {
      let browser_frame = fixture
        .browser_tile
        .native()
        .frame()
        .expect("browser frame before detach");
      if strip_contains(&browser_frame, drag_cursor_x) {
        break;
      }

      detach_cycles += 1;
      let detached = TestNativeWindow::new_manageable(&Rect::from_xy(
        drag_cursor_x - 80,
        initial_browser_frame.top + 80,
        initial_browser_frame.width(),
        initial_browser_frame.height().saturating_sub(80).max(200),
      ));
      let detached_native = detached.native().clone();
      let detached_id = detached_native.id();

      // Exact Chromium detach sequence: SHOW -> FOREGROUND ->
      // MOVESIZESTART.
      fixture
        .wm
        .process_event(
          PlatformEvent::Window(WindowEvent::Shown {
            window: detached_native.clone(),
            notification: WindowEventNotification(None),
          }),
          &mut fixture.config,
        )
        .expect("process detached Shown");

      fixture
        .wm
        .state
        .set_focused_window_for_test(Some(detached_native.clone()));
      fixture
        .wm
        .process_event(
          PlatformEvent::Window(WindowEvent::Focused {
            window: detached_native.clone(),
            notification: WindowEventNotification(None),
            event_time_ms: None,
          }),
          &mut fixture.config,
        )
        .expect("process detached Focused");

      fixture
        .wm
        .process_event(
          PlatformEvent::Window(WindowEvent::MovedOrResized {
            window: detached_native.clone(),
            is_interactive_start: true,
            is_interactive_end: false,
            notification: WindowEventNotification(None),
          }),
          &mut fixture.config,
        )
        .expect("process detached MOVESIZESTART");

      // Check whether GlazeWM shifted the original Browser window's
      // vertical tab strip under the stationary held cursor.
      let after_show_browser_frame = fixture
        .browser_tile
        .native()
        .frame()
        .expect("browser frame after detach");
      if strip_contains(&after_show_browser_frame, drag_cursor_x) {
        // Chromium immediately re-attaches the tab and destroys the
        // temporary window while LMB is still down.
        fixture
          .wm
          .process_event(
            PlatformEvent::Window(WindowEvent::MovedOrResized {
              window: detached_native.clone(),
              is_interactive_start: false,
              is_interactive_end: true,
              notification: WindowEventNotification(None),
            }),
            &mut fixture.config,
          )
          .expect("process reattach MOVESIZEEND");

        detached.hide();
        fixture
          .wm
          .process_event(
            PlatformEvent::Window(WindowEvent::Hidden {
              window: detached_native,
              notification: WindowEventNotification(None),
              event_time_ms: None,
            }),
            &mut fixture.config,
          )
          .expect("process reattach Hidden");

        drop(detached);
        fixture
          .wm
          .process_event(
            PlatformEvent::Window(WindowEvent::Destroyed {
              window_id: detached_id,
              notification: WindowEventNotification(None),
              event_time_ms: None,
            }),
            &mut fixture.config,
          )
          .expect("process reattach Destroyed");

        fixture.wm.state.set_focused_window_for_test(Some(
          fixture.browser_tile.native().clone(),
        ));
        fixture
          .wm
          .process_event(
            PlatformEvent::Window(WindowEvent::Focused {
              window: fixture.browser_tile.native().clone(),
              notification: WindowEventNotification(None),
              event_time_ms: None,
            }),
            &mut fixture.config,
          )
          .expect("process refocus browser");
      } else {
        survived_detached = Some(detached);
        break;
      }
    }

    assert_eq!(
      detach_cycles, 1,
      "dragging a vertical tab left must not trigger a detach/re-attach oscillation loop"
    );

    let detached = survived_detached
      .expect("detached window should stay alive mid-drag");
    assert!(
      fixture
        .wm
        .state
        .window_from_native(detached.native())
        .is_none(),
      "detached tab window must remain deferred (unmanaged) while LMB is held down"
    );
    assert_eq!(
      fixture.tiling_count(),
      3,
      "workspace tiling count must not change mid-drag"
    );
    assert_eq!(
      fixture
        .browser_tile
        .native()
        .frame()
        .expect("browser frame mid-drag"),
      initial_browser_frame,
      "original browser window must not shift under the cursor mid-drag"
    );

    // Now simulate the user intentionally dragging the tab back onto the
    // stationary vertical tab strip while still holding LMB (hover
    // re-attach): MOVESIZEEND while LMB down -> HIDE -> DESTROY ->
    // refocus.
    let detached_native = detached.native().clone();
    let detached_id = detached_native.id();
    fixture
      .wm
      .process_event(
        PlatformEvent::Window(WindowEvent::MovedOrResized {
          window: detached_native.clone(),
          is_interactive_start: false,
          is_interactive_end: true,
          notification: WindowEventNotification(None),
        }),
        &mut fixture.config,
      )
      .expect("hover reattach MOVESIZEEND");
    assert!(
      fixture
        .wm
        .state
        .window_from_native(&detached_native)
        .is_none(),
      "MOVESIZEEND while LMB is still down must not prematurely tile a re-attaching tab"
    );

    detached.hide();
    fixture
      .wm
      .process_event(
        PlatformEvent::Window(WindowEvent::Hidden {
          window: detached_native,
          notification: WindowEventNotification(None),
          event_time_ms: None,
        }),
        &mut fixture.config,
      )
      .expect("hover reattach Hidden");
    drop(detached);
    fixture
      .wm
      .process_event(
        PlatformEvent::Window(WindowEvent::Destroyed {
          window_id: detached_id,
          notification: WindowEventNotification(None),
          event_time_ms: None,
        }),
        &mut fixture.config,
      )
      .expect("hover reattach Destroyed");

    // Release LMB after re-attach finishes.
    fixture
      .wm
      .state
      .set_primary_mouse_button_down_for_test(Some(false));
    fixture
      .wm
      .process_event(
        PlatformEvent::Mouse(MouseEvent::ButtonUp {
          position: Point {
            x: initial_browser_frame.left + 40,
            y: initial_browser_frame.top + 120,
          },
          button: MouseButton::Left,
          pressed_buttons: PressedButtons::default(),
        }),
        &mut fixture.config,
      )
      .expect("mouse up after reattach");

    assert_eq!(fixture.tiling_count(), 3);
    assert_eq!(
      fixture
        .browser_tile
        .native()
        .frame()
        .expect("browser frame after reattach"),
      initial_browser_frame
    );
  }

  /// Verifies that when a user tears off a tab and releases LMB to keep
  /// the new window, GlazeWM manages and tiles it cleanly once the drag
  /// completes.
  #[test]
  fn detached_tab_dropped_after_mouse_release_is_managed_and_tiled() {
    let mut fixture = DockedBrowserFixture::new();
    let initial_browser_frame = fixture
      .browser_tile
      .native()
      .frame()
      .expect("browser frame");

    fixture
      .wm
      .state
      .set_primary_mouse_button_down_for_test(Some(true));

    let detached = TestNativeWindow::new_manageable(&Rect::from_xy(
      initial_browser_frame.left - 80,
      initial_browser_frame.top + 80,
      initial_browser_frame.width(),
      initial_browser_frame.height().saturating_sub(80).max(200),
    ));
    let detached_native = detached.native().clone();

    fixture
      .wm
      .process_event(
        PlatformEvent::Window(WindowEvent::Shown {
          window: detached_native.clone(),
          notification: WindowEventNotification(None),
        }),
        &mut fixture.config,
      )
      .expect("detached Shown");
    fixture
      .wm
      .process_event(
        PlatformEvent::Window(WindowEvent::MovedOrResized {
          window: detached_native.clone(),
          is_interactive_start: true,
          is_interactive_end: false,
          notification: WindowEventNotification(None),
        }),
        &mut fixture.config,
      )
      .expect("detached MOVESIZESTART");

    assert!(
      fixture
        .wm
        .state
        .window_from_native(&detached_native)
        .is_none(),
      "detached window must stay deferred while LMB is held"
    );
    assert_eq!(fixture.tiling_count(), 3);

    // User releases LMB to drop the torn-off tab as a real new window.
    fixture
      .wm
      .state
      .set_primary_mouse_button_down_for_test(Some(false));
    fixture
      .wm
      .process_event(
        PlatformEvent::Mouse(MouseEvent::ButtonUp {
          position: Point {
            x: initial_browser_frame.left - 40,
            y: initial_browser_frame.top + 120,
          },
          button: MouseButton::Left,
          pressed_buttons: PressedButtons::default(),
        }),
        &mut fixture.config,
      )
      .expect("mouse up");
    fixture
      .wm
      .process_event(
        PlatformEvent::Window(WindowEvent::MovedOrResized {
          window: detached_native.clone(),
          is_interactive_start: false,
          is_interactive_end: true,
          notification: WindowEventNotification(None),
        }),
        &mut fixture.config,
      )
      .expect("detached MOVESIZEEND");

    let managed = fixture
      .wm
      .state
      .window_from_native(&detached_native)
      .expect("detached window must be managed after drag drop");
    assert_eq!(managed.state(), WindowState::Tiling);
    assert_eq!(fixture.tiling_count(), 4);
    assert_eq!(
      fixture.wm.state.focused_container().expect("focused").id(),
      managed.id()
    );
  }

  /// Verifies that a window spawned on mouse-down (which never enters a
  /// modal move/size loop) is managed immediately when the primary mouse
  /// button is released.
  #[test]
  fn click_on_mousedown_window_without_movesize_is_managed_on_button_up() {
    let mut fixture = DockedBrowserFixture::new();
    let initial_browser_frame = fixture
      .browser_tile
      .native()
      .frame()
      .expect("browser frame");

    fixture
      .wm
      .state
      .set_primary_mouse_button_down_for_test(Some(true));

    let popup = TestNativeWindow::new_manageable(&Rect::from_xy(
      initial_browser_frame.left + 40,
      initial_browser_frame.top + 80,
      400,
      300,
    ));
    let popup_native = popup.native().clone();

    fixture
      .wm
      .process_event(
        PlatformEvent::Window(WindowEvent::Shown {
          window: popup_native.clone(),
          notification: WindowEventNotification(None),
        }),
        &mut fixture.config,
      )
      .expect("popup Shown");
    assert!(fixture.wm.state.window_from_native(&popup_native).is_none());
    assert!(fixture.wm.state.has_deferred_drag_windows());

    // Release primary button without any MOVESIZESTART / MOVESIZEEND.
    fixture
      .wm
      .state
      .set_primary_mouse_button_down_for_test(Some(false));
    let primary_button =
      fixture.wm.state.dispatcher.primary_mouse_button();
    fixture
      .wm
      .process_event(
        PlatformEvent::Mouse(MouseEvent::ButtonUp {
          position: Point {
            x: initial_browser_frame.left + 50,
            y: initial_browser_frame.top + 90,
          },
          button: primary_button,
          pressed_buttons: PressedButtons::default(),
        }),
        &mut fixture.config,
      )
      .expect("mouse up");

    assert!(
      fixture.wm.state.window_from_native(&popup_native).is_some(),
      "non-movesize window must flush immediately on primary button release"
    );
    assert!(!fixture.wm.state.has_deferred_drag_windows());
    assert_eq!(fixture.tiling_count(), 4);
  }

  /// Verifies that the fallback poll (`flush_deferred_drag_windows`)
  /// manages a deferred window even if `MouseEvent::ButtonUp` was missed.
  #[test]
  fn fallback_flush_manages_deferred_window_when_button_up_missed() {
    let mut fixture = DockedBrowserFixture::new();
    let initial_browser_frame = fixture
      .browser_tile
      .native()
      .frame()
      .expect("browser frame");

    fixture
      .wm
      .state
      .set_primary_mouse_button_down_for_test(Some(true));

    let popup = TestNativeWindow::new_manageable(&Rect::from_xy(
      initial_browser_frame.left + 40,
      initial_browser_frame.top + 80,
      400,
      300,
    ));
    let popup_native = popup.native().clone();

    fixture
      .wm
      .process_event(
        PlatformEvent::Window(WindowEvent::Shown {
          window: popup_native.clone(),
          notification: WindowEventNotification(None),
        }),
        &mut fixture.config,
      )
      .expect("popup Shown");

    // Still held down -> fallback flush keeps it deferred.
    fixture
      .wm
      .flush_deferred_drag_windows(&mut fixture.config)
      .expect("flush while down");
    assert!(fixture.wm.state.window_from_native(&popup_native).is_none());

    // Button released without a MouseEvent::ButtonUp reaching the WM ->
    // fallback flush manages it.
    fixture
      .wm
      .state
      .set_primary_mouse_button_down_for_test(Some(false));
    fixture
      .wm
      .flush_deferred_drag_windows(&mut fixture.config)
      .expect("flush after release");
    assert!(fixture.wm.state.window_from_native(&popup_native).is_some());
    assert!(!fixture.wm.state.has_deferred_drag_windows());
    assert_eq!(fixture.tiling_count(), 4);
  }
}
