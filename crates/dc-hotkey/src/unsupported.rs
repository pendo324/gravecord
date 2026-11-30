//! No system-wide keybinds here: [`start`] refuses, and the caller keeps its in-window keybinds.

use crate::Part;

/// Never made on this platform; [`start`] refuses first.
pub struct Hook(());

/// Refuses: this platform has no system-wide keyboard hook yet.
pub fn start(
    shortcut: Vec<Part>,
    on_change: impl Fn(bool) + Send + Sync + 'static,
) -> Result<Hook, &'static str> {
    let _ = (shortcut, on_change);
    Err("System-wide keybinds are not available on this platform")
}

/// Refuses, as [`start`] does.
pub fn start_named(
    name: &str,
    description: &str,
    shortcut: Vec<Part>,
    on_change: impl Fn(bool) + Send + Sync + 'static,
) -> Result<Hook, &'static str> {
    let _ = (name, description);
    start(shortcut, on_change)
}

impl Hook {
    /// The keybind changed on the settings page.
    pub fn set_shortcut(&self, shortcut: Vec<Part>) {
        let _ = shortcut;
    }

    pub fn set_hide_mouse_button(&self, hide: bool) {
        let _ = hide;
    }

    pub fn trigger_description(&self) -> Option<String> {
        None
    }

    /// Lets go of the keybind.
    pub fn stop(self) {}
}

/// Never made on this platform; [`watch_mouse`] refuses first.
pub struct MouseTap(());

/// Refuses: this platform has no global raw mouse listener yet.
pub fn watch_mouse(
    on_button: impl Fn(u32, bool) + Send + Sync + 'static,
) -> Result<MouseTap, &'static str> {
    let _ = on_button;
    Err("System-wide keybinds are not available on this platform")
}

impl MouseTap {
    pub fn stop(self) {}
}
