//! Small presentational widgets shared by the native shell.
//!
//! These helpers are deliberately stateless: they take data and return an
//! element. Interaction is injected by the caller through `on_click`, which
//! keeps `app.rs` focused on state transitions.

use std::f32::consts::{FRAC_PI_2, TAU};

use gpui_kit::base::{h_flex, v_flex};
use gpui_kit::prelude::*;
use gpui_kit::*;

use crate::theme::*;

/// Single slice rendered in a [`pie_chart`] / [`pie_chart_with_legend`].
#[derive(Clone, Debug, PartialEq)]
pub struct PieSlice {
    /// Short Japanese legend label (e.g. `"アプリ"`, `"空き"`).
    pub label: SharedString,
    /// Human-readable formatted value shown beside the legend label.
    pub value_text: SharedString,
    /// Non-negative numeric weight used to compute the angular sweep.
    pub value: f32,
    /// Hex RGB colour used to fill this slice and its legend dot.
    pub color: u32,
}

/// Computes `(start_rad, end_rad)` sweeps starting at 12 o'clock (`-PI / 2`)
/// clockwise for each positive finite slice value.
pub fn compute_pie_angles(values: &[f32]) -> Vec<Option<(f32, f32)>> {
    let sanitized: Vec<f32> = values
        .iter()
        .map(|&v| if v.is_finite() && v > 0.0 { v } else { 0.0 })
        .collect();
    let total: f32 = sanitized.iter().sum();
    if total <= 0.0 {
        return vec![None; values.len()];
    }
    let mut cursor = -FRAC_PI_2;
    sanitized
        .into_iter()
        .map(|v| {
            if v <= 0.0 {
                None
            } else {
                let sweep = (v / total) * TAU;
                let start = cursor;
                let end = cursor + sweep;
                cursor = end;
                Some((start, end))
            }
        })
        .collect()
}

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

/// Paints a donut-style pie chart in a single GPUI `canvas` element with a
/// centred summary label.
pub fn pie_chart(
    slices: &[PieSlice],
    diameter: f32,
    center_label: impl Into<SharedString>,
    center_color: u32,
) -> Div {
    let values: Vec<f32> = slices.iter().map(|s| s.value).collect();
    let angles = compute_pie_angles(&values);
    let paint_slices: Vec<(f32, f32, u32)> = angles
        .into_iter()
        .zip(slices.iter())
        .filter_map(|(ang, slice)| ang.map(|(s, e)| (s, e, slice.color)))
        .collect();
    let empty_color = palette().surface;
    let hole_color = palette().mantle;
    let label_color = on_fill_text_color(center_color, hole_color);

    div()
        .relative()
        .flex_shrink_0()
        .w(px(diameter))
        .h(px(diameter))
        .child(
            canvas(
                |_bounds, _window, _cx| (),
                move |bounds, _prepaint, window, _cx| {
                    let w = f32::from(bounds.size.width);
                    let h = f32::from(bounds.size.height);
                    let radius = (w.min(h) * 0.5).max(1.0);
                    let cx = f32::from(bounds.origin.x) + w * 0.5;
                    let cy = f32::from(bounds.origin.y) + h * 0.5;

                    if paint_slices.is_empty() {
                        paint_circle(window, cx, cy, radius, empty_color);
                    } else {
                        for &(start, end, color) in &paint_slices {
                            paint_wedge(window, cx, cy, radius, start, end, color);
                        }
                    }
                    paint_circle(window, cx, cy, radius * 0.58, hole_color);
                },
            )
            .size_full(),
        )
        .child(
            div()
                .absolute()
                .inset_0()
                .flex()
                .items_center()
                .justify_center()
                .text_xs()
                .font_weight(FontWeight::BOLD)
                .text_color(rgb(label_color))
                .child(center_label.into()),
        )
}

/// Renders a [`pie_chart`] beside a compact vertical legend.
pub fn pie_chart_with_legend(
    slices: &[PieSlice],
    diameter: f32,
    center_label: impl Into<SharedString>,
    center_color: u32,
) -> Div {
    let legend_rows: Vec<Div> = slices
        .iter()
        .map(|slice| {
            h_flex()
                .min_w_0()
                .items_center()
                .justify_between()
                .gap_2()
                .text_xs()
                .child(
                    h_flex()
                        .min_w_0()
                        .items_center()
                        .gap_1()
                        .child(
                            div()
                                .w(px(8.0))
                                .h(px(8.0))
                                .flex_shrink_0()
                                .rounded_full()
                                .bg(rgb(slice.color)),
                        )
                        .child(
                            div()
                                .min_w_0()
                                .truncate()
                                .text_color(rgb(on_fill_text_color(
                                    palette().subtext,
                                    palette().mantle,
                                )))
                                .child(slice.label.clone()),
                        ),
                )
                .child(
                    div()
                        .flex_shrink_0()
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(rgb(on_fill_text_color(palette().text, palette().mantle)))
                        .child(slice.value_text.clone()),
                )
        })
        .collect();

    h_flex()
        .w_full()
        .min_w_0()
        .items_center()
        .gap_3()
        .child(pie_chart(slices, diameter, center_label, center_color))
        .child(v_flex().flex_1().min_w_0().gap_1().children(legend_rows))
}

fn paint_circle(window: &mut Window, cx: f32, cy: f32, radius: f32, color: u32) {
    const STEPS: usize = 48;
    let mut builder = PathBuilder::fill();
    for step in 0..STEPS {
        let theta = -FRAC_PI_2 + (step as f32 / STEPS as f32) * TAU;
        let pt = point(px(cx + radius * theta.cos()), px(cy + radius * theta.sin()));
        if step == 0 {
            builder.move_to(pt);
        } else {
            builder.line_to(pt);
        }
    }
    builder.close();
    if let Ok(path) = builder.build() {
        window.paint_path(path, rgb(color));
    }
}

fn paint_wedge(
    window: &mut Window,
    cx: f32,
    cy: f32,
    radius: f32,
    start_rad: f32,
    end_rad: f32,
    color: u32,
) {
    let sweep = (end_rad - start_rad).clamp(0.0, TAU);
    if sweep <= 0.0001 {
        return;
    }
    if sweep >= TAU - 0.001 {
        paint_circle(window, cx, cy, radius, color);
        return;
    }
    let steps = ((sweep / TAU) * 64.0).ceil().clamp(4.0, 64.0) as usize;
    let mut builder = PathBuilder::fill();
    builder.move_to(point(px(cx), px(cy)));
    for step in 0..=steps {
        let theta = start_rad + (step as f32 / steps as f32) * sweep;
        builder.line_to(point(
            px(cx + radius * theta.cos()),
            px(cy + radius * theta.sin()),
        ));
    }
    builder.close();
    if let Ok(path) = builder.build() {
        window.paint_path(path, rgb(color));
    }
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

#[cfg(test)]
mod tests {
    use super::*;

    #[::core::prelude::v1::test]
    fn compute_pie_angles_partitions_full_circle_and_skips_non_positive() {
        let angles = compute_pie_angles(&[25.0, 0.0, -5.0, 75.0]);
        assert_eq!(angles.len(), 4);
        let (s0, e0) = angles[0].expect("first slice");
        assert!(angles[1].is_none());
        assert!(angles[2].is_none());
        let (s3, e3) = angles[3].expect("fourth slice");
        assert!((s0 - (-FRAC_PI_2)).abs() < 1e-4);
        assert!(((e0 - s0) - TAU * 0.25).abs() < 1e-4);
        assert!((s3 - e0).abs() < 1e-4);
        assert!(((e3 - s3) - TAU * 0.75).abs() < 1e-4);
    }

    #[::core::prelude::v1::test]
    fn compute_pie_angles_handles_all_zero_and_nan() {
        let angles = compute_pie_angles(&[0.0, f32::NAN, -1.0]);
        assert_eq!(angles, vec![None, None, None]);
    }
}
