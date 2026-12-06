//! Window tracking: detect focused window and restore focus.
//!
//! Auto-detects the compositor at runtime and provides the appropriate backend.

pub mod dbus;
pub mod hyprland;
pub mod niri;
pub mod sway;
pub mod x11;

use tracing::{info, warn};

/// Trait for tracking and restoring window focus.
pub trait WindowTracker: Send + Sync {
    /// Get the identifier of the currently focused window.
    fn get_focused_window(&self) -> anyhow::Result<String>;

    /// Focus the window with the given identifier.
    fn focus_window(&self, id: &str) -> anyhow::Result<()>;

    /// Get the window class of the currently focused window (e.g. "Alacritty", "firefox").
    /// Returns `None` if the compositor does not support this query.
    ///
    /// Implemented on Hyprland, Niri, Sway and X11. Returns `None` on KDE and
    /// GNOME (`DbusTracker`), neither of which exposes an unprivileged query
    /// for the focused window class: GNOME would need a Shell extension (#72),
    /// KDE the `org_kde_plasma_window_management` Wayland protocol (#127).
    ///
    /// Deliberately required, with no default: a defaulted `None` here silently
    /// disabled terminal detection on four platforms until #71, because every
    /// new tracker inherited the gap without a compile error. A backend that
    /// cannot answer has to say so with an explicit `None`.
    fn get_focused_window_class(&self) -> Option<String>;

    /// [`get_focused_window`](Self::get_focused_window), with the class when
    /// the same query reports it, so knowing whether the window is a terminal
    /// costs no lookup of its own later.
    ///
    /// Defaulted, unlike the class query above, because the default cannot
    /// hide a terminal: its `class: None` means "not captured", and the
    /// caller then reads [`get_focused_window_class`](Self::get_focused_window_class)
    /// when it needs the answer, as before. A backend overrides it only when
    /// one query gives both (one `hyprctl`, `niri msg` or sway tree read).
    fn get_focused_window_and_class(&self) -> anyhow::Result<FocusedWindow> {
        Ok(FocusedWindow {
            id: self.get_focused_window()?,
            class: None,
        })
    }
}

/// The window focused when a dictation started.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FocusedWindow {
    /// What [`WindowTracker::focus_window`] takes.
    pub id: String,
    /// As [`WindowTracker::get_focused_window_class`] reports it; `None` when
    /// it was not captured or the window reports none.
    pub class: Option<String>,
}

/// A no-op tracker that always succeeds without doing anything.
///
/// Used as a graceful fallback when compositor detection fails.
pub struct NoopTracker;

impl WindowTracker for NoopTracker {
    fn get_focused_window(&self) -> anyhow::Result<String> {
        Ok("noop".to_string())
    }

    fn focus_window(&self, _id: &str) -> anyhow::Result<()> {
        Ok(())
    }

    /// No compositor was detected, so there is no focused window to report.
    fn get_focused_window_class(&self) -> Option<String> {
        None
    }
}

/// Auto-detect the compositor and return the appropriate `WindowTracker`.
///
/// Detection order:
/// 1. `$HYPRLAND_INSTANCE_SIGNATURE` → Hyprland
/// 2. `$NIRI_SOCKET` → Niri
/// 3. `$SWAYSOCK` → Sway
/// 4. `$XDG_SESSION_TYPE == x11` → X11
/// 5. `$XDG_CURRENT_DESKTOP` contains gnome or kde → DbusTracker
/// 6. Fallback → NoopTracker
pub fn detect_tracker() -> Box<dyn WindowTracker> {
    if std::env::var("HYPRLAND_INSTANCE_SIGNATURE").is_ok() {
        info!("detected Hyprland compositor for window tracking");
        return Box::new(hyprland::HyprlandTracker::new());
    }

    if std::env::var("NIRI_SOCKET").is_ok() {
        info!("detected Niri compositor for window tracking");
        return Box::new(niri::NiriTracker::new());
    }

    if std::env::var("SWAYSOCK").is_ok() {
        info!("detected Sway compositor for window tracking");
        return Box::new(sway::SwayTracker::new());
    }

    if std::env::var("XDG_SESSION_TYPE")
        .map(|v| v == "x11")
        .unwrap_or(false)
    {
        info!("detected X11 session for window tracking");
        match x11::X11Tracker::new() {
            Ok(tracker) => return Box::new(tracker),
            Err(e) => {
                warn!("failed to initialize X11 tracker: {e}; falling back to noop");
            }
        }
    }

    // Check for GNOME/KDE on Wayland (stub/placeholder).
    if let Ok(desktop) = std::env::var("XDG_CURRENT_DESKTOP") {
        let desktop_lower = desktop.to_lowercase();
        if desktop_lower.contains("gnome") || desktop_lower.contains("kde") {
            info!("detected {desktop} desktop — window tracking is limited; using D-Bus stub");
            return Box::new(dbus::DbusTracker::new(&desktop));
        }
    }

    warn!("could not detect compositor — window tracking disabled (using noop)");
    Box::new(NoopTracker)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn noop_tracker_always_succeeds() {
        let tracker = NoopTracker;
        let id = tracker.get_focused_window().unwrap();
        assert_eq!(id, "noop");
        tracker.focus_window("anything").unwrap();
        // The default captures the id alone: the class is left to a later
        // `get_focused_window_class`.
        let window = tracker.get_focused_window_and_class().unwrap();
        assert_eq!(
            window,
            FocusedWindow {
                id: "noop".to_string(),
                class: None,
            }
        );
    }

    #[test]
    fn detect_tracker_returns_something() {
        // In a test environment, we may not have any compositor running,
        // but detect_tracker should never panic — it should return NoopTracker.
        let tracker = detect_tracker();
        // Just verify it doesn't panic on use.
        let _ = tracker.get_focused_window();
    }
}
