// SPDX-License-Identifier: AGPL-3.0-or-later
use crate::net;
use serde_json::Value;
use std::fs;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Component, Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

pub struct StaticServer {
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl StaticServer {
    pub fn start(dist: PathBuf, port: u16) -> Result<Self, String> {
        if !dist.is_dir() {
            return Err(format!(
                "dist ディレクトリが見つかりません: {}",
                dist.display()
            ));
        }
        let listener = TcpListener::bind(("127.0.0.1", port))
            .map_err(|error| format!("静的サーバを起動できません: {error}"))?;
        listener
            .set_nonblocking(true)
            .map_err(|error| format!("静的サーバ設定に失敗: {error}"))?;
        let stop = Arc::new(AtomicBool::new(false));
        let stop_worker = Arc::clone(&stop);
        let handle = thread::spawn(move || {
            while !stop_worker.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        let root = dist.clone();
                        thread::spawn(move || {
                            let _ = serve_connection(stream, &root);
                        });
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(10));
                    }
                    Err(_) => thread::sleep(Duration::from_millis(20)),
                }
            }
        });
        let mut server = Self {
            stop,
            handle: Some(handle),
        };
        for _ in 0..40 {
            if net::http_get(port, "/", Duration::from_secs(1)).is_ok() {
                return Ok(server);
            }
            thread::sleep(Duration::from_millis(250));
        }
        server.stop();
        Err("静的サーバが起動しません".to_string())
    }

    pub fn stop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for StaticServer {
    fn drop(&mut self) {
        self.stop();
    }
}

fn serve_connection(mut stream: TcpStream, root: &Path) -> Result<(), String> {
    stream.set_nonblocking(false).ok();
    stream.set_read_timeout(Some(Duration::from_secs(10))).ok();
    stream.set_write_timeout(Some(Duration::from_secs(10))).ok();
    let mut request = Vec::new();
    let mut buffer = [0u8; 1024];
    while !request.windows(4).any(|window| window == b"\r\n\r\n") {
        let count = stream
            .read(&mut buffer)
            .map_err(|error| format!("request read failed: {error}"))?;
        if count == 0 {
            break;
        }
        request.extend_from_slice(&buffer[..count]);
        if request.len() > 64 * 1024 {
            return write_response(&mut stream, "414 Payload Too Large", "text/plain", b"");
        }
    }
    let text = String::from_utf8_lossy(&request);
    let request_line = text.lines().next().unwrap_or("");
    let mut parts = request_line.split_whitespace();
    let method = parts.next().unwrap_or("");
    let target = parts.next().unwrap_or("/");
    if method != "GET" && method != "HEAD" {
        return write_response(
            &mut stream,
            "405 Method Not Allowed",
            "text/plain; charset=utf-8",
            b"Method Not Allowed",
        );
    }
    let path_only = target.split('?').next().unwrap_or("/");
    let decoded = percent_decode(path_only);
    let relative = decoded.trim_start_matches('/');
    if relative.split('/').any(|part| part == "..") {
        return write_response(
            &mut stream,
            "403 Forbidden",
            "text/plain; charset=utf-8",
            b"Forbidden",
        );
    }
    let mut candidate = root.to_path_buf();
    for component in Path::new(relative).components() {
        if let Component::Normal(part) = component {
            candidate.push(part);
        }
    }
    if relative.is_empty() || relative.ends_with('/') || candidate.is_dir() {
        candidate.push("index.html");
    }
    if !candidate.is_file() {
        return write_response(
            &mut stream,
            "404 Not Found",
            "text/plain; charset=utf-8",
            b"Not Found",
        );
    }
    let bytes = fs::read(&candidate)
        .map_err(|error| format!("failed to read {}: {error}", candidate.display()))?;
    let content_type = content_type_for(&candidate);
    let body = if method == "HEAD" {
        &b""[..]
    } else {
        &bytes[..]
    };
    write_response_with_length(&mut stream, "200 OK", content_type, body, bytes.len())
}

fn write_response(
    stream: &mut TcpStream,
    status: &str,
    content_type: &str,
    body: &[u8],
) -> Result<(), String> {
    write_response_with_length(stream, status, content_type, body, body.len())
}

fn write_response_with_length(
    stream: &mut TcpStream,
    status: &str,
    content_type: &str,
    body: &[u8],
    content_length: usize,
) -> Result<(), String> {
    let header = format!(
        "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {content_length}\r\nConnection: close\r\n\r\n"
    );
    stream
        .write_all(header.as_bytes())
        .map_err(|error| format!("response write failed: {error}"))?;
    if !body.is_empty() {
        stream
            .write_all(body)
            .map_err(|error| format!("response write failed: {error}"))?;
    }
    stream
        .flush()
        .map_err(|error| format!("response flush failed: {error}"))
}

fn content_type_for(path: &Path) -> &'static str {
    match path
        .extension()
        .and_then(|ext| ext.to_str())
        .map(|ext| ext.to_ascii_lowercase())
        .as_deref()
    {
        Some("html") => "text/html; charset=utf-8",
        Some("js") | Some("mjs") => "text/javascript; charset=utf-8",
        Some("wasm") => "application/wasm",
        Some("css") => "text/css; charset=utf-8",
        Some("json") => "application/json",
        Some("png") => "image/png",
        Some("svg") => "image/svg+xml",
        Some("ico") => "image/x-icon",
        Some("txt") => "text/plain; charset=utf-8",
        _ => "application/octet-stream",
    }
}

fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' && index + 2 < bytes.len() {
            let high = hex_value(bytes[index + 1]);
            let low = hex_value(bytes[index + 2]);
            if let (Some(high), Some(low)) = (high, low) {
                out.push((high << 4) | low);
                index += 3;
                continue;
            }
        }
        out.push(bytes[index]);
        index += 1;
    }
    String::from_utf8_lossy(&out).to_string()
}

fn hex_value(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

pub fn find_in_path(name: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    for directory in std::env::split_paths(&path) {
        let candidate = directory.join(name);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

pub fn start_chrome(port: u16, profile: &Path) -> Result<(Child, String), String> {
    let _ = fs::remove_dir_all(profile);
    let binary = find_in_path("google-chrome")
        .or_else(|| find_in_path("chromium"))
        .or_else(|| find_in_path("microsoft-edge"))
        .ok_or_else(|| "Chrome / Chromium が見つかりません".to_string())?;
    let mut child = Command::new(binary)
        .args([
            "--headless=new",
            "--no-sandbox",
            "--disable-dev-shm-usage",
            "--window-size=1440,1000",
            &format!("--remote-debugging-port={port}"),
            &format!("--user-data-dir={}", profile.display()),
            "about:blank",
        ])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|error| format!("Chrome の起動に失敗しました: {error}"))?;
    let deadline = Instant::now() + Duration::from_secs(20);
    while Instant::now() < deadline {
        if let Ok(body) = net::http_get(port, "/json/version", Duration::from_secs(1)) {
            if let Ok(version) = serde_json::from_str::<Value>(&body) {
                let browser = version
                    .get("Browser")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                println!("  chrome: {browser}");
                return Ok((child, browser));
            }
        }
        thread::sleep(Duration::from_millis(250));
    }
    let _ = child.kill();
    let _ = child.wait();
    Err("Chrome が起動しません".to_string())
}
