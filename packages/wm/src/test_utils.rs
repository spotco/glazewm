//! Helpers for tests that exercise Windows-native window identity.

use std::sync::atomic::{AtomicU64, Ordering};

use windows::{
  core::PCWSTR,
  Win32::{
    Foundation::{HWND, LPARAM, LRESULT, WPARAM},
    UI::WindowsAndMessaging::{
      CreateWindowExW, DefWindowProcW, DestroyWindow, RegisterClassW,
      ShowWindow, UnregisterClassW, SW_HIDE, SW_SHOWNOACTIVATE,
      WINDOW_EX_STYLE, WNDCLASSW, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW,
      WS_OVERLAPPEDWINDOW, WS_VISIBLE,
    },
  },
};
use wm_platform::{NativeWindow, NativeWindowWindowsExt, Rect};

static NEXT_TEST_WINDOW: AtomicU64 = AtomicU64::new(1);

unsafe extern "system" fn test_window_proc(
  hwnd: HWND,
  message: u32,
  wparam: WPARAM,
  lparam: LPARAM,
) -> LRESULT {
  DefWindowProcW(hwnd, message, wparam, lparam)
}

/// A real off-screen HWND for tests that need current Win32 identity.
///
/// The window is visible without activating and uses tool-window styling,
/// so it remains discoverable by monitor and owner APIs without appearing
/// in the taskbar or covering the user's desktop.
pub(crate) struct TestNativeWindow {
  hwnd: HWND,
  class_name: Vec<u16>,
  native: NativeWindow,
}

impl TestNativeWindow {
  pub(crate) fn new() -> Self {
    Self::create(
      HWND::default(),
      WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW,
      &Rect::from_xy(-32_000, -32_000, 160, 100),
      true,
    )
  }

  /// Creates a real top-level overlapped window that passes
  /// `check_is_manageable` (no `WS_EX_TOOLWINDOW` or `WS_EX_NOACTIVATE`)
  /// and responds to `SetWindowPos` without stealing foreground focus.
  pub(crate) fn new_manageable(rect: &Rect) -> Self {
    Self::create(HWND::default(), WINDOW_EX_STYLE(0), rect, false)
  }

  /// Creates a top-level window owned by `owner`.
  ///
  /// The owner link is a real Win32 `GW_OWNER` relationship. Callers that
  /// need a separate-process window use [`TestNativeWindow::new`], which
  /// passes no owner.
  pub(crate) fn with_owner(owner: &NativeWindow) -> Self {
    Self::create(
      HWND(owner.id().0),
      WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW,
      &Rect::from_xy(-32_000, -32_000, 160, 100),
      true,
    )
  }

  fn create(
    owner: HWND,
    ex_style: WINDOW_EX_STYLE,
    rect: &Rect,
    visible_on_create: bool,
  ) -> Self {
    let id = NEXT_TEST_WINDOW.fetch_add(1, Ordering::Relaxed);
    let class = format!("GlazeWmNativeTest{}-{id}", std::process::id());
    let class_name =
      class.encode_utf16().chain(Some(0)).collect::<Vec<_>>();
    let class = WNDCLASSW {
      lpfnWndProc: Some(test_window_proc),
      lpszClassName: PCWSTR(class_name.as_ptr()),
      ..Default::default()
    };
    let atom = unsafe { RegisterClassW(&raw const class) };
    assert_ne!(atom, 0, "register native test window class");

    let title = format!("GlazeWM native test window {id}")
      .encode_utf16()
      .chain(Some(0))
      .collect::<Vec<_>>();
    let style = if visible_on_create {
      WS_OVERLAPPEDWINDOW | WS_VISIBLE
    } else {
      WS_OVERLAPPEDWINDOW
    };
    let hwnd = unsafe {
      CreateWindowExW(
        ex_style,
        PCWSTR(class_name.as_ptr()),
        PCWSTR(title.as_ptr()),
        style,
        rect.x(),
        rect.y(),
        rect.width(),
        rect.height(),
        owner,
        None,
        None,
        None,
      )
    };
    assert_ne!(hwnd.0, 0, "create native test window");

    if !visible_on_create {
      // SAFETY: `hwnd` is a valid window created on this thread above.
      unsafe {
        let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
      }
    }

    Self {
      hwnd,
      class_name,
      native: NativeWindow::from_handle(hwnd.0),
    }
  }

  /// Hides the native test window (`SW_HIDE`) so `is_visible()` becomes
  /// `false`, matching an app hiding a transient window before destroy.
  pub(crate) fn hide(&self) {
    // SAFETY: `self.hwnd` is owned by this struct until `Drop`.
    unsafe {
      let _ = ShowWindow(self.hwnd, SW_HIDE);
    }
  }

  pub(crate) fn native(&self) -> &NativeWindow {
    &self.native
  }
}

impl Drop for TestNativeWindow {
  fn drop(&mut self) {
    unsafe {
      let _ = DestroyWindow(self.hwnd);
      let _ = UnregisterClassW(PCWSTR(self.class_name.as_ptr()), None);
    }
  }
}
