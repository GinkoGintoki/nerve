//! The window's own frame. There's no system title bar: the top of every
//! screen moves the window and has its buttons.

use gpui::prelude::FluentBuilder;
use gpui::{
    Decorations, Div, InteractiveElement, IntoElement, ParentElement, Stateful,
    StatefulInteractiveElement, Styled, Window, WindowControlArea, div, px,
};

use super::art::icon;
use super::palette;

/// The left edge of a screen's top row: on a Mac, the window's three buttons
/// are drawn there by the system.
pub const LEFT_OF_TOP_ROW: f32 = if cfg!(target_os = "macos") { 70. } else { 0. };

/// Whether the app has to draw the window's buttons. macOS draws them, and
/// so do most Linux desktops.
pub fn has_buttons(window: &Window) -> bool {
    if window.is_fullscreen() {
        return false;
    }
    cfg!(target_os = "windows")
        || cfg!(target_os = "linux")
            && matches!(window.window_decorations(), Decorations::Client { .. })
}

/// How far the button that closes the window reaches beyond what can be seen
/// of it: as far as it is from the window's corner on any screen. People throw
/// the mouse in there without looking, when the window fills the screen.
const REACH: f32 = 12.;

/// Minimize, maximize, close. They belong to the window: never on a panel
/// that looks as if it could be closed by itself.
pub fn buttons(window: &Window) -> Option<impl IntoElement + use<>> {
    if !has_buttons(window) {
        return None;
    }
    let button = |id: &'static str, picture, size, area| {
        let closes = area == WindowControlArea::Close;
        div()
            .id(id)
            .relative()
            .flex_none()
            .size(px(44.))
            .rounded(px(12.))
            .flex()
            .items_center()
            .justify_center()
            .text_color(palette::text())
            .hover(move |d| {
                if closes {
                    d.bg(palette::leave()).text_color(gpui::white())
                } else {
                    d.bg(palette::disc())
                }
            })
            // Windows handles these itself, including its "snap" menu over
            // the maximize button.
            .window_control_area(area)
            .on_click(move |_, window, cx| {
                if cfg!(target_os = "windows") {
                    return;
                }
                cx.stop_propagation();
                match area {
                    WindowControlArea::Min => window.minimize_window(),
                    WindowControlArea::Max => window.zoom_window(),
                    _ => window.remove_window(),
                }
            })
            .child(icon(picture, size))
            .when(closes, |d| {
                d.child(
                    div()
                        .absolute()
                        .left_0()
                        .bottom_0()
                        .top(px(-REACH))
                        .right(px(-REACH))
                        .window_control_area(area),
                )
            })
    };
    let middle = if window.is_maximized() {
        "restore"
    } else {
        "maximize"
    };
    Some(
        div()
            .debug_selector(|| "window-buttons".into())
            .flex_none()
            // Whatever they lie on must not move the window here.
            .occlude()
            .flex()
            .child(button("minimize", "minimize", 15., WindowControlArea::Min))
            .child(button("maximize", middle, 14., WindowControlArea::Max))
            .child(button("close", "close", 16., WindowControlArea::Close)),
    )
}

/// A part of a screen that moves the window, like a title bar. It hides what
/// it lies on from the mouse: if that takes the keyboard when clicked, GPUI
/// tells Windows that the press was for the app, and the window stays put.
pub fn moves_window(name: &'static str) -> Stateful<Div> {
    div()
        .id(name)
        .debug_selector(|| name.into())
        .occlude()
        .window_control_area(WindowControlArea::Drag)
        .on_mouse_move(|event, window, cx| {
            // On Windows, the line above is all it takes.
            let dragged = event.dragging() && !cx.has_active_drag();
            if !cfg!(target_os = "windows") && dragged {
                window.start_window_move();
            }
        })
        .on_click(|event, window, _| {
            if event.click_count() == 2 {
                if cfg!(target_os = "macos") {
                    window.titlebar_double_click();
                } else if cfg!(target_os = "linux") {
                    window.zoom_window();
                }
            }
        })
}

/// Whether the system hears of a press there. If the app keeps it to itself,
/// Windows doesn't start moving the window.
#[cfg(test)]
pub fn moves_when_pressed(at: gpui::Point<gpui::Pixels>, cx: &mut gpui::VisualTestContext) -> bool {
    let (left, no_keys) = (gpui::MouseButton::Left, gpui::Modifiers::default());
    cx.simulate_mouse_down(at, left, no_keys);
    let kept = cx.update(|window, _| window.default_prevented());
    cx.simulate_mouse_up(at, left, no_keys);
    !kept
}

/// What the window looks like to the system.
pub fn options() -> gpui::TitlebarOptions {
    gpui::TitlebarOptions {
        title: Some("Nerve".into()),
        appears_transparent: !cfg!(target_os = "linux"),
        traffic_light_position: Some(gpui::point(px(18.), px(22.))),
    }
}
