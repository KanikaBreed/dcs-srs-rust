#![forbid(unsafe_code)]
//! System-tray icon (upstream `NotifyIcon` in `App.xaml.cs` at pinned
//! `d01f540c`: always created, context menu Show/Quit, double-click
//! shows the main window). The icon artwork is an original
//! programmatic drawing; no upstream asset is copied.
//!
//! Creation is best-effort: headless sessions and desktops without a
//! StatusNotifier/AppIndicator host simply run without a tray icon.
//! Events are polled from the UI tick through the crate-global
//! channels; there is exactly one consumer (the desktop `App`).
use tray_icon::{
    Icon, TrayIcon, TrayIconBuilder, TrayIconEvent,
    menu::{Menu, MenuEvent, MenuId, MenuItem},
};

const SHOW_ID: &str = "srs-tray-show";
const QUIT_ID: &str = "srs-tray-quit";
const ICON_SIZE: u32 = 32;

/// Actions drained from the tray/menu channels by the UI tick.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TrayAction {
    /// Tray click/double-click or the Show menu item.
    Show,
    /// The Quit menu item.
    Quit,
}

/// Owned tray icon plus its menu item ids. Dropping it removes the icon.
pub struct Tray {
    _icon: TrayIcon,
    show_id: MenuId,
    quit_id: MenuId,
}

impl Tray {
    /// Builds the icon and context menu. Returns `None` when the
    /// platform tray is unavailable (no notification host, headless
    /// session); the caller continues without a tray.
    pub fn new() -> Option<Self> {
        let show = MenuItem::with_id(SHOW_ID, "Show", true, None);
        let quit = MenuItem::with_id(QUIT_ID, "Quit", true, None);
        let show_id = show.id().clone();
        let quit_id = quit.id().clone();
        let menu = Menu::new();
        menu.append(&show).ok()?;
        menu.append(&quit).ok()?;
        let icon = Icon::from_rgba(tray_rgba(), ICON_SIZE, ICON_SIZE).ok()?;
        let icon = TrayIconBuilder::new()
            .with_menu(Box::new(menu))
            .with_icon(icon)
            .with_tooltip("DCS SRS")
            .build()
            .ok()?;
        Some(Self {
            _icon: icon,
            show_id,
            quit_id,
        })
    }

    /// Drains at most one pending tray/menu event. Menu events win so
    /// an explicit Quit is never buried behind click noise.
    pub fn poll(&self) -> Option<TrayAction> {
        if let Ok(event) = MenuEvent::receiver().try_recv() {
            if event.id == self.show_id {
                return Some(TrayAction::Show);
            }
            if event.id == self.quit_id {
                return Some(TrayAction::Quit);
            }
        }
        match TrayIconEvent::receiver().try_recv() {
            // Left click (and Windows double-click) shows the window,
            // matching upstream's NotifyIcon_Show.
            Ok(TrayIconEvent::Click { .. } | TrayIconEvent::DoubleClick { .. }) => {
                Some(TrayAction::Show)
            }
            _ => None,
        }
    }
}

/// Original 32x32 RGBA artwork: dark rounded tile, light headset arc
/// and ear cups, microphone boom, teal centre dot.
fn tray_rgba() -> Vec<u8> {
    let mut rgba = vec![0u8; (ICON_SIZE * ICON_SIZE * 4) as usize];
    let px = |x: u32, y: u32| -> usize { ((y * ICON_SIZE + x) * 4) as usize };
    for y in 0..ICON_SIZE {
        for x in 0..ICON_SIZE {
            let (fx, fy) = (x as f32 - 15.5, y as f32 - 15.5);
            let r2 = fx * fx + fy * fy;
            // Rounded tile.
            let in_tile = (3..=28).contains(&x)
                && (3..=28).contains(&y)
                && !(x < 7 && y < 7 && (x as f32 - 6.5).powi(2) + (y as f32 - 6.5).powi(2) > 16.0)
                && !(x > 24
                    && y < 7
                    && (x as f32 - 24.5).powi(2) + (y as f32 - 6.5).powi(2) > 16.0)
                && !(x < 7
                    && y > 24
                    && (x as f32 - 6.5).powi(2) + (y as f32 - 24.5).powi(2) > 16.0)
                && !(x > 24
                    && y > 24
                    && (x as f32 - 24.5).powi(2) + (y as f32 - 24.5).powi(2) > 16.0);
            if in_tile {
                rgba[px(x, y)..px(x, y) + 4].copy_from_slice(&[30, 34, 40, 255]);
            }
            // Headset band (upper arc).
            if (36.0..=58.0).contains(&r2) && y < 16 {
                rgba[px(x, y)..px(x, y) + 4].copy_from_slice(&[220, 226, 232, 255]);
            }
            // Ear cups.
            let cup = ((8..=11).contains(&x) || (20..=23).contains(&x)) && (13..=19).contains(&y);
            if cup {
                rgba[px(x, y)..px(x, y) + 4].copy_from_slice(&[220, 226, 232, 255]);
            }
            // Microphone boom from the right cup toward the centre:
            // within one pixel of the segment (22,19)-(17,21).
            let (ax, ay, bx, by) = (22.0f32, 19.0f32, 17.0f32, 21.0f32);
            let (abx, aby) = (bx - ax, by - ay);
            let t = (((x as f32 - ax) * abx + (y as f32 - ay) * aby) / (abx * abx + aby * aby))
                .clamp(0.0, 1.0);
            let (qx, qy) = (ax + t * abx, ay + t * aby);
            let boom = (x as f32 - qx).powi(2) + (y as f32 - qy).powi(2) <= 1.0;
            if boom {
                rgba[px(x, y)..px(x, y) + 4].copy_from_slice(&[220, 226, 232, 255]);
            }
            // Centre dot.
            if r2 <= 9.0 {
                rgba[px(x, y)..px(x, y) + 4].copy_from_slice(&[32, 190, 170, 255]);
            }
        }
    }
    rgba
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn icon_is_32x32_with_transparent_corners_and_opaque_artwork() {
        let rgba = tray_rgba();
        assert_eq!(rgba.len(), 32 * 32 * 4);
        let px = |x: usize, y: usize| &rgba[((y * 32 + x) * 4)..((y * 32 + x) * 4) + 4];
        assert_eq!(px(0, 0)[3], 0, "corner transparent");
        assert_eq!(px(31, 31)[3], 0, "corner transparent");
        assert_eq!(px(16, 16), [32, 190, 170, 255], "centre dot");
        assert_eq!(px(15, 8)[3], 255, "headset band opaque");
        let opaque = rgba.chunks_exact(4).filter(|p| p[3] == 255).count();
        assert!(opaque > 400, "tile and artwork cover the icon: {opaque}");
    }
}
