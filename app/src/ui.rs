//! Small presentational widgets shared by the native shell.
//!
//! These helpers are deliberately stateless: they take data and return an
//! element. Interaction is injected by the caller through `on_click`, which
//! keeps `app.rs` focused on state transitions.

use gpui_kit::base::{h_flex, v_flex};
use gpui_kit::prelude::*;
use gpui_kit::*;

use crate::theme::*;

/// A bordered overview card with a coloured accent bar and a title.
pub fn card(title: impl Into<SharedString>, accent: u32, body: impl IntoElement) -> Div {
    v_flex()
        .gap_2()
        .p_4()
        .rounded_lg()
        .overflow_hidden()
        .bg(rgb(palette().mantle))
        .border_1()
        .border_color(rgb(palette().surface))
        .child(
            h_flex()
                .gap_2()
                .items_center()
                .child(div().w(px(3.0)).h(px(14.0)).rounded_full().bg(rgb(accent)))
                .child(
                    div()
                        .text_xs()
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(rgb(on_fill_text_color(palette().subtext, palette().mantle)))
                        .child(title.into()),
                ),
        )
        .child(body)
}

/// A thin utilisation bar (0..=100).
pub fn metric_bar(percent: f32, color: u32) -> Div {
    let percent = percent.clamp(0.0, 100.0);
    div()
        .w_full()
        .h(px(6.0))
        .rounded_full()
        .overflow_hidden()
        .flex()
        .bg(rgb(palette().surface))
        .child(div().h_full().bg(rgb(color)).flex_grow(percent.max(0.5)))
        .child(div().h_full().flex_grow((100.0 - percent).max(0.5)))
}

/// A compact bar sparkline painted in a single GPUI `canvas` element.
///
/// Drawing all bars via `window.paint_quad` avoids allocating a flex `Div` per
/// sample (up to 120 nodes per sparkline every frame) while keeping the exact
/// bar proportions, spacing, corner radius and colour.
pub fn sparkline(values: &[f32], max: f32, color: u32, height: f32) -> Div {
    let max = max.max(0.001);
    let fractions: Vec<f32> = values
        .iter()
        .map(|&value| (value / max).clamp(0.0, 1.0))
        .collect();
    let paint_color = rgb(color);
    div().w_full().h(px(height)).child(
        canvas(
            |_bounds, _window, _cx| (),
            move |bounds, _prepaint, window, _cx| {
                let count = fractions.len();
                let total_width = f32::from(bounds.size.width);
                let total_height = f32::from(bounds.size.height);
                if count == 0 || total_width <= 0.0 || total_height <= 0.0 {
                    return;
                }
                let gap = if count > 1 && total_width > (count as f32) * 2.0 {
                    1.0_f32
                } else {
                    0.0_f32
                };
                let total_gap = gap * (count.saturating_sub(1) as f32);
                let bar_width = ((total_width - total_gap) / count as f32).max(0.5);
                let origin_x = f32::from(bounds.origin.x);
                let origin_y = f32::from(bounds.origin.y);
                let radius = px(2.0);
                for (index, &fraction) in fractions.iter().enumerate() {
                    let bar_height = (fraction * total_height).max(1.0).min(total_height);
                    let x = origin_x + (index as f32) * (bar_width + gap);
                    let y = origin_y + (total_height - bar_height);
                    let bar_bounds = Bounds {
                        origin: point(px(x), px(y)),
                        size: size(px(bar_width), px(bar_height)),
                    };
                    window.paint_quad(fill(bar_bounds, paint_color).corner_radii(radius));
                }
            },
        )
        .size_full(),
    )
}

/// A small rounded status label.
///
/// `fg` is kept as-is when it already clears WCAG AA on the filled `bg`;
/// otherwise [`on_fill_text_color`] substitutes a readable foreground. This
/// covers caller-supplied `base`-on-accent fills without changing the label,
/// ids or accessibility contract.
pub fn pill(text: impl Into<SharedString>, fg: u32, bg: u32) -> Div {
    div()
        .px_2()
        .py_1()
        .rounded_full()
        .text_xs()
        .bg(rgb(bg))
        .text_color(rgb(on_fill_text_color(fg, bg)))
        .child(text.into())
}

/// A label/value row for the details panel.
pub fn kv(label: impl Into<SharedString>, value: impl Into<SharedString>) -> Div {
    h_flex()
        .min_w_0()
        .justify_between()
        .items_center()
        .gap_2()
        .text_xs()
        .child(
            div()
                .flex_shrink_0()
                .text_color(rgb(on_fill_text_color(palette().muted, palette().mantle)))
                .child(label.into()),
        )
        .child(
            div()
                .min_w_0()
                .text_color(rgb(on_fill_text_color(palette().subtext, palette().mantle)))
                .truncate()
                .child(value.into()),
        )
}

/// A small section heading.
pub fn section_title(title: &'static str) -> Div {
    div()
        .text_xs()
        .font_weight(FontWeight::SEMIBOLD)
        .text_color(rgb(on_fill_text_color(palette().muted, palette().mantle)))
        .child(title)
}

/// A filled action button with hover and disabled states.
///
/// The caller supplies the click handler (usually `cx.listener(...)`), so the
/// widget itself never needs access to application state.
pub fn action_button(
    id: impl Into<ElementId>,
    label: &'static str,
    color: u32,
    enabled: bool,
    on_click: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
) -> Stateful<Div> {
    let base = div()
        .id(id)
        .role(Role::Button)
        .aria_label(label)
        .flex()
        .flex_shrink_0()
        .items_center()
        .justify_center()
        .h(px(30.0))
        .px_3()
        .rounded_md()
        .text_sm()
        .child(label);
    if enabled {
        base.bg(rgb(color))
            .text_color(rgb(on_fill_text_color(palette().base, color)))
            .cursor_pointer()
            .hover(|style| style.opacity(0.88))
            .on_click(on_click)
    } else {
        base.bg(rgb(palette().surface))
            .text_color(rgb(on_fill_text_color(palette().muted, palette().surface)))
    }
}
