//! Pure math for auto-pause: which monitors are fully covered by ordinary
//! windows, and whether the foreground window is fullscreen.
use std::sync::atomic::{AtomicBool, Ordering};

use crate::geom::Rect;

/// What auto-pause needs to know about one top-level window.
#[derive(Clone, Copy, Debug, Default)]
pub struct WindowInfo {
    pub rect: Rect,
    pub visible: bool,
    pub iconic: bool,
    /// Maximized (`IsZoomed`). With an auto-hidden taskbar its rect fills the
    /// whole monitor, but it is an ordinary window, never fullscreen.
    pub maximized: bool,
    pub cloaked: bool,
    pub tool_window: bool,
    pub no_activate: bool,
    pub app_window: bool,
    pub has_owner: bool,
    /// Progman, WorkerW, Shell_TrayWnd, Shell_SecondaryTrayWnd and similar.
    pub shell: bool,
}

/// Which monitors are fully covered, and whether all of them are.
#[derive(Debug, PartialEq)]
pub struct Coverage {
    pub per_monitor: Vec<bool>,
    pub all: bool,
}

/// The Alt-Tab rule: a window the user would think of as an app window.
pub fn is_ordinary(w: &WindowInfo) -> bool {
    w.visible
        && !w.iconic
        && !w.cloaked
        && !w.shell
        && !w.tool_window
        && !(w.no_activate && !w.app_window)
        && !(w.has_owner && !w.app_window)
        && !w.rect.is_empty()
}

/// Removes `cut` from `r`, pushing the up to 4 leftover pieces onto `out`.
fn subtract(r: Rect, cut: Rect, out: &mut Vec<Rect>) {
    let left = r.left.max(cut.left);
    let top = r.top.max(cut.top);
    let right = r.right.min(cut.right);
    let bottom = r.bottom.min(cut.bottom);
    if left >= right || top >= bottom {
        out.push(r);
        return;
    }
    let pieces = [
        Rect::new(r.left, r.top, r.right, top),
        Rect::new(r.left, bottom, r.right, r.bottom),
        Rect::new(r.left, top, left, bottom),
        Rect::new(right, top, r.right, bottom),
    ];
    out.extend(pieces.into_iter().filter(|p| !p.is_empty()));
}

/// True when ordinary windows leave no pixel of `target` visible.
pub fn is_covered(target: Rect, windows: &[WindowInfo]) -> bool {
    if windows.is_empty() {
        return false;
    }
    let mut remaining = vec![target];
    for w in windows.iter().filter(|w| is_ordinary(w)) {
        let mut next = Vec::with_capacity(remaining.len());
        for r in remaining {
            subtract(r, w.rect, &mut next);
        }
        remaining = next;
        if remaining.is_empty() {
            return true;
        }
    }
    remaining.is_empty()
}

/// Covered state for each work area; `all` needs at least one monitor.
pub fn coverage(work_areas: &[Rect], windows: &[WindowInfo]) -> Coverage {
    let per_monitor: Vec<bool> = work_areas.iter().map(|&a| is_covered(a, windows)).collect();
    let all = !per_monitor.is_empty() && per_monitor.iter().all(|&c| c);
    Coverage { per_monitor, all }
}

/// True when the foreground window fills the whole monitor. Tool windows
/// count, because some games use them; shell and maximized windows never do.
pub fn is_fullscreen(fg: &WindowInfo, monitor: Rect) -> bool {
    fg.visible
        && !fg.iconic
        && !fg.maximized
        && !fg.cloaked
        && !fg.shell
        && fg.rect.left <= monitor.left
        && fg.rect.top <= monitor.top
        && fg.rect.right >= monitor.right
        && fg.rect.bottom >= monitor.bottom
}

/// `QUNS_BUSY` (2), `QUNS_RUNNING_D3D_FULL_SCREEN` (3) and
/// `QUNS_PRESENTATION_MODE` (4) from `SHQueryUserNotificationState`.
pub fn notification_state_is_fullscreen(state: i32) -> bool {
    matches!(state, 2..=4)
}

/// How long window events are gathered into one re-evaluation. Short enough that auto-pause
/// still reacts within about 100 ms.
pub const REEVALUATE_DELAY_MS: u32 = 50;

/// At most one pending re-evaluation: the first event of a burst arms its timer, later events
/// join it until the re-evaluation starts and calls `clear`. Not reset by later events, so a
/// steady stream (a window being dragged) still re-evaluates every `REEVALUATE_DELAY_MS`.
#[derive(Default)]
pub struct Pending(AtomicBool);

impl Pending {
    pub const fn new() -> Pending {
        Pending(AtomicBool::new(false))
    }

    /// True for the event that has to arm the timer.
    pub fn request(&self) -> bool {
        !self.0.swap(true, Ordering::SeqCst)
    }

    pub fn clear(&self) {
        self.0.store(false, Ordering::SeqCst);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_burst_arms_one_reevaluation() {
        let p = Pending::new();
        assert!(p.request());
        assert!(!p.request());
        assert!(!p.request());
    }

    #[test]
    fn events_after_the_reevaluation_starts_arm_again() {
        let p = Pending::new();
        assert!(p.request());
        p.clear();
        assert!(p.request());
        assert!(!p.request());
    }
    // Owner's layout: primary 1920x1080 with a 48-px taskbar, laptop panel to the left.
    const MON: Rect = Rect::new(0, 0, 1920, 1080);
    const WORK: Rect = Rect::new(0, 0, 1920, 1032);
    fn win(r: Rect) -> WindowInfo {
        WindowInfo { rect: r, visible: true, ..WindowInfo::default() }
    }
    #[test]
    fn maximized_window_covers_the_work_area() {
        assert!(is_covered(WORK, &[win(WORK)]));
    }
    #[test]
    fn two_snapped_halves_cover() {
        assert!(is_covered(WORK, &[win(Rect::new(0, 0, 960, 1032)), win(Rect::new(960, 0, 1920, 1032))]));
    }
    #[test]
    fn a_one_pixel_gap_is_not_covered() {
        assert!(!is_covered(WORK, &[win(Rect::new(0, 0, 1919, 1032))]));
    }
    #[test]
    fn minimized_and_cloaked_windows_do_not_cover() {
        assert!(!is_covered(WORK, &[WindowInfo { iconic: true, ..win(WORK) }]));
        assert!(!is_covered(WORK, &[WindowInfo { cloaked: true, ..win(WORK) }]));
    }
    #[test]
    fn tool_and_shell_windows_do_not_cover() {
        assert!(!is_covered(WORK, &[WindowInfo { tool_window: true, ..win(MON) }]));
        assert!(!is_covered(WORK, &[WindowInfo { shell: true, ..win(MON) }]));
        assert!(!is_covered(WORK, &[WindowInfo { has_owner: true, ..win(MON) }]));
    }
    #[test]
    fn window_on_the_other_monitor_does_not_cover_primary() {
        assert!(!is_covered(WORK, &[win(Rect::new(-2880, 0, 0, 1800))]));
    }
    #[test]
    fn window_spanning_both_monitors_covers_primary() {
        assert!(is_covered(WORK, &[win(Rect::new(-2880, 0, 1920, 1800))]));
    }
    #[test]
    fn no_windows_means_not_covered() {
        assert!(!is_covered(WORK, &[]));
    }
    const PANEL_WORK: Rect = Rect::new(-2880, 0, 0, 1752);
    #[test]
    fn covering_one_monitor_leaves_the_other_playing() {
        let c = coverage(&[PANEL_WORK, WORK], &[win(WORK)]);
        assert_eq!(c, Coverage { per_monitor: vec![false, true], all: false });
    }
    #[test]
    fn covering_every_monitor_is_all_covered() {
        let c = coverage(&[PANEL_WORK, WORK], &[win(WORK), win(PANEL_WORK)]);
        assert_eq!(c, Coverage { per_monitor: vec![true, true], all: true });
    }
    #[test]
    fn one_window_spanning_both_monitors_covers_both() {
        let c = coverage(&[PANEL_WORK, WORK], &[win(Rect::new(-2880, 0, 1920, 1800))]);
        assert!(c.all);
    }
    #[test]
    fn no_monitors_is_never_all_covered() {
        assert_eq!(coverage(&[], &[win(WORK)]), Coverage { per_monitor: vec![], all: false });
    }
    #[test]
    fn borderless_fullscreen_is_fullscreen() {
        assert!(is_fullscreen(&win(MON), MON));
    }
    #[test]
    fn oversized_exclusive_window_is_fullscreen() {
        assert!(is_fullscreen(&win(Rect::new(-8, -8, 1928, 1088)), MON));
    }
    #[test]
    fn maximized_is_not_fullscreen() {
        assert!(!is_fullscreen(&win(WORK), MON));
    }
    #[test]
    fn maximized_with_auto_hidden_taskbar_is_not_fullscreen() {
        assert!(!is_fullscreen(&WindowInfo { maximized: true, ..win(MON) }, MON));
        assert!(!is_fullscreen(&WindowInfo { maximized: true, ..win(Rect::new(-8, -8, 1928, 1088)) }, MON));
        assert!(is_covered(MON, &[WindowInfo { maximized: true, ..win(MON) }]));
    }
    #[test]
    fn desktop_click_is_not_fullscreen() {
        assert!(!is_fullscreen(&WindowInfo { shell: true, ..win(MON) }, MON));
    }
    #[test]
    fn minimized_fullscreen_window_is_not_fullscreen() {
        assert!(!is_fullscreen(&WindowInfo { iconic: true, ..win(MON) }, MON));
    }
    #[test]
    fn notification_states() {
        // BUSY, RUNNING_D3D_FULL_SCREEN, PRESENTATION_MODE
        for s in [2, 3, 4] {
            assert!(notification_state_is_fullscreen(s));
        }
        for s in [1, 5, 6, 7] {
            assert!(!notification_state_is_fullscreen(s));
        }
    }
}