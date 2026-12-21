#[test]
fn real_app_icons_render_without_outer_badge_frame() {
    let processes = include_str!("processes.rs");
    let branch = processes
        .split("if let Some(path) = icon.icon_path")
        .nth(1)
        .expect("real icon branch")
        .split(".into_any_element()")
        .next()
        .expect("real icon branch terminator");
    let outer = branch
        .split(".with_fallback(")
        .next()
        .expect("image element");
    for forbidden in [
        ".rounded_sm()",
        ".bg(rgb(palette().surface))",
        ".border_1()",
        ".border_color(",
    ] {
        assert!(
            !outer.contains(forbidden),
            "real icon container must not draw a badge frame ({forbidden}): {outer}"
        );
    }
    let fallback = branch
        .split(".with_fallback(")
        .nth(1)
        .expect("glyph fallback");
    for required in [
        ".rounded_sm()",
        ".bg(rgb(palette().surface))",
        ".border_1()",
        ".border_color(",
    ] {
        assert!(
            fallback.contains(required),
            "glyph fallback must keep the badge appearance ({required}): {fallback}"
        );
    }
}
