use super::{
    compute_clamped_window_size, maximized_geometry_needs_repair, saved_position_plausible,
    window_rect_visible_on_any_monitor,
};

#[test]
fn repairs_large_maximized_geometry_mismatch() {
    assert!(maximized_geometry_needs_repair(604, 1384, 1080, 1501));
    assert!(maximized_geometry_needs_repair(1920, 1000, 3840, 2160));
}

#[test]
fn accepts_taskbar_sized_maximized_work_area() {
    assert!(!maximized_geometry_needs_repair(1920, 1040, 1920, 1080));
    assert!(!maximized_geometry_needs_repair(2560, 1400, 2560, 1440));
}

#[test]
fn on_screen_position_is_visible() {
    let monitors = [(0.0, 0.0, 1920.0, 1080.0)];
    assert!(window_rect_visible_on_any_monitor((100.0, 100.0, 1280.0, 720.0), &monitors));
}

#[test]
fn windows_minimized_sentinel_is_invisible() {
    // Windows reports (-32000,-32000) for a minimized HWND.
    let monitors = [(0.0, 0.0, 1920.0, 1080.0)];
    assert!(!window_rect_visible_on_any_monitor((-32000.0, -32000.0, 1280.0, 720.0), &monitors));
}

#[test]
fn off_screen_position_is_invisible() {
    let monitors = [(0.0, 0.0, 1920.0, 1080.0)];
    assert!(!window_rect_visible_on_any_monitor((5000.0, 5000.0, 1280.0, 720.0), &monitors));
}

#[test]
fn secondary_left_monitor_is_visible() {
    // Negative monitor origins are legitimate dual-monitor layouts.
    let monitors = [
        (-1920.0, 0.0, 1920.0, 1080.0),
        (0.0, 0.0, 1920.0, 1080.0),
    ];
    assert!(window_rect_visible_on_any_monitor((-1900.0, 100.0, 1280.0, 720.0), &monitors));
}

#[test]
fn sliver_smaller_than_threshold_is_invisible() {
    // Only 30 physical px of the window's left edge straddle the screen —
    // not enough to grab, so treat it as off-screen.
    let monitors = [(0.0, 0.0, 1920.0, 1080.0)];
    assert!(!window_rect_visible_on_any_monitor((-1250.0, 100.0, 1280.0, 720.0), &monitors));
}

#[test]
fn no_monitors_is_invisible() {
    // Callers treat an empty monitor list as "cannot verify" and keep the
    // saved position; the pure predicate itself reports invisibility.
    assert!(!window_rect_visible_on_any_monitor((0.0, 0.0, 1280.0, 720.0), &[]));
}

#[test]
fn real_saved_position_is_plausible() {
    assert!(saved_position_plausible(58.666668, 47.333332));
    assert!(saved_position_plausible(-1900.0, 100.0));
    assert!(saved_position_plausible(0.0, 0.0));
}

#[test]
fn minimized_sentinel_is_not_plausible() {
    // Windows reports (-32000,-32000) for a minimized HWND.
    assert!(!saved_position_plausible(-32000.0, -32000.0));
    assert!(!saved_position_plausible(-32000.0, 100.0));
}

#[test]
fn absurd_saved_position_is_not_plausible() {
    assert!(!saved_position_plausible(1.0e7, 0.0));
    assert!(!saved_position_plausible(f32::NAN, 0.0));
    assert!(!saved_position_plausible(f32::INFINITY, 0.0));
}

#[test]
fn clamps_saved_window_size_to_hidpi_monitor_bounds() {
    // 2560x1440 at 1.5x fractional scaling → ~1706.67x960 logical px
    let mon = Some((2560.0 / 1.5, 1440.0 / 1.5));
    assert_eq!(
        compute_clamped_window_size(1180.0, 760.0, mon),
        (1180.0, 760.0)
    );
    let (cw, ch) = compute_clamped_window_size(1900.0, 1050.0, mon);
    assert!((cw - (2560.0 / 1.5 - 16.0)).abs() < 0.01);
    assert!((ch - (960.0 - 16.0)).abs() < 0.01);
    assert_eq!(
        compute_clamped_window_size(400.0, 240.0, mon),
        (720.0, 420.0)
    );
}

#[test]
fn clamps_saved_window_size_when_wayland_monitor_not_yet_known() {
    assert_eq!(
        compute_clamped_window_size(1200.0, 800.0, None),
        (1200.0, 800.0)
    );
    assert_eq!(
        compute_clamped_window_size(320.0, 200.0, None),
        (720.0, 420.0)
    );
}
