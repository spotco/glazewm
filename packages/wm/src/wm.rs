use anyhow::{bail, Context};
use tokio::sync::mpsc::{self};
use tracing::warn;
use uuid::Uuid;
#[cfg(target_os = "windows")]
use wm_common::TitleBarVisibility;
use wm_common::{
  FloatingStateConfig, FullscreenStateConfig, HideMethod, InvokeCommand,
  WindowState, WmEvent,
};
#[cfg(target_os = "windows")]
use wm_platform::NativeWindowWindowsExt;
use wm_platform::{
  Dispatcher, LengthValue, PlatformEvent, RectDelta, WindowEvent,
};

use crate::{
  commands::{
    container::{
      focus_container_by_id, focus_in_direction, set_tiling_direction,
      toggle_tiling_direction,
    },
    general::{
      build_layout_snapshot, compact_workspace_trees, cycle_focus,
      disable_binding_mode, enable_binding_mode, layout_debug_log,
      layout_state_hash, platform_sync, reload_config,
      restore_history_snapshot, same_layout_state, shell_exec,
      toggle_pause,
    },
    monitor::focus_monitor,
    window::{
      ignore_window, move_all_windows_to_workspace,
      move_window_in_direction, move_window_to_workspace, resize_window,
      set_window_position, set_window_size, update_window_state,
      WindowPositionTarget,
    },
    workspace::{
      focus_workspace, move_workspace_in_direction,
      update_workspace_config,
    },
  },
  events::{
    handle_display_settings_changed, handle_mouse_move,
    handle_window_destroyed, handle_window_focused, handle_window_hidden,
    handle_window_minimize_ended, handle_window_minimized,
    handle_window_moved_or_resized, handle_window_shown,
    handle_window_title_changed,
  },
  ipc_server::IpcServer,
  models::{Container, WorkspaceTarget},
  traits::{CommonGetters, WindowGetters},
  user_config::UserConfig,
  wm_state::WmState,
};

pub struct WindowManager {
  pub event_rx: mpsc::UnboundedReceiver<WmEvent>,
  pub exit_rx: mpsc::UnboundedReceiver<()>,
  pub state: WmState,
}

impl WindowManager {
  pub fn new(
    config: &mut UserConfig,
    dispatcher: Dispatcher,
  ) -> anyhow::Result<Self> {
    let (event_tx, event_rx) = mpsc::unbounded_channel();
    let (exit_tx, exit_rx) = mpsc::unbounded_channel();

    let mut state = WmState::new(dispatcher, event_tx, exit_tx);
    state.populate(config)?;

    Ok(Self {
      event_rx,
      exit_rx,
      state,
    })
  }

  pub fn process_event(
    &mut self,
    event: PlatformEvent,
    config: &mut UserConfig,
  ) -> anyhow::Result<()> {
    let state = &mut self.state;

    match event {
      PlatformEvent::DisplaySettingsChanged => {
        handle_display_settings_changed(state, config)
      }
      PlatformEvent::Keybinding(keybinding_event) => {
        // Find the keybinding config that matches this keybinding.
        let commands = config
          .active_keybinding_configs(
            &self.state.binding_modes,
            self.state.is_paused,
          )
          .find(|kb_config| {
            kb_config.bindings.contains(&keybinding_event.0)
          })
          .map(|kb_config| kb_config.commands.clone());

        if let Some(commands) = commands {
          self.process_commands(&commands, None, config)?;
        }

        // Return early since we don't want to redraw twice.
        return Ok(());
      }
      PlatformEvent::Mouse(event) => {
        handle_mouse_move(&event, state, config)
      }
      PlatformEvent::Window(window_event) => match window_event {
        WindowEvent::Focused {
          window,
          event_time_ms,
          ..
        } => handle_window_focused(&window, event_time_ms, state, config),
        WindowEvent::Shown { window, .. } => {
          handle_window_shown(window, state, config)
        }
        WindowEvent::Hidden {
          window,
          event_time_ms,
          ..
        } => handle_window_hidden(&window, event_time_ms, state, config),
        WindowEvent::MovedOrResized {
          window,
          is_interactive_start,
          is_interactive_end,
          ..
        } => handle_window_moved_or_resized(
          &window,
          is_interactive_start,
          is_interactive_end,
          state,
          config,
        ),
        WindowEvent::Minimized { window, .. } => {
          handle_window_minimized(&window, state, config)
        }
        WindowEvent::MinimizeEnded { window, .. } => {
          handle_window_minimize_ended(&window, state, config)
        }
        WindowEvent::TitleChanged { window, .. } => {
          handle_window_title_changed(&window, state, config)
        }
        WindowEvent::Destroyed {
          window_id,
          event_time_ms,
          ..
        } => handle_window_destroyed(window_id, event_time_ms, state),
      },
    }?;

    if !state.is_paused && state.pending_sync.has_changes() {
      platform_sync(state, config)?;
    }

    Ok(())
  }

  /// Flushes newly shown windows whose management was deferred during a
  /// drag gesture once the drag ends, and applies any resulting sync.
  pub fn flush_deferred_drag_windows(
    &mut self,
    config: &mut UserConfig,
  ) -> anyhow::Result<()> {
    if self.state.is_paused {
      return Ok(());
    }

    crate::events::flush_deferred_drag_windows(&mut self.state, config)?;

    if self.state.pending_sync.has_changes() {
      platform_sync(&mut self.state, config)?;
    }

    Ok(())
  }

  pub fn process_commands(
    &mut self,
    commands: &Vec<InvokeCommand>,
    subject_container_id: Option<Uuid>,
    config: &mut UserConfig,
  ) -> anyhow::Result<Uuid> {
    let state = &mut self.state;

    // Reconcile logical focus with the live OS foreground before running
    // untargeted commands (such as keybindings) so a missed OS focus event
    // cannot leave commands like `toggle-fullscreen` acting on a buried
    // window behind the visible foreground window. Diagnostic-only dumps
    // stay read-only so they capture any desync faithfully.
    let is_diagnostic_only = !commands.is_empty()
      && commands
        .iter()
        .all(|cmd| matches!(cmd, InvokeCommand::WmDumpState { .. }));
    if subject_container_id.is_none()
      && !state.is_paused
      && !is_diagnostic_only
      && !state.pending_sync.needs_focus_update()
    {
      reconcile_live_foreground_before_command(state, config)?;
    }

    // Get the container to run WM commands with.
    let subject_container = match subject_container_id {
      Some(id) => state.container_by_id(id).with_context(|| {
        format!("No container found with the given ID '{id}'.")
      })?,
      None => state
        .focused_container()
        .context("No subject container for command.")?,
    };

    let new_subject_container_id = WindowManager::run_commands(
      commands,
      subject_container,
      state,
      config,
    )?;

    if state.pending_sync.has_changes() {
      platform_sync(state, config)?;
    }

    Ok(new_subject_container_id)
  }

  pub fn run_commands(
    commands: &Vec<InvokeCommand>,
    subject_container: Container,
    state: &mut WmState,
    config: &mut UserConfig,
  ) -> anyhow::Result<Uuid> {
    let mut current_subject_container = subject_container;

    for command in commands {
      WindowManager::run_command(
        command,
        current_subject_container.clone(),
        state,
        config,
      )?;

      // Update the subject container in case the container type changes.
      // For example, when going from a tiling to a floating window.
      current_subject_container =
        if current_subject_container.is_detached() {
          match state.container_by_id(current_subject_container.id()) {
            Some(container) => container,
            None => break,
          }
        } else {
          current_subject_container
        }
    }

    Ok(current_subject_container.id())
  }

  #[allow(clippy::too_many_lines)]
  pub fn run_command(
    command: &InvokeCommand,
    subject_container: Container,
    state: &mut WmState,
    config: &mut UserConfig,
  ) -> anyhow::Result<()> {
    // No-op if WM is currently paused.
    if state.is_paused && *command != InvokeCommand::WmTogglePause {
      return Ok(());
    }

    if subject_container.is_detached() {
      bail!("Cannot run command because subject container is detached.");
    }

    match &command {
      InvokeCommand::AdjustBorders(args) => {
        match subject_container.as_window_container() {
          Ok(window) => {
            let args = args.clone();
            let border_delta = RectDelta::new(
              args.left.unwrap_or(LengthValue::from_px(0)),
              args.top.unwrap_or(LengthValue::from_px(0)),
              args.right.unwrap_or(LengthValue::from_px(0)),
              args.bottom.unwrap_or(LengthValue::from_px(0)),
            );

            window.set_border_delta(border_delta);
            state.pending_sync.queue_container_to_redraw(window);

            Ok(())
          }
          _ => Ok(()),
        }
      }
      InvokeCommand::Close => {
        match subject_container.as_window_container() {
          Ok(window) => {
            state.layout_history.clear("close command");
            // Window handle might no longer be valid here.
            if let Err(err) = window.native().close() {
              warn!("Failed to close window: {:?}", err);
            }

            Ok(())
          }
          _ => Ok(()),
        }
      }
      InvokeCommand::Focus(args) => {
        if let Some(direction) = &args.direction {
          focus_in_direction(&subject_container, direction, state)?;
        }

        if let Some(direction) = &args.workspace_in_direction {
          focus_workspace(
            WorkspaceTarget::Direction(direction.clone()),
            state,
            config,
          )?;
        }

        if let Some(container_id) = &args.container_id {
          focus_container_by_id(container_id, state)?;
        }

        if let Some(name) = &args.workspace {
          focus_workspace(
            WorkspaceTarget::Name(name.clone()),
            state,
            config,
          )?;
        }

        if let Some(monitor_index) = &args.monitor {
          focus_monitor(*monitor_index, state, config)?;
        }

        if args.next_active_workspace {
          focus_workspace(WorkspaceTarget::NextActive, state, config)?;
        }

        if args.prev_active_workspace {
          focus_workspace(WorkspaceTarget::PreviousActive, state, config)?;
        }

        if args.next_workspace {
          focus_workspace(WorkspaceTarget::Next, state, config)?;
        }

        if args.prev_workspace {
          focus_workspace(WorkspaceTarget::Previous, state, config)?;
        }

        if args.recent_workspace {
          focus_workspace(WorkspaceTarget::Recent, state, config)?;
        }

        if args.next_active_workspace_on_monitor {
          focus_workspace(
            WorkspaceTarget::NextActiveInMonitor,
            state,
            config,
          )?;
        }

        if args.prev_active_workspace_on_monitor {
          focus_workspace(
            WorkspaceTarget::PreviousActiveInMonitor,
            state,
            config,
          )?;
        }

        Ok(())
      }
      InvokeCommand::Ignore => {
        match subject_container.as_window_container() {
          Ok(window) => ignore_window(window, state),
          _ => Ok(()),
        }
      }
      InvokeCommand::Move(args) => {
        if args.all {
          if args.target.direction.is_some() {
            bail!(
              "The --all flag can only be used with a workspace move target."
            );
          }

          let target =
            if let Some(direction) = &args.target.workspace_in_direction {
              WorkspaceTarget::Direction(direction.clone())
            } else if let Some(name) = &args.target.workspace {
              WorkspaceTarget::Name(name.clone())
            } else if args.target.next_active_workspace {
              WorkspaceTarget::NextActive
            } else if args.target.prev_active_workspace {
              WorkspaceTarget::PreviousActive
            } else if args.target.next_workspace {
              WorkspaceTarget::Next
            } else if args.target.prev_workspace {
              WorkspaceTarget::Previous
            } else if args.target.next_active_workspace_on_monitor {
              WorkspaceTarget::NextActiveInMonitor
            } else if args.target.prev_active_workspace_on_monitor {
              WorkspaceTarget::PreviousActiveInMonitor
            } else if args.target.recent_workspace {
              WorkspaceTarget::Recent
            } else {
              bail!("The --all flag requires a workspace move target.");
            };

          state.layout_history.clear("move all windows command");
          let workspace =
            subject_container.workspace().context("No workspace.")?;
          return move_all_windows_to_workspace(
            &workspace, target, state, config,
          );
        }

        if args.target.direction.is_none() {
          state.layout_history.clear("workspace move command");
        }
        let history_context =
          args.target.direction.as_ref().and_then(|_| {
            subject_container
              .as_window_container()
              .ok()
              .filter(|window| window.state() == WindowState::Tiling)
              .and_then(|window| {
                window
                  .workspace()
                  .map(|workspace| (window.id(), workspace.config().name))
              })
          });
        let history_before = history_context
          .as_ref()
          .map(|_| build_layout_snapshot(state))
          .transpose()?;
        let history_operation =
          args.target.direction.as_ref().map(|direction| {
            let stack_direction = if args.opposite_tiling_direction {
              state.global_tiling_direction.inverse()
            } else {
              state.global_tiling_direction.clone()
            };
            format!(
              "move direction={direction:?} stack={stack_direction:?}"
            )
          });

        match subject_container.as_window_container() {
          Ok(window) => {
            if let Some(direction) = &args.target.direction {
              let stack_direction = if args.opposite_tiling_direction {
                state.global_tiling_direction.inverse()
              } else {
                state.global_tiling_direction.clone()
              };
              move_window_in_direction(
                window.clone(),
                direction,
                &stack_direction,
                state,
                config,
              )?;
            }

            if let Some(direction) = &args.target.workspace_in_direction {
              move_window_to_workspace(
                window.clone(),
                WorkspaceTarget::Direction(direction.clone()),
                state,
                config,
              )?;
            }

            if let Some(name) = &args.target.workspace {
              move_window_to_workspace(
                window.clone(),
                WorkspaceTarget::Name(name.clone()),
                state,
                config,
              )?;
            }

            if args.target.next_active_workspace {
              move_window_to_workspace(
                window.clone(),
                WorkspaceTarget::NextActive,
                state,
                config,
              )?;
            }

            if args.target.prev_active_workspace {
              move_window_to_workspace(
                window.clone(),
                WorkspaceTarget::PreviousActive,
                state,
                config,
              )?;
            }

            if args.target.next_workspace {
              move_window_to_workspace(
                window.clone(),
                WorkspaceTarget::Next,
                state,
                config,
              )?;
            }

            if args.target.prev_workspace {
              move_window_to_workspace(
                window.clone(),
                WorkspaceTarget::Previous,
                state,
                config,
              )?;
            }

            if args.target.recent_workspace {
              move_window_to_workspace(
                window.clone(),
                WorkspaceTarget::Recent,
                state,
                config,
              )?;
            }

            if args.target.next_active_workspace_on_monitor {
              move_window_to_workspace(
                window.clone(),
                WorkspaceTarget::NextActiveInMonitor,
                state,
                config,
              )?;
            }

            if args.target.prev_active_workspace_on_monitor {
              move_window_to_workspace(
                window,
                WorkspaceTarget::PreviousActiveInMonitor,
                state,
                config,
              )?;
            }

            if let (
              Some((window_id, before_workspace)),
              Some(before),
              Some(operation),
            ) = (history_context, history_before, history_operation)
            {
              let after = build_layout_snapshot(state)?;
              let after_workspace = state
                .container_by_id(window_id)
                .and_then(|container| {
                  container
                    .as_window_container()
                    .ok()
                    .and_then(|window| window.workspace())
                })
                .map(|workspace| workspace.config().name);

              if after_workspace.as_deref()
                != Some(before_workspace.as_str())
              {
                state
                  .layout_history
                  .clear("directional move changed workspace");
              } else if !same_layout_state(&before, &after) {
                let entry = state.layout_history.record(
                  operation,
                  before_workspace.clone(),
                  window_id.to_string(),
                  before.clone(),
                  after.clone(),
                );
                layout_debug_log(format!(
                  "layout history commit id={} op={:?} workspace={:?} focus={} before_hash={} after_hash={} undo_depth={} redo_depth=0 before_tree={:?} after_tree={:?}",
                  entry.transaction_id,
                  entry.operation,
                  entry.workspace_name,
                  entry.focused_window_id,
                  layout_state_hash(&before),
                  layout_state_hash(&after),
                  state.layout_history.undo_depth(),
                  compact_workspace_trees(&before),
                  compact_workspace_trees(&after),
                ));
              } else {
                layout_debug_log(format!(
                  "layout history skip op={:?} workspace={:?} focus={} reason=no-op state_hash={} undo_depth={} redo_depth={}",
                  operation,
                  before_workspace,
                  window_id,
                  layout_state_hash(&before),
                  state.layout_history.undo_depth(),
                  state.layout_history.redo_depth(),
                ));
              }
            }
            Ok(())
          }

          _ => Ok(()),
        }
      }
      InvokeCommand::Undo => {
        let Some(entry) = state.layout_history.pop_undo() else {
          layout_debug_log("layout history undo no-op: undo stack empty");
          return Ok(());
        };
        let transaction_id = entry.transaction_id;
        let result =
          restore_history_snapshot(&entry.before, state, config);
        match result {
          Ok(_) => {
            state.layout_history.push_redo(entry.clone());
            layout_debug_log(format!(
              "layout history undo id={} op={:?} workspace={:?} focus={} before_hash={} after_hash={} undo_depth={} redo_depth={} before_tree={:?} after_tree={:?}",
              transaction_id,
              entry.operation,
              entry.workspace_name,
              entry.focused_window_id,
              layout_state_hash(&entry.after),
              layout_state_hash(&entry.before),
              state.layout_history.undo_depth(),
              state.layout_history.redo_depth(),
              compact_workspace_trees(&entry.after),
              compact_workspace_trees(&entry.before),
            ));
            Ok(())
          }
          Err(err) => {
            state.layout_history.push_undo(entry);
            Err(err)
          }
        }
      }
      InvokeCommand::Redo => {
        let Some(entry) = state.layout_history.pop_redo() else {
          layout_debug_log("layout history redo no-op: redo stack empty");
          return Ok(());
        };
        let transaction_id = entry.transaction_id;
        let result = restore_history_snapshot(&entry.after, state, config);
        match result {
          Ok(_) => {
            state.layout_history.push_undo(entry.clone());
            layout_debug_log(format!(
              "layout history redo id={} op={:?} workspace={:?} focus={} before_hash={} after_hash={} undo_depth={} redo_depth={} before_tree={:?} after_tree={:?}",
              transaction_id,
              entry.operation,
              entry.workspace_name,
              entry.focused_window_id,
              layout_state_hash(&entry.before),
              layout_state_hash(&entry.after),
              state.layout_history.undo_depth(),
              state.layout_history.redo_depth(),
              compact_workspace_trees(&entry.before),
              compact_workspace_trees(&entry.after),
            ));
            Ok(())
          }
          Err(err) => {
            state.layout_history.push_redo(entry);
            Err(err)
          }
        }
      }
      InvokeCommand::MoveWorkspace { direction } => {
        state.layout_history.clear("workspace move command");
        let workspace =
          subject_container.workspace().context("No workspace.")?;

        move_workspace_in_direction(&workspace, direction, state, config)
      }
      InvokeCommand::Position(args) => {
        match subject_container.as_window_container() {
          Ok(window) => {
            if args.centered {
              set_window_position(
                window,
                &WindowPositionTarget::Centered,
                state,
              )
            } else {
              set_window_position(
                window,
                &WindowPositionTarget::Coordinates(args.x_pos, args.y_pos),
                state,
              )
            }
          }
          _ => Ok(()),
        }
      }
      InvokeCommand::UpdateWorkspaceConfig {
        workspace,
        new_config,
      } => {
        let workspace = if let Some(workspace_name) = workspace {
          state
            .workspace_by_name(workspace_name)
            .context("Workspace doesn't exist.")?
        } else {
          subject_container.workspace().context("No workspace.")?
        };
        update_workspace_config(&workspace, state, config, new_config)
      }
      InvokeCommand::Resize(args) => {
        state.layout_history.clear("resize command");
        match subject_container.as_window_container() {
          Ok(window) => resize_window(
            &window,
            args.width.clone(),
            args.height.clone(),
            state,
          ),
          _ => Ok(()),
        }
      }
      InvokeCommand::SetFloating {
        centered,
        shown_on_top,
        x_pos,
        y_pos,
        width,
        height,
      } => match subject_container.as_window_container() {
        Ok(window) => {
          state.layout_history.clear("set floating command");
          let floating_defaults =
            &config.value.window_behavior.state_defaults.floating;
          let centered = centered.unwrap_or(floating_defaults.centered);

          let window = update_window_state(
            window.clone(),
            WindowState::Floating(FloatingStateConfig {
              centered,
              shown_on_top: shown_on_top
                .unwrap_or(floating_defaults.shown_on_top),
            }),
            state,
            config,
          )?;

          // Allow size and position to be set if window has not previously
          // been manually placed.
          if !window.has_custom_floating_placement() {
            if width.is_some() || height.is_some() {
              set_window_size(
                window.clone(),
                width.clone(),
                height.clone(),
                state,
              )?;
            }

            if centered {
              set_window_position(
                window,
                &WindowPositionTarget::Centered,
                state,
              )?;
            } else if x_pos.is_some() || y_pos.is_some() {
              set_window_position(
                window,
                &WindowPositionTarget::Coordinates(*x_pos, *y_pos),
                state,
              )?;
            }
          }

          Ok(())
        }
        _ => Ok(()),
      },
      InvokeCommand::SetFullscreen {
        maximized,
        shown_on_top,
      } => match subject_container.as_window_container() {
        Ok(window) => {
          state.layout_history.clear("set fullscreen command");
          let fullscreen_defaults =
            &config.value.window_behavior.state_defaults.fullscreen;

          update_window_state(
            window.clone(),
            WindowState::Fullscreen(FullscreenStateConfig {
              maximized: maximized
                .unwrap_or(fullscreen_defaults.maximized),
              shown_on_top: shown_on_top
                .unwrap_or(fullscreen_defaults.shown_on_top),
            }),
            state,
            config,
          )?;

          Ok(())
        }
        _ => Ok(()),
      },
      InvokeCommand::SetMinimized => {
        match subject_container.as_window_container() {
          Ok(window) => {
            state.layout_history.clear("set minimized command");
            update_window_state(
              window.clone(),
              WindowState::Minimized,
              state,
              config,
            )?;

            Ok(())
          }
          _ => Ok(()),
        }
      }
      InvokeCommand::SetTiling => {
        match subject_container.as_window_container() {
          Ok(window) => {
            state.layout_history.clear("set tiling command");
            update_window_state(
              window,
              WindowState::Tiling,
              state,
              config,
            )?;

            Ok(())
          }
          _ => Ok(()),
        }
      }
      InvokeCommand::SetTitleBarVisibility {
        // LINT: `visibility` is only used on Windows.
        #[cfg_attr(not(target_os = "windows"), allow(unused_variables))]
        visibility,
      } => match subject_container.as_window_container() {
        #[cfg(target_os = "windows")]
        Ok(window) => {
          _ = window.native().set_title_bar_visibility(
            *visibility == TitleBarVisibility::Shown,
          );
          Ok(())
        }
        _ => Ok(()),
      },
      // LINT: `args` is only used on Windows.
      #[cfg_attr(not(target_os = "windows"), allow(unused_variables))]
      InvokeCommand::SetTransparency(args) => {
        match subject_container.as_window_container() {
          #[cfg(target_os = "windows")]
          Ok(window) => {
            if let Some(opacity) = &args.opacity {
              _ = window.native().set_transparency(opacity);
            }

            if let Some(opacity_delta) = &args.opacity_delta {
              _ = window.native().adjust_transparency(opacity_delta);
            }

            Ok(())
          }
          _ => Ok(()),
        }
      }
      InvokeCommand::ShellExec {
        hide_window,
        command,
      } =>
      // Re-quote after split_ipc_args so paths with spaces stay one arg
      // for ShellExec.
      {
        shell_exec(&wm_common::join_ipc_args(command), *hide_window, state)
      }
      InvokeCommand::Size(args) => {
        match subject_container.as_window_container() {
          Ok(window) => set_window_size(
            window,
            args.width.clone(),
            args.height.clone(),
            state,
          ),
          _ => Ok(()),
        }
      }
      InvokeCommand::ToggleFloating {
        centered,
        shown_on_top,
      } => match subject_container.as_window_container() {
        Ok(window) => {
          state.layout_history.clear("toggle floating command");
          let floating_defaults =
            &config.value.window_behavior.state_defaults.floating;

          let centered = centered.unwrap_or(floating_defaults.centered);
          let target_state = WindowState::Floating(FloatingStateConfig {
            centered,
            shown_on_top: shown_on_top
              .unwrap_or(floating_defaults.shown_on_top),
          });

          let window = update_window_state(
            window.clone(),
            window.toggled_floating_state(target_state),
            state,
            config,
          )?;

          if !window.has_custom_floating_placement() && centered {
            set_window_position(
              window,
              &WindowPositionTarget::Centered,
              state,
            )?;
          }

          Ok(())
        }
        _ => Ok(()),
      },
      InvokeCommand::ToggleFullscreen {
        maximized,
        shown_on_top,
      } => match subject_container.as_window_container() {
        Ok(window) => {
          state.layout_history.clear("toggle fullscreen command");
          let fullscreen_defaults =
            &config.value.window_behavior.state_defaults.fullscreen;

          let target_state =
            WindowState::Fullscreen(FullscreenStateConfig {
              maximized: maximized
                .unwrap_or(fullscreen_defaults.maximized),
              shown_on_top: shown_on_top
                .unwrap_or(fullscreen_defaults.shown_on_top),
            });

          update_window_state(
            window.clone(),
            window.toggled_state(target_state, config),
            state,
            config,
          )?;

          Ok(())
        }
        _ => Ok(()),
      },
      InvokeCommand::ToggleMinimized => {
        match subject_container.as_window_container() {
          Ok(window) => {
            state.layout_history.clear("toggle minimized command");
            update_window_state(
              window.clone(),
              window.toggled_state(WindowState::Minimized, config),
              state,
              config,
            )?;

            Ok(())
          }
          _ => Ok(()),
        }
      }
      InvokeCommand::ToggleTiling => {
        match subject_container.as_window_container() {
          Ok(window) => {
            state.layout_history.clear("toggle tiling command");
            update_window_state(
              window.clone(),
              window.toggled_state(WindowState::Tiling, config),
              state,
              config,
            )?;

            Ok(())
          }
          _ => Ok(()),
        }
      }
      InvokeCommand::ToggleTilingDirection => {
        toggle_tiling_direction(subject_container, state, config)
      }
      InvokeCommand::SetTilingDirection { tiling_direction } => {
        set_tiling_direction(
          subject_container,
          state,
          config,
          tiling_direction,
        )
      }
      InvokeCommand::WmCycleFocus {
        omit_floating,
        omit_fullscreen,
        omit_minimized,
        omit_tiling,
      } => cycle_focus(
        *omit_floating,
        *omit_fullscreen,
        *omit_minimized,
        *omit_tiling,
        state,
        config,
      ),
      InvokeCommand::WmDisableBindingMode { name } => {
        disable_binding_mode(name, state);
        Ok(())
      }
      InvokeCommand::WmEnableBindingMode { name } => {
        enable_binding_mode(name, state, config)
      }
      InvokeCommand::WmDumpState { path } => {
        if let Some(path) = path {
          crate::commands::general::dump_wm_state_to_path(
            state, config, path,
          )?;
        } else {
          crate::commands::general::dump_wm_state(state, config)?;
        }
        Ok(())
      }
      InvokeCommand::WmExit => state.emit_exit(),
      InvokeCommand::WmUncloakNonTracked => {
        #[cfg(target_os = "windows")]
        {
          let skip: Vec<isize> = state
            .windows()
            .into_iter()
            .map(|w| w.native().id().0)
            .collect();
          match state.dispatcher.unhide_all_cloaked_windows(&skip) {
            Ok(n) => {
              let msg = format!(
                "wm-uncloak-non-tracked: uncloaked {n} orphan window(s)"
              );
              tracing::info!("{msg}");
              crate::commands::general::layout_debug_log(msg);
            }
            Err(err) => {
              let msg = format!("wm-uncloak-non-tracked: failed: {err:?}");
              tracing::warn!("{msg}");
              crate::commands::general::layout_debug_log(msg);
            }
          }
          if let Err(err) = state.manage_new_visible_windows(config) {
            tracing::warn!("post-uncloak manage scan failed: {err:?}");
          }
        }
        Ok(())
      }
      InvokeCommand::WmRedraw => {
        state
          .pending_sync
          .queue_container_to_redraw(state.root_container.clone());

        Ok(())
      }
      InvokeCommand::WmReloadConfig => reload_config(state, config),
      InvokeCommand::WmTogglePause => {
        toggle_pause(state);
        Ok(())
      }
      InvokeCommand::LoadLayout { path } => {
        let snapshot =
          crate::commands::general::read_layout_snapshot_file(path)?;
        let _summary = crate::commands::general::load_layout_snapshot(
          &snapshot, state, config,
        )?;
        state.layout_history.clear("load layout command");
        Ok(())
      }
    }
  }

  /// Runs cleanup tasks when the WM is exiting.
  pub(crate) fn cleanup(
    &mut self,
    config: &mut UserConfig,
    ipc_server: &mut IpcServer,
  ) {
    self.state.emit_event(WmEvent::ApplicationExiting);

    // Ensure that the WM is unpaused, otherwise, shutdown commands won't
    // get executed.
    self.state.is_paused = false;

    // Run user's shutdown commands.
    if let Err(err) = self.process_commands(
      &config.value.general.shutdown_commands.clone(),
      None,
      config,
    ) {
      tracing::warn!("Failed to run shutdown commands: {:?}", err);
    }

    // Uncloak / show every managed window BEFORE exit.
    // With hide_method=cloak, inactive-workspace windows stay DWM-cloaked.
    // Watcher skips restore on clean ApplicationExiting, so without this
    // those windows vanish from visible_windows() on next start and layout
    // restore cannot match them (Terminal/Code "disappeared" bug).
    self.restore_visibility_on_exit(config);

    // Emit remaining WM events before exiting.
    while let Ok(wm_event) = self.event_rx.try_recv() {
      tracing::info!(
        "Emitting WM event before shutting down: {:?}",
        wm_event
      );

      if let Err(err) = ipc_server.process_event(wm_event) {
        tracing::warn!("{:?}", err);
      }
    }

    // Drop the IPC TcpListener before process exit so Windows does not
    // leave a ghost LISTENING socket. Also stop the watcher so it does
    // not restart us. Prefer stop_and_wait from main; this sync stop
    // is a safety net for Drop.
    ipc_server.stop();
    let watcher_report = crate::ipc_conflict::kill_watcher_on_exit();
    tracing::info!("Exit watcher cleanup: {watcher_report}");
    crate::commands::general::layout_debug_log(format!(
      "wm-exit: IPC stopped; watcher cleanup: {watcher_report}"
    ));
  }

  /// Best-effort uncloak/show of all managed windows (Windows cloak
  /// `hide_method`).
  fn restore_visibility_on_exit(&self, config: &UserConfig) {
    let cloak = config.value.general.hide_method == HideMethod::Cloak;
    let mut restored = 0usize;
    for window in self.state.windows() {
      let native = window.native();
      #[cfg(target_os = "windows")]
      if cloak {
        if let Err(err) = native.set_cloaked(false) {
          tracing::warn!("Exit uncloak failed: {err:?}");
          continue;
        }
      }
      if let Err(err) = native.show() {
        tracing::warn!("Exit show failed: {err:?}");
        continue;
      }
      let _ = native.set_taskbar_visibility(true);
      restored += 1;
    }
    let msg = format!(
      "wm-exit: restored visibility on {restored} window(s) (cloak={cloak})"
    );
    tracing::info!("{msg}");
    crate::commands::general::layout_debug_log(msg);
  }
}

/// Reconciles GlazeWM's logical focus with the live OS foreground window
/// before dispatching an untargeted command (e.g. a keybinding).
///
/// Only adopts a managed window that is currently displayed on an active
/// workspace and not superseded by an active lifecycle focus recovery.
fn reconcile_live_foreground_before_command(
  state: &mut WmState,
  config: &mut UserConfig,
) -> anyhow::Result<()> {
  let Some(live_window) = state.displayed_managed_native_foreground()
  else {
    return Ok(());
  };

  if state.lifecycle_recovery_prefers_other_window(&live_window.native()) {
    return Ok(());
  }

  let live_container: Container = live_window.clone().into();
  if state.focused_container().as_ref() == Some(&live_container) {
    state.is_focus_synced = true;
    #[cfg(target_os = "windows")]
    if state.observed_native_foreground_id()
      != Some(live_window.native().id())
    {
      state.note_native_foreground(live_window.native().id());
    }
    return Ok(());
  }

  let live_native = live_window.native().clone();
  layout_debug_log(format!(
    "reconciling stale logical focus to live OS foreground handle={:?} before command",
    live_native.id()
  ));
  handle_window_focused(&live_native, None, state, config)
}

#[cfg(all(test, target_os = "windows"))]
mod fullscreen_focus_desync_tests {
  use std::time::{Duration, Instant};

  use tokio::sync::mpsc;
  use windows::Win32::UI::WindowsAndMessaging::{
    DispatchMessageW, PeekMessageW, TranslateMessage, MSG, PM_REMOVE,
  };
  use wm_common::{
    GapsConfig, InvokeCommand, TilingDirection, WindowState,
    WorkspaceConfig,
  };
  use wm_platform::{
    EventLoop, NativeWindow, PlatformEvent, Rect, WindowEvent,
    WindowEventNotification,
  };

  use super::*;
  use crate::{
    commands::{container::attach_container, monitor::add_monitor},
    models::{NativeMonitorProperties, Workspace},
    test_utils::TestNativeWindow,
    traits::WindowGetters,
  };

  /// Pumps pending Win32 messages on the current test thread so
  /// `TestNativeWindow` instances process activation and resize messages
  /// promptly.
  fn pump_messages() {
    let mut msg = MSG::default();
    // SAFETY: Standard Win32 message pump for windows created on this
    // thread.
    unsafe {
      while PeekMessageW(&raw mut msg, None, 0, 0, PM_REMOVE).as_bool() {
        let _ = TranslateMessage(&raw const msg);
        DispatchMessageW(&raw const msg);
      }
    }
  }

  /// Activates `target` as the real OS foreground window and waits briefly
  /// for `GetForegroundWindow()` to observe it.
  fn focus_real_os_window(wm: &WindowManager, target: &NativeWindow) {
    target.focus().expect("focus native test window");
    let deadline = Instant::now() + Duration::from_millis(500);
    while Instant::now() < deadline {
      pump_messages();
      if wm
        .state
        .dispatcher
        .focused_window()
        .is_ok_and(|fg| fg.id() == target.id())
      {
        return;
      }
      std::thread::sleep(Duration::from_millis(10));
    }
    let actual = wm.state.dispatcher.focused_window().ok().map(|w| w.id());
    panic!("expected OS foreground {:?}, got {:?}", target.id(), actual);
  }

  fn test_config() -> UserConfig {
    let config_path = std::env::temp_dir()
      .join(format!("glazewm-fs-desync-test-{}.yaml", Uuid::new_v4()));
    let yaml = concat!(
      "general:\n",
      "  cursor_jump:\n",
      "    enabled: false\n",
      "  hide_method: 'hide'\n",
      "gaps:\n",
      "  inner_gap: '0px'\n",
      "  outer_gap:\n",
      "    top: '0px'\n",
      "    right: '0px'\n",
      "    bottom: '0px'\n",
      "    left: '0px'\n",
      "window_behavior:\n",
      "  initial_state: 'tiling'\n",
      "  state_defaults:\n",
      "    fullscreen:\n",
      "      maximized: false\n",
      "      shown_on_top: false\n",
      "workspaces:\n",
      "  - name: '1'\n",
      "    keep_alive: true\n",
      "window_rules: []\n",
    );
    std::fs::write(&config_path, yaml).expect("write test config");
    let config = UserConfig::new(Some(config_path.clone()))
      .expect("load test config");
    let _ = std::fs::remove_file(&config_path);
    config
  }

  struct TwoWindowFixture {
    wm: WindowManager,
    config: UserConfig,
    brave: TestNativeWindow,
    terminal: TestNativeWindow,
    _event_loop: EventLoop,
  }

  impl TwoWindowFixture {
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

      let mut config = test_config();
      let mut wm = WindowManager {
        event_rx,
        exit_rx,
        state,
      };

      let spawn_rect =
        Rect::from_xy(work_area.left + 80, work_area.top + 80, 400, 300);
      let brave = TestNativeWindow::new_manageable(&spawn_rect);
      let terminal = TestNativeWindow::new_manageable(&spawn_rect);
      pump_messages();

      wm.state.set_primary_mouse_button_down_for_test(Some(false));
      for (label, native) in
        [("brave", brave.native()), ("terminal", terminal.native())]
      {
        wm.process_event(
          PlatformEvent::Window(WindowEvent::Shown {
            window: native.clone(),
            notification: WindowEventNotification(None),
          }),
          &mut config,
        )
        .expect("manage window");
        assert!(
          wm.state.window_from_native(native).is_some(),
          "expected {label} to be managed (visible={:?}, deferred={})",
          native.is_visible(),
          wm.state.has_deferred_drag_windows(),
        );
      }
      pump_messages();

      Self {
        wm,
        config,
        brave,
        terminal,
        _event_loop: event_loop,
      }
    }

    fn deliver_focus(&mut self, native: &NativeWindow) {
      self
        .wm
        .process_event(
          PlatformEvent::Window(WindowEvent::Focused {
            window: native.clone(),
            notification: WindowEventNotification(None),
            event_time_ms: None,
          }),
          &mut self.config,
        )
        .expect("process focus event");
      pump_messages();
    }

    fn toggle_fullscreen(&mut self) {
      self
        .wm
        .process_commands(
          &vec![InvokeCommand::ToggleFullscreen {
            maximized: None,
            shown_on_top: None,
          }],
          None,
          &mut self.config,
        )
        .expect("toggle fullscreen");
      pump_messages();
    }

    fn window_state(&self, native: &NativeWindow) -> WindowState {
      self
        .wm
        .state
        .window_from_native(native)
        .expect("managed window")
        .state()
    }

    fn focused_handle(&self) -> Option<wm_platform::WindowId> {
      self
        .wm
        .state
        .focused_container()
        .and_then(|c| c.as_window_container().ok())
        .map(|w| w.native().id())
    }
  }

  /// Reproduces the two-fullscreen `Super+F` unresponsive bug:
  ///
  /// Both `brave` and `terminal` are in `WindowState::Fullscreen`. Real OS
  /// foreground moves to `brave` (as in an Alt-Tab whose
  /// `EVENT_SYSTEM_FOREGROUND` for `brave` was missed), while GlazeWM's
  /// logical `focused_container` remains stuck on `terminal`. Pressing
  /// `Super+F` (`ToggleFullscreen`) must reconcile against
  /// `GetForegroundWindow()` and un-fullscreen `brave` instead of
  /// invisibly toggling `terminal` behind it.
  #[test]
  fn toggle_fullscreen_reconciles_os_foreground_when_both_windows_fullscreen(
  ) {
    let mut fx = TwoWindowFixture::new();
    let brave_native = fx.brave.native().clone();
    let terminal_native = fx.terminal.native().clone();

    // Put Brave into fullscreen.
    focus_real_os_window(&fx.wm, &brave_native);
    fx.deliver_focus(&brave_native);
    fx.toggle_fullscreen();
    assert!(
      matches!(fx.window_state(&brave_native), WindowState::Fullscreen(_)),
      "brave enters fullscreen"
    );

    // Switch to Terminal and put Terminal into fullscreen too.
    focus_real_os_window(&fx.wm, &terminal_native);
    fx.deliver_focus(&terminal_native);
    fx.toggle_fullscreen();
    assert!(
      matches!(
        fx.window_state(&terminal_native),
        WindowState::Fullscreen(_)
      ),
      "terminal enters fullscreen"
    );
    assert_eq!(fx.focused_handle(), Some(terminal_native.id()));

    // OS foreground switches back to fullscreen Brave without GlazeWM
    // receiving `WindowEvent::Focused` for Brave.
    focus_real_os_window(&fx.wm, &brave_native);
    assert_eq!(
      fx.focused_handle(),
      Some(terminal_native.id()),
      "precondition: WM logical focus is stale on terminal"
    );

    // User presses Super+F expecting Brave (the visible OS foreground
    // fullscreen window) to exit fullscreen.
    fx.toggle_fullscreen();

    assert_eq!(
      fx.window_state(&brave_native),
      WindowState::Tiling,
      "Super+F must un-fullscreen the live OS foreground window (brave)"
    );
    assert!(
      matches!(
        fx.window_state(&terminal_native),
        WindowState::Fullscreen(_)
      ),
      "Super+F must not silently toggle the buried terminal behind brave"
    );
    assert_eq!(fx.focused_handle(), Some(brave_native.id()));
    assert!(fx.wm.state.is_focus_synced);
  }

  /// Reproduces Alt-Tab #2 (`00:23:27.620`): OS foreground has already
  /// moved to fullscreen `brave` (without delivering
  /// `WindowEvent::Focused` for `brave`), and a trailing
  /// `UnknownForeground` event arrives for the dismissed `Task
  /// Switching` window. GlazeWM must recognize the event as
  /// stale and reconcile focus to the live managed foreground (`brave`).
  #[test]
  fn stale_unknown_foreground_after_alt_tab_reconciles_live_fullscreen_foreground(
  ) {
    let mut fx = TwoWindowFixture::new();
    let brave_native = fx.brave.native().clone();
    let terminal_native = fx.terminal.native().clone();
    let task_switcher = TestNativeWindow::new();

    // Brave is fullscreen; Terminal is tiling and focused in GlazeWM.
    focus_real_os_window(&fx.wm, &brave_native);
    fx.deliver_focus(&brave_native);
    fx.toggle_fullscreen();
    focus_real_os_window(&fx.wm, &terminal_native);
    fx.deliver_focus(&terminal_native);
    assert!(matches!(
      fx.window_state(&brave_native),
      WindowState::Fullscreen(_)
    ));
    assert_eq!(fx.window_state(&terminal_native), WindowState::Tiling);

    // Alt-Tab commits to fullscreen Brave without delivering Brave's focus
    // event, followed by a trailing `UnknownForeground` for Task
    // Switching.
    focus_real_os_window(&fx.wm, &brave_native);
    fx.deliver_focus(task_switcher.native());

    assert_eq!(
      fx.focused_handle(),
      Some(brave_native.id()),
      "stale Task Switching event must reconcile focus to live foreground brave"
    );
    assert!(fx.wm.state.is_focus_synced);
    assert_eq!(
      fx.wm.state.observed_native_foreground_id(),
      Some(brave_native.id())
    );
    assert_eq!(
      fx.wm.state.fullscreen_shell_marked.get(&brave_native.id()),
      Some(&true),
      "reconciled fullscreen brave should be shell-marked"
    );

    // Super+F now un-fullscreens Brave directly.
    fx.toggle_fullscreen();
    assert_eq!(fx.window_state(&brave_native), WindowState::Tiling);
    assert_eq!(fx.window_state(&terminal_native), WindowState::Tiling);
  }

  /// Reproduces the trailing `Task Switching` clobber (`00:18:58`,
  /// `00:23:40`): after Alt-Tab already focused fullscreen `brave` and
  /// shell-marked it, a stale `UnknownForeground` event for `Task
  /// Switching` arrives while `GetForegroundWindow()` is still `brave`.
  /// It must not unsync focus or strip `brave`'s shell fullscreen mark.
  #[test]
  fn stale_unknown_foreground_does_not_clobber_fullscreen_shell_mark() {
    let mut fx = TwoWindowFixture::new();
    let brave_native = fx.brave.native().clone();
    let task_switcher = TestNativeWindow::new();

    focus_real_os_window(&fx.wm, &brave_native);
    fx.deliver_focus(&brave_native);
    fx.toggle_fullscreen();
    assert!(fx.wm.state.is_focus_synced);
    assert_eq!(
      fx.wm.state.observed_native_foreground_id(),
      Some(brave_native.id())
    );
    assert_eq!(
      fx.wm.state.fullscreen_shell_marked.get(&brave_native.id()),
      Some(&true)
    );

    // Trailing Task Switching focus arrives while Brave is still live OS
    // foreground.
    fx.deliver_focus(task_switcher.native());

    assert!(
      fx.wm.state.is_focus_synced,
      "stale Task Switching event must not clear is_focus_synced"
    );
    assert_eq!(
      fx.wm.state.observed_native_foreground_id(),
      Some(brave_native.id()),
      "stale Task Switching event must not overwrite native_foreground"
    );
    assert_eq!(
      fx.wm.state.fullscreen_shell_marked.get(&brave_native.id()),
      Some(&true),
      "stale Task Switching event must not unmark fullscreen on live foreground"
    );
  }

  /// Guardrails:
  /// 1. When an unknown window (`task_switcher`) genuinely *is* the live
  ///    OS foreground (user is actively holding Alt-Tab), GlazeWM must
  ///    still mark focus unsynced and unmark fullscreen on the background
  ///    app.
  /// 2. `wm-dump-state` must remain read-only with respect to logical
  ///    focus so diagnostics capture desyncs faithfully.
  #[test]
  fn active_unknown_foreground_unmarks_fullscreen_and_dump_state_is_readonly(
  ) {
    let mut fx = TwoWindowFixture::new();
    let brave_native = fx.brave.native().clone();
    let terminal_native = fx.terminal.native().clone();
    let active_switcher =
      TestNativeWindow::new_manageable(&Rect::from_xy(120, 120, 300, 200));
    pump_messages();

    focus_real_os_window(&fx.wm, &brave_native);
    fx.deliver_focus(&brave_native);
    fx.toggle_fullscreen();
    assert_eq!(
      fx.wm.state.fullscreen_shell_marked.get(&brave_native.id()),
      Some(&true)
    );

    // Switcher genuinely owns live OS foreground.
    focus_real_os_window(&fx.wm, active_switcher.native());
    fx.deliver_focus(active_switcher.native());
    assert!(!fx.wm.state.is_focus_synced);
    assert_eq!(
      fx.wm.state.fullscreen_shell_marked.get(&brave_native.id()),
      Some(&false),
      "active unknown foreground must clear fullscreen shell mark"
    );
    assert_eq!(fx.focused_handle(), Some(brave_native.id()));

    // Now simulate a desync where terminal is live OS foreground while
    // logical focus is still brave, and ensure `wm-dump-state` does not
    // mutate logical focus.
    focus_real_os_window(&fx.wm, &terminal_native);
    let dump_path = std::env::temp_dir()
      .join(format!("glazewm-dump-readonly-{}.json", Uuid::new_v4()));
    fx.wm
      .process_commands(
        &vec![InvokeCommand::WmDumpState {
          path: Some(dump_path.clone()),
        }],
        None,
        &mut fx.config,
      )
      .expect("wm-dump-state");
    let _ = std::fs::remove_file(&dump_path);

    assert_eq!(
      fx.focused_handle(),
      Some(brave_native.id()),
      "wm-dump-state must not mutate logical focus before capturing"
    );
  }
}
