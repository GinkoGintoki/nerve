//! Small pieces that several screens are made of.

use gpui::prelude::FluentBuilder;
use gpui::{
    BoxShadow, Div, FontWeight, InteractiveElement, ParentElement, SharedString, Stateful,
    StatefulInteractiveElement, Styled, Window, div, point, px,
};
use gpui_component::tooltip::Tooltip;

use super::art::{FONT, icon};
use super::palette;

/// How a round button looks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Look {
    /// Part of the page: no background until you point at it.
    Plain,
    /// Over a picture.
    Dark,
    /// Over a picture and switched on, or what it belongs to is switched off.
    Light,
    /// Something of yours is running.
    Accent,
    Leave,
}

/// A round button with a picture and a short explanation (or none: "").
pub fn round_button(
    name: &'static str,
    picture: &'static str,
    tip: impl Into<SharedString>,
    look: Look,
    size: f32,
) -> Stateful<Div> {
    let (back, front, over) = match look {
        Look::Plain => (gpui::transparent_black(), palette::soft(), palette::field()),
        Look::Dark => (palette::disc(), gpui::white(), palette::night()),
        Look::Light => (gpui::white(), palette::live_text(), palette::text()),
        Look::Accent => (
            palette::accent(),
            palette::on_accent(),
            palette::accent_over(),
        ),
        Look::Leave => (palette::leave(), gpui::white(), palette::leave_over()),
    };
    div()
        .id(name)
        .debug_selector(|| name.into())
        .flex_none()
        .size(px(size))
        .rounded_full()
        .flex()
        .items_center()
        .justify_center()
        .bg(back)
        .text_color(front)
        .cursor_pointer()
        .hover(move |d| d.bg(over))
        .map(|d| match tip.into() {
            // What it says would lie over what the button opened.
            tip if tip.is_empty() => d,
            tip => tip_on(d, tip),
        })
        .child(icon(picture, (size * 0.42).round()))
}

/// `text`, with "…" at the end if it's wider than `width`. GPUI's `truncate`
/// does that only where something else decides how wide the element is, not
/// the text itself.
pub fn shortened(
    text: &str,
    width: f32,
    size: f32,
    weight: FontWeight,
    window: &Window,
) -> SharedString {
    let mut font = gpui::font(FONT);
    font.weight = weight;
    let mut line = window.text_system().line_wrapper(font, px(size));
    line.truncate_line(text.to_owned().into(), px(width), "…", &mut Vec::new())
}

pub fn tip_on(element: Stateful<Div>, tip: impl Into<SharedString>) -> Stateful<Div> {
    let tip = tip.into();
    element.tooltip(move |window, cx| {
        let tip = tip.clone();
        // Long ones (everyone in a channel) wrap.
        Tooltip::element(move |_, _| div().max_w(px(280.)).py(px(3.)).child(tip.clone()))
            .build(window, cx)
    })
}

/// A button that says what it does. Colors come from the caller.
pub fn text_button(name: impl Into<SharedString>, label: impl Into<SharedString>) -> Stateful<Div> {
    let name = name.into();
    div()
        .id(name.clone())
        .debug_selector(move || name.to_string())
        .flex_none()
        .h(px(38.))
        .px(px(16.))
        .rounded_full()
        .flex()
        .items_center()
        .justify_center()
        .text_size(px(14.))
        .font_weight(FontWeight::EXTRA_BOLD)
        .whitespace_nowrap()
        .cursor_pointer()
        .child(label.into())
}

/// White on a picture: for what ends something.
pub fn white(button: Stateful<Div>) -> Stateful<Div> {
    button
        .bg(gpui::white())
        .text_color(palette::on_accent())
        .hover(|d| d.bg(palette::text()))
}

pub fn accent(button: Stateful<Div>) -> Stateful<Div> {
    button
        .bg(palette::accent())
        .text_color(palette::on_accent())
        .hover(|d| d.bg(palette::accent_over()))
}

/// A dark strip over a picture that says what is going on, with buttons.
pub fn strip() -> Div {
    div()
        .h(px(46.))
        .pl(px(18.))
        .pr(px(4.))
        .rounded_full()
        .bg(palette::disc())
        .text_color(gpui::white())
        .text_size(px(14.))
        .font_weight(FontWeight::BOLD)
        .flex()
        .items_center()
        .gap(px(8.))
}

/// What floats over the page: panels and small menus.
pub fn floating() -> Div {
    div()
        .occlude()
        .rounded(px(22.))
        .bg(palette::card())
        .border_1()
        .border_color(palette::border())
        .text_color(palette::text())
        .shadow(vec![BoxShadow {
            color: gpui::black().opacity(0.5),
            offset: point(px(0.), px(20.)),
            blur_radius: px(48.),
            spread_radius: px(0.),
        }])
}

pub fn small_heading(text: impl Into<SharedString>) -> Div {
    div()
        .text_size(px(13.))
        .font_weight(FontWeight::BOLD)
        .text_color(palette::muted())
        .child(text.into())
}

/// One of two or more choices next to each other, in a [`choices`] box.
pub fn choice(name: &'static str, label: &'static str, chosen: bool) -> Stateful<Div> {
    div()
        .id(name)
        .debug_selector(|| name.into())
        .flex_1()
        .h(px(40.))
        .rounded(px(12.))
        .flex()
        .items_center()
        .justify_center()
        .font_weight(FontWeight::BOLD)
        .cursor_pointer()
        .map(|d| {
            if chosen {
                d.bg(palette::chosen()).text_color(gpui::white())
            } else {
                d.text_color(palette::soft())
                    .hover(|d| d.text_color(gpui::white()))
            }
        })
        .child(label)
}

pub fn choices() -> Div {
    div()
        .p(px(4.))
        .rounded(px(16.))
        .bg(palette::sidebar())
        .flex()
        .gap(px(4.))
}

/// Something to switch on and off; the whole line can be clicked.
pub fn switch_row(
    name: &'static str,
    label: &'static str,
    hint: Option<Div>,
    on: bool,
) -> Stateful<Div> {
    let back = if on {
        palette::accent()
    } else {
        palette::chosen()
    };
    div()
        .id(name)
        .debug_selector(|| name.into())
        .min_h(px(44.))
        .flex()
        .items_center()
        .gap(px(14.))
        .cursor_pointer()
        .child(
            div()
                .flex_1()
                .min_w_0()
                .font_weight(FontWeight::SEMIBOLD)
                .child(label)
                .children(hint),
        )
        .child(
            div()
                .flex_none()
                .w(px(44.))
                .h(px(26.))
                .p(px(3.))
                .rounded_full()
                .bg(back)
                .flex()
                .when(on, |d| d.justify_end())
                .child(div().size(px(20.)).rounded_full().bg(gpui::white())),
        )
}

/// A less important remark.
pub fn remark(text: impl Into<SharedString>) -> Div {
    div()
        .text_size(px(13.))
        .line_height(px(18.))
        .text_color(palette::muted())
        .whitespace_normal()
        .child(text.into())
}
