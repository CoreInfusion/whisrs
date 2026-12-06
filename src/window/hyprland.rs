//! Hyprland window tracking via `hyprctl` commands.

use std::process::Command;

use anyhow::Context;
use serde::Deserialize;
use tracing::debug;

use super::{FocusedWindow, WindowTracker};

/// Window tracker for the Hyprland compositor.
///
/// Uses `hyprctl activewindow -j` to query and `hyprctl dispatch focuswindow`
/// to restore focus.
pub struct HyprlandTracker;

impl Default for HyprlandTracker {
    fn default() -> Self {
        Self
    }
}

impl HyprlandTracker {
    pub fn new() -> Self {
        Self
    }
}

/// Parsed JSON output from `hyprctl activewindow -j`.
#[derive(Debug, Deserialize)]
struct HyprctlActiveWindow {
    /// Window address (hex string like "0x5678abcd").
    address: String,
    /// Window class (e.g. "Alacritty", "firefox").
    #[serde(default)]
    class: String,
}

impl WindowTracker for HyprlandTracker {
    fn get_focused_window(&self) -> anyhow::Result<String> {
        let parsed = query_active_window()?;
        debug!("hyprland focused window: {}", parsed.address);
        Ok(parsed.address)
    }

    fn get_focused_window_class(&self) -> Option<String> {
        match query_active_window() {
            Ok(parsed) => class_of(parsed.class),
            Err(err) => {
                debug!("hyprland focused window class: {err:#}");
                None
            }
        }
    }

    /// One `hyprctl activewindow -j` run for both.
    fn get_focused_window_and_class(&self) -> anyhow::Result<FocusedWindow> {
        let parsed = query_active_window()?;
        debug!("hyprland focused window: {}", parsed.address);
        Ok(FocusedWindow {
            id: parsed.address,
            class: class_of(parsed.class),
        })
    }

    fn focus_window(&self, id: &str) -> anyhow::Result<()> {
        // Hyprland expects: hyprctl dispatch focuswindow address:<ADDR>
        // The address from activewindow already includes "0x" prefix.
        let target = format!("address:{id}");
        debug!("focusing hyprland window: {target}");

        let output = Command::new("hyprctl")
            .args(["dispatch", "focuswindow", &target])
            .output()
            .context("failed to run hyprctl dispatch focuswindow")?;

        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            anyhow::bail!("hyprctl dispatch focuswindow failed: {stderr}");
        }

        Ok(())
    }
}

fn query_active_window() -> anyhow::Result<HyprctlActiveWindow> {
    let output = Command::new("hyprctl")
        .args(["activewindow", "-j"])
        .output()
        .context("failed to run hyprctl — is Hyprland running?")?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        anyhow::bail!("hyprctl activewindow failed: {stderr}");
    }

    let stdout = String::from_utf8_lossy(&output.stdout);
    serde_json::from_str(&stdout).context("failed to parse hyprctl activewindow JSON")
}

/// `None` for the empty class Hyprland reports for some windows.
fn class_of(class: String) -> Option<String> {
    if class.is_empty() {
        debug!("hyprland focused window class: empty (no class reported)");
        None
    } else {
        debug!("hyprland focused window class: {class}");
        Some(class)
    }
}
