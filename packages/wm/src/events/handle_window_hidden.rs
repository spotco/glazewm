use tracing::info;
use wm_common::{DisplayState, HideMethod};
use wm_platform::NativeWindow;

use crate::{
  commands::window::unmanage_window_at, traits::WindowGetters,
  user_config::UserConfig, wm_state::WmState,
};

pub fn handle_window_hidden(
  native_window: &NativeWindow,
  event_time_ms: Option<u32>,
  state: &mut WmState,
  config: &UserConfig,
) -> anyhow::Result<()> {
  let found_window = state.window_from_native(native_window);

  if let Some(window) = found_window {
    info!("Window hidden: {window}");

    // Update the display state.
    if config.value.general.hide_method != HideMethod::PlaceInCorner
      && window.display_state() == DisplayState::Hiding
    {
      window.set_display_state(DisplayState::Hidden);
      return Ok(());
    }

    // Unmanage the window if it's not in a display state transition. Also,
    // since window events are not 100% guaranteed to be in correct order,
    // we need to ignore events where the window is not actually hidden.
    if window.display_state() == DisplayState::Shown
      && !window.native().is_visible().unwrap_or(false)
    {
      unmanage_window_at(window, event_time_ms, state)?;
    }
  } else if !native_window.is_visible().unwrap_or(false)
    && state
      .remove_deferred_drag_window(native_window.id())
      .is_some()
  {
    tracing::debug!(
      "Dropped deferred drag window on hide: {:?}",
      native_window.id()
    );
  }

  Ok(())
}
