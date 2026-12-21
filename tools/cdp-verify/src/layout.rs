// SPDX-License-Identifier: AGPL-3.0-or-later
use crate::dom::rect_f64;
use serde_json::{json, Map, Value};
use std::collections::BTreeMap;

pub const ROOT_PAD: f64 = 12.0;
pub const GAP: f64 = 12.0;
pub const HEADER_H: f64 = 52.0;
pub const OVERVIEW_H: f64 = 260.0;
pub const TOOLBAR_H: f64 = 36.0;
pub const TABLE_HEADER_H: f64 = 30.0;
pub const ROW_H: f64 = 30.0;
pub const DETAILS_W: f64 = 320.0;
pub const COL_NAME: f64 = 170.0;
pub const COL_CPU: f64 = 68.0;
pub const COL_MEMORY: f64 = 84.0;
pub const COL_PID: f64 = 60.0;
pub const COL_USER: f64 = 96.0;
pub const COL_STATUS: f64 = 74.0;
pub const COL_THREADS: f64 = 64.0;
pub const TABLE_GAP: f64 = 8.0;

pub const MAIN_TOP: f64 = ROOT_PAD + HEADER_H + GAP + OVERVIEW_H + GAP + TOOLBAR_H + GAP;
pub const ROW0_CENTER_Y: f64 = MAIN_TOP + 1.0 + TABLE_HEADER_H + ROW_H / 2.0;
pub const HEADER_Y: f64 = MAIN_TOP + 1.0 + TABLE_HEADER_H / 2.0;
pub const TOOLBAR_TOP: f64 = ROOT_PAD + HEADER_H + GAP + OVERVIEW_H + GAP;
pub const TOOLBAR_CENTER_Y: f64 = ROOT_PAD + HEADER_H + GAP + OVERVIEW_H + GAP + TOOLBAR_H / 2.0;
pub const FILTER_X: f64 = ROOT_PAD;
pub const FILTER_W: f64 = 340.0;
pub const FILTER_H: f64 = 30.0;
pub const THEME_BTN_W: f64 = 56.0;
pub const THEME_BTN_CENTER_Y: f64 = ROOT_PAD + HEADER_H / 2.0;

pub const POC_WHEEL_POINT: (f64, f64) = (0.5, 470.0 / 800.0);
pub const POC_ROW_POINT: (f64, f64) = (400.0 / 1200.0, 396.0 / 800.0);
pub const POC_SEARCH_POINT: (f64, f64) = (0.5, 313.0 / 800.0);
pub const POC_BUTTON_POINT: (f64, f64) = (1080.0 / 1200.0, 622.0 / 800.0);

pub fn theme_button_x(viewport_width: f64) -> f64 {
    viewport_width - ROOT_PAD - THEME_BTN_W / 2.0
}

pub fn column_centers(vw: f64) -> BTreeMap<String, f64> {
    let table_width = vw - 2.0 * ROOT_PAD - DETAILS_W - GAP;
    let content_width = table_width - 2.0 - 24.0;
    let columns = COL_NAME + COL_CPU + COL_MEMORY + COL_PID + COL_USER + COL_STATUS + COL_THREADS;
    let command_width = (content_width - columns - 7.0 * TABLE_GAP).max(0.0);
    let mut x = ROOT_PAD + 1.0 + 12.0;
    let mut centers = BTreeMap::new();
    centers.insert("name".to_string(), x + COL_NAME / 2.0);
    x += COL_NAME + TABLE_GAP + command_width + TABLE_GAP;
    centers.insert("cpu".to_string(), x + COL_CPU / 2.0);
    x += COL_CPU + TABLE_GAP;
    centers.insert("memory".to_string(), x + COL_MEMORY / 2.0);
    x += COL_MEMORY + TABLE_GAP;
    centers.insert("pid".to_string(), x + COL_PID / 2.0);
    x += COL_PID + TABLE_GAP;
    centers.insert("user".to_string(), x + COL_USER / 2.0);
    x += COL_USER + TABLE_GAP;
    centers.insert("status".to_string(), x + COL_STATUS / 2.0);
    x += COL_STATUS + TABLE_GAP;
    centers.insert("threads".to_string(), x + COL_THREADS / 2.0);
    centers
}

pub fn centers_to_value(centers: &BTreeMap<String, f64>) -> Value {
    let mut map = Map::new();
    for (key, value) in centers {
        map.insert(key.clone(), json!(value));
    }
    Value::Object(map)
}

pub fn filter_crop(rect: &Value) -> Result<Value, String> {
    let left = rect_f64(rect, "left")?;
    let top = rect_f64(rect, "top")?;
    let width = rect_f64(rect, "width")?;
    let height = rect_f64(rect, "height")?;
    Ok(json!({
        "x": left - 8.0,
        "y": top - 8.0,
        "width": width + 16.0,
        "height": height + 16.0,
        "scale": 3,
    }))
}
