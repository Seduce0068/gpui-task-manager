// SPDX-License-Identifier: AGPL-3.0-or-later
use serde_json::Value;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::time::Duration;

pub fn http_get(port: u16, path: &str, timeout: Duration) -> Result<String, String> {
    let addr = SocketAddr::from(([127, 0, 0, 1], port));
    let mut stream = TcpStream::connect_timeout(&addr, timeout)
        .map_err(|error| format!("HTTP connect failed on port {port}: {error}"))?;
    stream
        .set_read_timeout(Some(timeout))
        .map_err(|error| format!("HTTP timeout setup failed: {error}"))?;
    stream
        .set_write_timeout(Some(timeout))
        .map_err(|error| format!("HTTP timeout setup failed: {error}"))?;
    let request =
        format!("GET {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n");
    stream
        .write_all(request.as_bytes())
        .map_err(|error| format!("HTTP request write failed: {error}"))?;
    stream
        .flush()
        .map_err(|error| format!("HTTP request flush failed: {error}"))?;
    let mut response = Vec::new();
    let mut chunk = [0u8; 4096];
    let mut header_info: Option<(usize, Option<usize>, bool)> = None;
    loop {
        if let Some((split, content_length, chunked)) = header_info {
            let body = &response[split + 4..];
            if let Some(length) = content_length {
                if body.len() >= length {
                    response.truncate(split + 4 + length);
                    break;
                }
            } else if chunked {
                if let Some(consumed) = chunked_end(body) {
                    response.truncate(split + 4 + consumed);
                    break;
                }
            }
        }
        match stream.read(&mut chunk) {
            Ok(0) => break,
            Ok(count) => {
                response.extend_from_slice(&chunk[..count]);
                if response.len() > 16 * 1024 * 1024 {
                    return Err("HTTP response too large".to_string());
                }
                if header_info.is_none() {
                    if let Some(split) =
                        response.windows(4).position(|window| window == b"\r\n\r\n")
                    {
                        let block = String::from_utf8_lossy(&response[..split]);
                        let (content_length, chunked) = parse_headers(&block);
                        header_info = Some((split, content_length, chunked));
                    }
                }
            }
            Err(error) => return Err(format!("HTTP read failed: {error}")),
        }
    }
    let split = response
        .windows(4)
        .position(|window| window == b"\r\n\r\n")
        .ok_or_else(|| "HTTP response missing headers".to_string())?;
    let headers = String::from_utf8_lossy(&response[..split]);
    let status_line = headers.lines().next().unwrap_or("");
    let status_code = status_line
        .split_whitespace()
        .nth(1)
        .ok_or_else(|| format!("invalid HTTP status line: {status_line}"))?;
    if status_code != "200" {
        return Err(format!("HTTP {status_code} for {path}"));
    }
    Ok(String::from_utf8_lossy(&response[split + 4..]).to_string())
}

fn parse_headers(block: &str) -> (Option<usize>, bool) {
    let mut content_length = None;
    let mut chunked = false;
    for line in block.lines().skip(1) {
        let Some((name, value)) = line.split_once(':') else {
            continue;
        };
        let name = name.trim().to_ascii_lowercase();
        let value = value.trim();
        if name == "content-length" {
            if let Ok(length) = value.parse::<usize>() {
                content_length = Some(length);
            }
        } else if name == "transfer-encoding"
            && value
                .to_ascii_lowercase()
                .split(',')
                .any(|coding| coding.trim() == "chunked")
        {
            chunked = true;
        }
    }
    (content_length, chunked)
}

fn find_crlf(bytes: &[u8]) -> Option<usize> {
    bytes.windows(2).position(|window| window == b"\r\n")
}

fn chunked_end(body: &[u8]) -> Option<usize> {
    let mut pos = 0;
    loop {
        let line_end = pos + find_crlf(body.get(pos..)?)?;
        let line = std::str::from_utf8(body.get(pos..line_end)?).ok()?;
        let size = usize::from_str_radix(line.split(';').next()?.trim(), 16).ok()?;
        pos = line_end + 2;
        if size == 0 {
            if body.get(pos..pos + 2)? == b"\r\n" {
                return Some(pos + 2);
            }
            let trailer_end = find_crlf(body.get(pos..)?)?;
            return Some(pos + trailer_end + 2);
        }
        if body.len() < pos + size + 2 {
            return None;
        }
        pos += size;
        if body.get(pos..pos + 2)? != b"\r\n" {
            return None;
        }
        pos += 2;
    }
}

pub fn pick_page_target(port: u16) -> Result<String, String> {
    let body = http_get(port, "/json/list", Duration::from_secs(10))?;
    let targets: Value = serde_json::from_str(&body)
        .map_err(|error| format!("failed to parse /json/list: {error}"))?;
    if let Some(items) = targets.as_array() {
        for target in items {
            if target.get("type").and_then(Value::as_str) == Some("page") {
                if let Some(url) = target.get("webSocketDebuggerUrl").and_then(Value::as_str) {
                    return Ok(url.to_string());
                }
            }
        }
    }
    Err(format!("page target が見つかりません: {targets}"))
}
