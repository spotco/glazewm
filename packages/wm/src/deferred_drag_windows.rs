//! Deferred management for newly shown windows created during a mouse
//! drag.
//!
//! Browsers and docked-tab applications tear off a dragged tab into a new
//! top-level window while the primary mouse button is still held down (and
//! emit `EVENT_OBJECT_SHOW` shortly before entering their OS modal
//! move/size loop). Managing and tiling that transient window immediately
//! shifts existing sibling windows — moving a vertical tab strip directly
//! under the cursor and triggering a self-sustaining detach/re-attach
//! oscillation loop.
//!
//! Deferring management until the drag finishes (mouse button release and
//! exit from any modal move/size loop) lets the source app handle
//! re-attach natively without workspace thrash, while still managing and
//! tiling any torn-off window that survives drop.

use std::time::{Duration, Instant};

#[cfg(target_os = "windows")]
use wm_platform::NativeWindowWindowsExt;
use wm_platform::{NativeWindow, WindowId};

/// Grace period after primary mouse button release before flushing an
/// entry whose `EVENT_SYSTEM_MOVESIZEEND` was not observed.
pub(crate) const MOVESIZE_END_GRACE: Duration = Duration::from_millis(150);

/// Metadata for a newly shown unmanaged window deferred during an active
/// drag gesture.
#[derive(Clone, Debug)]
pub(crate) struct DeferredDragWindow {
  /// Native handle of the deferred window.
  pub(crate) native: NativeWindow,
  /// Whether this window is currently inside an OS modal move/size loop.
  pub(crate) in_movesize: bool,
  /// Whether this window entered an OS modal move/size loop while
  /// deferred.
  pub(crate) saw_movesize: bool,
  /// First instant the primary mouse button was observed up while this
  /// entry was still waiting on `EVENT_SYSTEM_MOVESIZEEND`.
  button_released_at: Option<Instant>,
}

/// Ordered collection of newly shown windows awaiting drag completion
/// before being handed to `manage_window`.
#[derive(Debug, Default)]
pub(crate) struct DeferredDragWindows {
  entries: Vec<DeferredDragWindow>,
}

impl DeferredDragWindows {
  /// Returns whether no windows are currently deferred.
  #[must_use]
  pub(crate) fn is_empty(&self) -> bool {
    self.entries.is_empty()
  }

  /// Returns whether `window_id` is currently deferred.
  #[must_use]
  pub(crate) fn contains(&self, window_id: WindowId) -> bool {
    self
      .entries
      .iter()
      .any(|entry| entry.native.id() == window_id)
  }

  /// Records or refreshes a newly shown window while a drag gesture is
  /// active.
  pub(crate) fn defer(&mut self, native: NativeWindow, in_movesize: bool) {
    let window_id = native.id();
    if let Some(existing) = self
      .entries
      .iter_mut()
      .find(|entry| entry.native.id() == window_id)
    {
      existing.native = native;
      existing.in_movesize |= in_movesize;
      existing.saw_movesize |= in_movesize;
      existing.button_released_at = None;
      return;
    }

    self.entries.push(DeferredDragWindow {
      native,
      in_movesize,
      saw_movesize: in_movesize,
      button_released_at: None,
    });
  }

  /// Removes and returns a deferred entry by native handle ID.
  pub(crate) fn remove(
    &mut self,
    window_id: WindowId,
  ) -> Option<DeferredDragWindow> {
    let index = self
      .entries
      .iter()
      .position(|entry| entry.native.id() == window_id)?;
    Some(self.entries.remove(index))
  }

  /// Marks a deferred window as having entered an OS modal move/size loop.
  ///
  /// Returns `true` if `window_id` was deferred.
  pub(crate) fn mark_movesize_start(
    &mut self,
    window_id: WindowId,
  ) -> bool {
    if let Some(entry) = self
      .entries
      .iter_mut()
      .find(|entry| entry.native.id() == window_id)
    {
      entry.in_movesize = true;
      entry.saw_movesize = true;
      entry.button_released_at = None;
      return true;
    }

    false
  }

  /// Updates a deferred window upon `EVENT_SYSTEM_MOVESIZEEND`.
  ///
  /// Returns `Some(entry)` immediately when the primary mouse button is no
  /// longer held (drop completed). When the button is still held (e.g. a
  /// browser hover-reattaching a tab right before hiding the temporary
  /// window), keeps the entry deferred so the imminent hide/destroy cleans
  /// it up without a manage flicker.
  pub(crate) fn take_on_movesize_end(
    &mut self,
    window_id: WindowId,
    primary_button_down: bool,
  ) -> Option<DeferredDragWindow> {
    let index = self
      .entries
      .iter()
      .position(|entry| entry.native.id() == window_id)?;

    self.entries[index].in_movesize = false;

    if primary_button_down {
      return None;
    }

    Some(self.entries.remove(index))
  }

  /// Removes and returns all deferred entries that are ready to be managed
  /// at `now`.
  ///
  /// Entries that are no longer live/visible are dropped. While
  /// `primary_button_down` is `true`, no entries are returned. When the
  /// button is up, entries not waiting on `MOVESIZEEND` flush immediately,
  /// and entries still marked `in_movesize` wait up to
  /// `MOVESIZE_END_GRACE` before flushing once `is_still_in_movesize`
  /// reports `false`.
  pub(crate) fn take_ready(
    &mut self,
    primary_button_down: bool,
    now: Instant,
    is_live_visible: impl Fn(&NativeWindow) -> bool,
    is_still_in_movesize: impl Fn(&NativeWindow) -> bool,
  ) -> Vec<DeferredDragWindow> {
    self.entries.retain(|entry| is_live_visible(&entry.native));

    if primary_button_down {
      for entry in &mut self.entries {
        entry.button_released_at = None;
      }
      return Vec::new();
    }

    let mut ready = Vec::new();
    let mut remaining = Vec::with_capacity(self.entries.len());

    for mut entry in self.entries.drain(..) {
      if !entry.in_movesize {
        ready.push(entry);
        continue;
      }

      let released_at = *entry.button_released_at.get_or_insert(now);
      let grace_elapsed =
        now.saturating_duration_since(released_at) >= MOVESIZE_END_GRACE;
      if grace_elapsed && !is_still_in_movesize(&entry.native) {
        entry.in_movesize = false;
        ready.push(entry);
      } else {
        remaining.push(entry);
      }
    }

    self.entries = remaining;
    ready
  }

  /// Drops entries whose native window is no longer valid or visible.
  pub(crate) fn prune_invalid(&mut self) {
    self.entries.retain(|entry| is_live_visible(&entry.native));
  }
}

/// Returns whether `native` still refers to a live, visible window.
#[must_use]
pub(crate) fn is_live_visible(native: &NativeWindow) -> bool {
  if !native.is_valid() || !native.is_visible().unwrap_or(false) {
    return false;
  }

  #[cfg(target_os = "windows")]
  if !native.identity_is_current() {
    return false;
  }

  true
}

/// Returns whether `native` is currently inside an OS modal move/size
/// loop.
#[must_use]
pub(crate) fn is_native_in_movesize_loop(native: &NativeWindow) -> bool {
  #[cfg(target_os = "windows")]
  {
    native.is_in_move_size_loop()
  }
  #[cfg(not(target_os = "windows"))]
  {
    let _ = native;
    false
  }
}

#[cfg(all(test, target_os = "windows"))]
mod tests {
  use std::time::{Duration, Instant};

  use super::{DeferredDragWindows, MOVESIZE_END_GRACE};
  use crate::test_utils::TestNativeWindow;

  #[test]
  fn defer_and_remove_tracks_duplicates_idempotently() {
    let win = TestNativeWindow::new();
    let mut deferred = DeferredDragWindows::default();

    deferred.defer(win.native().clone(), false);
    assert!(deferred.contains(win.native().id()));
    assert!(!deferred.is_empty());

    // Duplicate show (e.g. SHOW followed by UNCLOAKED) updates in place.
    deferred.defer(win.native().clone(), true);
    assert_eq!(deferred.entries.len(), 1);
    assert!(deferred.entries[0].in_movesize);
    assert!(deferred.entries[0].saw_movesize);

    let removed = deferred.remove(win.native().id());
    assert!(removed.is_some());
    assert!(deferred.is_empty());
  }

  #[test]
  fn movesize_end_while_button_down_keeps_deferred_for_reattach_hide() {
    let win = TestNativeWindow::new();
    let mut deferred = DeferredDragWindows::default();

    deferred.defer(win.native().clone(), false);
    assert!(deferred.mark_movesize_start(win.native().id()));

    // Hover re-attach emits MOVESIZEEND while LMB is still down.
    let taken = deferred.take_on_movesize_end(win.native().id(), true);
    assert!(taken.is_none());
    assert!(deferred.contains(win.native().id()));

    // Imminent HIDE/DESTROY drops it without ever managing it.
    assert!(deferred.remove(win.native().id()).is_some());
    assert!(deferred.is_empty());
  }

  #[test]
  fn movesize_end_after_button_release_flushes_immediately() {
    let win = TestNativeWindow::new();
    let mut deferred = DeferredDragWindows::default();

    deferred.defer(win.native().clone(), false);
    assert!(deferred.mark_movesize_start(win.native().id()));

    let taken = deferred.take_on_movesize_end(win.native().id(), false);
    assert!(taken.is_some());
    assert!(taken.expect("entry").saw_movesize);
    assert!(deferred.is_empty());
  }

  #[test]
  fn take_ready_waits_for_movesize_grace_then_flushes_if_end_was_missed() {
    let win = TestNativeWindow::new();
    let mut deferred = DeferredDragWindows::default();

    deferred.defer(win.native().clone(), false);
    assert!(deferred.mark_movesize_start(win.native().id()));

    let t0 = Instant::now();
    // Button up right before MOVESIZEEND: waits inside grace window.
    let ready_now = deferred.take_ready(false, t0, |_| true, |_| false);
    assert!(ready_now.is_empty());
    assert!(deferred.contains(win.native().id()));

    // Still inside grace window: still waiting.
    let ready_early = deferred.take_ready(
      false,
      t0 + Duration::from_millis(50),
      |_| true,
      |_| false,
    );
    assert!(ready_early.is_empty());

    // Grace elapsed, OS still reports in movesize: keep waiting.
    let ready_still_moving = deferred.take_ready(
      false,
      t0 + MOVESIZE_END_GRACE,
      |_| true,
      |_| true,
    );
    assert!(ready_still_moving.is_empty());

    // Grace elapsed and OS confirms movesize ended: flush.
    let ready_done = deferred.take_ready(
      false,
      t0 + MOVESIZE_END_GRACE,
      |_| true,
      |_| false,
    );
    assert_eq!(ready_done.len(), 1);
    assert!(deferred.is_empty());
  }

  #[test]
  fn take_ready_flushes_non_movesize_window_immediately_on_button_up() {
    let win = TestNativeWindow::new();
    let mut deferred = DeferredDragWindows::default();

    deferred.defer(win.native().clone(), false);
    let now = Instant::now();

    assert!(deferred
      .take_ready(true, now, |_| true, |_| false)
      .is_empty());
    let ready = deferred.take_ready(false, now, |_| true, |_| false);
    assert_eq!(ready.len(), 1);
    assert!(!ready[0].saw_movesize);
    assert!(deferred.is_empty());
  }

  #[test]
  fn take_ready_drops_hidden_or_dead_entries() {
    let win = TestNativeWindow::new();
    let mut deferred = DeferredDragWindows::default();

    deferred.defer(win.native().clone(), false);
    let ready =
      deferred.take_ready(false, Instant::now(), |_| false, |_| false);
    assert!(ready.is_empty());
    assert!(deferred.is_empty());
  }
}
