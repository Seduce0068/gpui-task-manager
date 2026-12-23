// SPDX-License-Identifier: AGPL-3.0-or-later
use crate::cdp::Cdp;
use crate::checks::json_string;
use serde_json::Value;

pub const CANVAS_SELECTOR: &str = "canvas";
pub const FILTER_SELECTOR: &str = "textarea";
pub const VIEWPORT_EXPR: &str = "({ width: window.innerWidth, height: window.innerHeight })";

pub const PROOF_EXPR_WEB: &str = r#"(() => {
  const canvas = document.querySelector('canvas');
  return {
    title: document.title,
    proof: document.body ? document.body.getAttribute('data-gpui-proof') : null,
    canvas: canvas ? {
      width: canvas.width,
      height: canvas.height,
      clientWidth: canvas.clientWidth,
      clientHeight: canvas.clientHeight,
    } : null,
    bodyChildren: document.body ? document.body.children.length : 0,
  };
})()"#;

pub const ENV_PROBE: &str = r#"(() => {
  const canvas = document.querySelector('canvas');
  const probe = document.createElement('canvas');
  const webgl2 = !!probe.getContext('webgl2');
  return {
    userAgent: navigator.userAgent,
    webgpu: !!navigator.gpu,
    webgl2,
    canvas: canvas ? {
      width: canvas.width,
      height: canvas.height,
      clientWidth: canvas.clientWidth,
      clientHeight: canvas.clientHeight,
      connected: canvas.isConnected,
    } : null,
    title: document.title,
    proof: document.body ? document.body.getAttribute('data-gpui-proof') : null,
    bodyChildren: document.body ? document.body.children.length : 0,
  };
})()"#;

pub const PROOF_EXPR_IME: &str = r#"(() => {
  const canvas = document.querySelector('canvas');
  const textarea = document.querySelector('textarea');
  return {
    title: document.title,
    proof: document.body ? document.body.getAttribute('data-gpui-proof') : null,
    activeElement: document.activeElement ? document.activeElement.tagName : null,
    textarea: textarea ? {
      value: textarea.value,
      focused: document.activeElement === textarea,
      readOnly: textarea.readOnly,
      style: {
        position: textarea.style.position,
        width: textarea.style.width,
        height: textarea.style.height,
        opacity: textarea.style.opacity,
      },
    } : null,
    canvas: canvas ? {
      width: canvas.width,
      height: canvas.height,
      clientWidth: canvas.clientWidth,
      clientHeight: canvas.clientHeight,
    } : null,
    bodyChildren: document.body ? document.body.children.length : 0,
  };
})()"#;

pub fn rect_expr(selector: &str) -> String {
    format!(
        r#"(() => {{
  const el = document.querySelector({});
  if (!el) return null;
  const r = el.getBoundingClientRect();
  return {{
    x: r.x, y: r.y, width: r.width, height: r.height,
    left: r.left, top: r.top, right: r.right, bottom: r.bottom,
  }};
}})()"#,
        json_string(selector)
    )
}

fn field_f64(rect: &Value, key: &str) -> Result<f64, String> {
    let value = rect
        .get(key)
        .ok_or_else(|| format!("DOM rect missing field: {key}"))?;
    if let Some(number) = value.as_f64() {
        return Ok(number);
    }
    if let Some(text) = value.as_str() {
        return text
            .parse::<f64>()
            .map_err(|_| format!("DOM rect field {key} is not numeric"));
    }
    Err(format!("DOM rect field {key} is not numeric"))
}

pub fn center_from_rect(rect: Option<&Value>) -> Result<Option<(f64, f64)>, String> {
    let Some(rect) = rect else {
        return Ok(None);
    };
    if rect.is_null() {
        return Ok(None);
    }
    if let Some(object) = rect.as_object() {
        if object.is_empty() {
            return Ok(None);
        }
    }
    let left = field_f64(rect, "left")?;
    let top = field_f64(rect, "top")?;
    let width = field_f64(rect, "width")?;
    let height = field_f64(rect, "height")?;
    Ok(Some((left + width / 2.0, top + height / 2.0)))
}

pub fn relative_point(rect: &Value, fx: f64, fy: f64) -> Result<(f64, f64), String> {
    let left = field_f64(rect, "left")?;
    let top = field_f64(rect, "top")?;
    let width = field_f64(rect, "width")?;
    let height = field_f64(rect, "height")?;
    Ok((left + width * fx, top + height * fy))
}

pub fn element_rect(cdp: &mut Cdp, selector: &str) -> Result<Value, String> {
    let rect = cdp.evaluate(&rect_expr(selector))?;
    if rect.is_object() {
        Ok(rect)
    } else {
        Err(format!("DOM 要素が見つかりません: {selector}"))
    }
}

pub fn element_center(cdp: &mut Cdp, selector: &str) -> Result<(f64, f64), String> {
    let rect = element_rect(cdp, selector)?;
    center_from_rect(Some(&rect))?
        .ok_or_else(|| format!("DOM 要素の座標が取得できません: {selector}"))
}

pub fn viewport_size(cdp: &mut Cdp) -> Result<(f64, f64), String> {
    let viewport = cdp.evaluate(VIEWPORT_EXPR)?;
    if !viewport.is_object() {
        return Err("viewport サイズが取得できません".to_string());
    }
    let width = viewport
        .get("width")
        .and_then(Value::as_f64)
        .ok_or_else(|| "viewport サイズが取得できません".to_string())?;
    let height = viewport
        .get("height")
        .and_then(Value::as_f64)
        .ok_or_else(|| "viewport サイズが取得できません".to_string())?;
    Ok((width, height))
}

pub fn rect_f64(rect: &Value, key: &str) -> Result<f64, String> {
    field_f64(rect, key)
}
