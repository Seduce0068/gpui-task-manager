// SPDX-License-Identifier: AGPL-3.0-or-later
use std::io::{BufReader, Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const MAX_MESSAGE_BYTES: usize = 128 * 1024 * 1024;

struct Frame {
    fin: bool,
    opcode: u8,
    payload: Vec<u8>,
}

pub struct WebSocket {
    reader: BufReader<TcpStream>,
    writer: TcpStream,
    mask_state: u64,
    closed: bool,
}

impl WebSocket {
    pub fn connect(url: &str) -> Result<Self, String> {
        let (host, port, path) = parse_ws_url(url)?;
        let addr: SocketAddr = format!("{host}:{port}")
            .parse()
            .map_err(|_| format!("invalid WebSocket address: {host}:{port}"))?;
        let stream = TcpStream::connect_timeout(&addr, Duration::from_secs(10))
            .map_err(|error| format!("WebSocket connect failed: {error}"))?;
        let _ = stream.set_nodelay(true);
        stream
            .set_read_timeout(Some(Duration::from_secs(10)))
            .map_err(|error| format!("WebSocket timeout setup failed: {error}"))?;
        stream
            .set_write_timeout(Some(Duration::from_secs(10)))
            .map_err(|error| format!("WebSocket timeout setup failed: {error}"))?;
        let mut writer = stream
            .try_clone()
            .map_err(|error| format!("WebSocket clone failed: {error}"))?;
        let seed = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|duration| duration.as_nanos() as u64)
            .unwrap_or(0x9e37_79b9_7f4a_7c15);
        let mut nonce_bytes = [0u8; 16];
        nonce_bytes[..8].copy_from_slice(&seed.to_be_bytes());
        nonce_bytes[8..].copy_from_slice(&seed.rotate_left(17).to_be_bytes());
        let handshake_nonce = crate::base64::encode(&nonce_bytes);
        let request = format!(
            "GET {path} HTTP/1.1\r\nHost: {host}:{port}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: {handshake_nonce}\r\nSec-WebSocket-Version: 13\r\n\r\n"
        );
        writer
            .write_all(request.as_bytes())
            .map_err(|error| format!("WebSocket handshake write failed: {error}"))?;
        writer
            .flush()
            .map_err(|error| format!("WebSocket handshake flush failed: {error}"))?;

        let mut reader = BufReader::new(stream);
        let mut response = Vec::new();
        let mut byte = [0u8; 1];
        while !response.ends_with(b"\r\n\r\n") {
            reader
                .read_exact(&mut byte)
                .map_err(|error| format!("WebSocket handshake read failed: {error}"))?;
            response.push(byte[0]);
            if response.len() > 64 * 1024 {
                return Err("WebSocket handshake response too large".to_string());
            }
        }
        let header_text = String::from_utf8_lossy(&response);
        let status = header_text.lines().next().unwrap_or("");
        if !status.contains(" 101 ") {
            return Err(format!("WebSocket upgrade failed: {status}"));
        }
        let socket = reader.get_ref();
        socket
            .set_read_timeout(Some(Duration::from_secs(120)))
            .map_err(|error| format!("WebSocket timeout setup failed: {error}"))?;
        Ok(Self {
            reader,
            writer,
            mask_state: seed | 1,
            closed: false,
        })
    }

    pub fn send_text(&mut self, text: &str) -> Result<(), String> {
        self.send_frame(0x1, text.as_bytes())
    }

    pub fn send_close(&mut self) {
        if !self.closed {
            let _ = self.send_frame(0x8, &[]);
            self.closed = true;
        }
    }

    fn send_frame(&mut self, opcode: u8, payload: &[u8]) -> Result<(), String> {
        if self.closed {
            return Err("WebSocket is closed".to_string());
        }
        let mut frame = Vec::with_capacity(payload.len() + 14);
        frame.push(0x80 | (opcode & 0x0f));
        let length = payload.len();
        if length <= 125 {
            frame.push(0x80 | length as u8);
        } else if length <= 65_535 {
            frame.push(0x80 | 126);
            frame.extend_from_slice(&(length as u16).to_be_bytes());
        } else {
            frame.push(0x80 | 127);
            frame.extend_from_slice(&(length as u64).to_be_bytes());
        }
        self.mask_state = self
            .mask_state
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        let mask = (self.mask_state as u32).to_be_bytes();
        frame.extend_from_slice(&mask);
        frame.extend(
            payload
                .iter()
                .enumerate()
                .map(|(index, byte)| byte ^ mask[index % 4]),
        );
        self.writer
            .write_all(&frame)
            .map_err(|error| format!("WebSocket write failed: {error}"))?;
        self.writer
            .flush()
            .map_err(|error| format!("WebSocket flush failed: {error}"))
    }

    fn read_frame(&mut self) -> Result<Frame, String> {
        let mut header = [0u8; 2];
        self.reader
            .read_exact(&mut header)
            .map_err(|error| format!("WebSocket read failed: {error}"))?;
        let fin = header[0] & 0x80 != 0;
        let opcode = header[0] & 0x0f;
        let masked = header[1] & 0x80 != 0;
        let length_code = header[1] & 0x7f;
        let length = match length_code {
            126 => {
                let mut bytes = [0u8; 2];
                self.reader
                    .read_exact(&mut bytes)
                    .map_err(|error| format!("WebSocket length read failed: {error}"))?;
                u64::from(u16::from_be_bytes(bytes))
            }
            127 => {
                let mut bytes = [0u8; 8];
                self.reader
                    .read_exact(&mut bytes)
                    .map_err(|error| format!("WebSocket length read failed: {error}"))?;
                u64::from_be_bytes(bytes)
            }
            other => u64::from(other),
        };
        if length > MAX_MESSAGE_BYTES as u64 {
            return Err("WebSocket frame exceeds 128 MiB".to_string());
        }
        let mask = if masked {
            let mut bytes = [0u8; 4];
            self.reader
                .read_exact(&mut bytes)
                .map_err(|error| format!("WebSocket mask read failed: {error}"))?;
            Some(bytes)
        } else {
            None
        };
        let mut payload = vec![0u8; length as usize];
        if !payload.is_empty() {
            self.reader
                .read_exact(&mut payload)
                .map_err(|error| format!("WebSocket payload read failed: {error}"))?;
        }
        if let Some(mask) = mask {
            for (index, byte) in payload.iter_mut().enumerate() {
                *byte ^= mask[index % 4];
            }
        }
        Ok(Frame {
            fin,
            opcode,
            payload,
        })
    }

    pub fn read_message(&mut self) -> Result<Vec<u8>, String> {
        let mut message = Vec::new();
        let mut started = false;
        loop {
            let frame = self.read_frame()?;
            match frame.opcode {
                0x8 => {
                    self.send_close();
                    return Err("WebSocket closed by peer".to_string());
                }
                0x9 => {
                    self.send_frame(0xa, &frame.payload)?;
                    continue;
                }
                0xa => continue,
                0x1 | 0x2 => {
                    if started {
                        return Err("WebSocket unexpected data frame".to_string());
                    }
                    started = true;
                    message = frame.payload;
                }
                0x0 => {
                    if !started {
                        return Err("WebSocket unexpected continuation".to_string());
                    }
                    if message.len() + frame.payload.len() > MAX_MESSAGE_BYTES {
                        return Err("WebSocket message exceeds 128 MiB".to_string());
                    }
                    message.extend_from_slice(&frame.payload);
                }
                other => return Err(format!("WebSocket unsupported opcode {other}")),
            }
            if started && frame.fin {
                return Ok(message);
            }
        }
    }
}

impl Drop for WebSocket {
    fn drop(&mut self) {
        self.send_close();
    }
}

fn parse_ws_url(url: &str) -> Result<(String, u16, String), String> {
    let rest = url
        .strip_prefix("ws://")
        .ok_or_else(|| format!("unsupported WebSocket URL: {url}"))?;
    let (authority, path) = match rest.find('/') {
        Some(index) => (&rest[..index], &rest[index..]),
        None => (rest, "/"),
    };
    let (host, port) = if let Some(stripped) = authority.strip_prefix('[') {
        let end = stripped
            .find(']')
            .ok_or_else(|| format!("invalid WebSocket URL: {url}"))?;
        let host = &stripped[..end];
        let remainder = &stripped[end + 1..];
        let port = remainder
            .strip_prefix(':')
            .ok_or_else(|| format!("missing WebSocket port: {url}"))?;
        (
            format!("[{host}]"),
            port.parse::<u16>()
                .map_err(|_| format!("invalid WebSocket port: {url}"))?,
        )
    } else {
        let (host, port) = authority
            .rsplit_once(':')
            .ok_or_else(|| format!("missing WebSocket port: {url}"))?;
        (
            host.to_string(),
            port.parse::<u16>()
                .map_err(|_| format!("invalid WebSocket port: {url}"))?,
        )
    };
    Ok((host, port, path.to_string()))
}
