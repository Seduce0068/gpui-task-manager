// SPDX-License-Identifier: AGPL-3.0-or-later
use crate::base64;
use crate::ws::WebSocket;
use serde_json::{json, Value};
use std::fs;
use std::path::Path;
use std::thread::sleep;
use std::time::Duration;

pub struct Cdp {
    ws: WebSocket,
    events: Vec<Value>,
    next_id: u64,
}

impl Cdp {
    pub fn connect(ws_url: &str) -> Result<Self, String> {
        let ws = WebSocket::connect(ws_url)?;
        Ok(Self {
            ws,
            events: Vec::new(),
            next_id: 0,
        })
    }

    pub fn events(&self) -> &[Value] {
        &self.events
    }

    pub fn clear_events(&mut self) {
        self.events.clear();
    }

    pub fn close(&mut self) {
        self.ws.send_close();
    }

    pub fn call(&mut self, method: &str, params: Value) -> Result<Value, String> {
        self.next_id += 1;
        let id = self.next_id;
        let request = json!({"id": id, "method": method, "params": params});
        let text = serde_json::to_string(&request)
            .map_err(|error| format!("JSON encode failed: {error}"))?;
        self.ws.send_text(&text)?;
        loop {
            let payload = self.ws.read_message()?;
            let message: Value = serde_json::from_slice(&payload)
                .map_err(|error| format!("JSON decode failed: {error}"))?;
            if message.get("id").and_then(Value::as_u64) == Some(id) {
                if let Some(error) = message.get("error") {
                    return Err(format!("{method} failed: {error}"));
                }
                return Ok(message.get("result").cloned().unwrap_or_else(|| json!({})));
            }
            self.events.push(message);
        }
    }

    pub fn call_no_params(&mut self, method: &str) -> Result<Value, String> {
        self.call(method, json!({}))
    }

    pub fn evaluate(&mut self, expression: &str) -> Result<Value, String> {
        self.evaluate_inner(expression, None)
    }

    pub fn evaluate_with_await(
        &mut self,
        expression: &str,
        await_promise: bool,
    ) -> Result<Value, String> {
        self.evaluate_inner(expression, Some(await_promise))
    }

    fn evaluate_inner(
        &mut self,
        expression: &str,
        await_promise: Option<bool>,
    ) -> Result<Value, String> {
        let mut params = json!({
            "expression": expression,
            "returnByValue": true,
        });
        if let Some(await_promise) = await_promise {
            params["awaitPromise"] = Value::Bool(await_promise);
        }
        let result = self.call("Runtime.evaluate", params)?;
        if let Some(details) = result.get("exceptionDetails") {
            return Ok(json!({"__exception__": details}));
        }
        Ok(result
            .get("result")
            .and_then(|value| value.get("value"))
            .cloned()
            .unwrap_or(Value::Null))
    }

    pub fn drain(&mut self) -> Result<(), String> {
        self.evaluate("1")?;
        sleep(Duration::from_millis(100));
        self.evaluate("1")?;
        Ok(())
    }
}

pub fn screenshot(
    cdp: &mut Cdp,
    path: &Path,
    clip: Option<&Value>,
    print_name_only: bool,
) -> Result<(), String> {
    let mut params = json!({"format": "png"});
    if let Some(clip) = clip {
        let mut clip = clip.clone();
        if let Some(object) = clip.as_object_mut() {
            if !object.contains_key("scale") {
                object.insert("scale".to_string(), json!(1));
            }
        }
        params["clip"] = clip;
    }
    let result = cdp.call("Page.captureScreenshot", params)?;
    let data = result
        .get("data")
        .and_then(Value::as_str)
        .ok_or_else(|| "Page.captureScreenshot returned no data".to_string())?;
    let bytes = base64::decode(data)?;
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent)
                .map_err(|error| format!("failed to create {}: {error}", parent.display()))?;
        }
    }
    fs::write(path, bytes)
        .map_err(|error| format!("failed to write {}: {error}", path.display()))?;
    if print_name_only {
        let name = path
            .file_name()
            .map(|name| name.to_string_lossy().to_string())
            .unwrap_or_else(|| path.display().to_string());
        println!("  screenshot: {name}");
    } else {
        println!("  screenshot: {}", path.display());
    }
    Ok(())
}

fn mouse_event(cdp: &mut Cdp, params: Value) -> Result<(), String> {
    cdp.call("Input.dispatchMouseEvent", params)?;
    Ok(())
}

pub fn click(cdp: &mut Cdp, x: f64, y: f64) -> Result<(), String> {
    mouse_event(
        cdp,
        json!({"type": "mouseMoved", "x": x, "y": y, "button": "none"}),
    )?;
    sleep(Duration::from_millis(50));
    mouse_event(
        cdp,
        json!({
            "type": "mousePressed",
            "x": x,
            "y": y,
            "button": "left",
            "buttons": 1,
            "clickCount": 1,
        }),
    )?;
    sleep(Duration::from_millis(50));
    mouse_event(
        cdp,
        json!({
            "type": "mouseReleased",
            "x": x,
            "y": y,
            "button": "left",
            "buttons": 0,
            "clickCount": 1,
        }),
    )
}

pub fn type_text(cdp: &mut Cdp, text: &str) -> Result<(), String> {
    for character in text.chars() {
        let upper = character.to_uppercase().next().unwrap_or(character);
        let code = upper as u32;
        let key = character.to_string();
        let code_name = format!("Key{upper}");
        cdp.call(
            "Input.dispatchKeyEvent",
            json!({
                "type": "keyDown",
                "key": key,
                "code": code_name,
                "text": key,
                "unmodifiedText": key,
                "windowsVirtualKeyCode": code,
                "nativeVirtualKeyCode": code,
            }),
        )?;
        cdp.call(
            "Input.dispatchKeyEvent",
            json!({
                "type": "keyUp",
                "key": key,
                "code": code_name,
                "windowsVirtualKeyCode": code,
                "nativeVirtualKeyCode": code,
            }),
        )?;
        sleep(Duration::from_millis(60));
    }
    Ok(())
}

pub fn press_key(cdp: &mut Cdp, key: &str, code: &str, vk: u32) -> Result<(), String> {
    cdp.call(
        "Input.dispatchKeyEvent",
        json!({
            "type": "keyDown",
            "key": key,
            "code": code,
            "windowsVirtualKeyCode": vk,
            "nativeVirtualKeyCode": vk,
        }),
    )?;
    cdp.call(
        "Input.dispatchKeyEvent",
        json!({
            "type": "keyUp",
            "key": key,
            "code": code,
            "windowsVirtualKeyCode": vk,
            "nativeVirtualKeyCode": vk,
        }),
    )?;
    sleep(Duration::from_millis(100));
    Ok(())
}

pub fn wheel(cdp: &mut Cdp, x: f64, y: f64, delta_y: f64) -> Result<(), String> {
    mouse_event(
        cdp,
        json!({
            "type": "mouseWheel",
            "x": x,
            "y": y,
            "deltaX": 0,
            "deltaY": delta_y,
        }),
    )?;
    sleep(Duration::from_millis(400));
    Ok(())
}
