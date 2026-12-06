use std::collections::HashMap;
use std::io::{self, Cursor, Read, Write};
use std::net::TcpStream;
use std::sync::{Arc, Mutex, mpsc};
use std::time::Duration;

use serde::Deserialize;
use serde_json::{Value, json};
use tungstenite::{Error, Message, WebSocket, protocol::Role};
use uuid::Uuid;

use crate::core::error::GyumuError;

use super::pty_hub::PtyBridge;
use super::{BASE64, GYUMU_VERSION, UI_VERSION, shutdown::Shutdown};

pub(super) struct WsHub {
    clients: Mutex<HashMap<Uuid, mpsc::SyncSender<Arc<str>>>>,
    bridge: Arc<dyn PtyBridge>,
}

impl WsHub {
    pub(super) fn new(bridge: Arc<dyn PtyBridge>) -> Self {
        Self {
            clients: Mutex::new(HashMap::new()),
            bridge,
        }
    }

    pub(super) fn changed(&self, method: &str, path: &str) {
        self.broadcast(json!({
            "type": "state.changed", "reason": format!("{method} {path}"),
        }));
    }

    pub(super) fn broadcast(&self, value: Value) {
        let message: Arc<str> = value.to_string().into();
        self.clients
            .lock()
            .unwrap()
            .retain(|_, client| client.try_send(message.clone()).is_ok());
    }

    pub(super) fn send_to_client(&self, client: Uuid, value: Value) {
        let message: Arc<str> = value.to_string().into();
        let mut guard = self.clients.lock().unwrap();
        if let Some(tx) = guard.get(&client) {
            if tx.try_send(message).is_err() {
                guard.remove(&client);
            }
        }
    }

    pub(super) fn serve(
        &self,
        socket: &mut TcpStream,
        prefix: &[u8],
        accept: &str,
    ) -> tungstenite::Result<()> {
        socket.set_read_timeout(Some(Duration::from_millis(50)))?;
        let client = Uuid::new_v4();
        let (sender, events) = mpsc::sync_channel(128);
        self.clients.lock().unwrap().insert(client, sender);
        let mut session = Attachment {
            bridge: &*self.bridge,
            client,
            target: None,
        };
        let result = (|| {
            write!(
                socket,
                "HTTP/1.1 101 Switching Protocols\r\nConnection: Upgrade\r\n\
                 Upgrade: websocket\r\nSec-WebSocket-Accept: {accept}\r\n\r\n"
            )?;
            let stream = UpgradedStream {
                prefix: Cursor::new(prefix),
                socket,
            };
            let mut ws = WebSocket::from_raw_socket(stream, Role::Server, None);
            send(
                &mut ws,
                json!({
                    "type": "hello", "gyumu_version": GYUMU_VERSION, "ui_version": UI_VERSION,
                }),
            )?;
            while !Shutdown.requested() {
                loop {
                    match events.try_recv() {
                        Ok(event) => ws.send(Message::Text(event.to_string()))?,
                        Err(mpsc::TryRecvError::Empty) => break,
                        Err(mpsc::TryRecvError::Disconnected) => return Ok(()),
                    }
                }
                match ws.read() {
                    Ok(Message::Text(text)) => session.handle(&mut ws, &text)?,
                    Ok(Message::Close(_)) => {
                        ws.flush()?;
                        break;
                    }
                    Ok(_) => {}
                    Err(Error::Io(error))
                        if matches!(
                            error.kind(),
                            io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                        ) => {}
                    Err(Error::ConnectionClosed) => break,
                    Err(error) => return Err(error),
                }
            }
            Ok(())
        })();
        self.clients.lock().unwrap().remove(&client);
        result
    }
}

// The HTTP parser can read the first frame along with the upgrade headers.
struct UpgradedStream<'a> {
    prefix: Cursor<&'a [u8]>,
    socket: &'a mut TcpStream,
}

impl Read for UpgradedStream<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let count = self.prefix.read(buf)?;
        if count == 0 {
            self.socket.read(buf)
        } else {
            Ok(count)
        }
    }
}

impl Write for UpgradedStream<'_> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.socket.write(buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.socket.flush()
    }
}

#[derive(Deserialize)]
#[serde(tag = "type")]
enum ClientMessage {
    #[serde(rename = "pty.attach")]
    Attach {
        #[serde(alias = "target_id", alias = "session_id")]
        target: String,
    },
    #[serde(rename = "pty.detach")]
    Detach,
    #[serde(rename = "pty.input")]
    Input { data: String },
    #[serde(rename = "pty.resize")]
    Resize { cols: u16, rows: u16 },
}

struct Attachment<'a> {
    bridge: &'a dyn PtyBridge,
    client: Uuid,
    target: Option<String>,
}

impl Attachment<'_> {
    fn handle(
        &mut self,
        ws: &mut WebSocket<UpgradedStream<'_>>,
        text: &str,
    ) -> tungstenite::Result<()> {
        match serde_json::from_str(text) {
            Ok(ClientMessage::Attach { target })
                if !target.trim().is_empty()
                    && target.len() <= 128
                    && !target.chars().any(char::is_control) =>
            {
                if let Some(previous) = self.detach() {
                    send(ws, json!({"type": "pty.detached", "target": previous}))?;
                }
                match self.bridge.attach(self.client, &target) {
                    Ok(()) => {
                        self.target = Some(target.clone());
                        send(ws, json!({"type": "pty.attached", "target": target}))
                    }
                    Err(GyumuError::NotFound(_)) => send(
                        ws,
                        json!({
                            "type": "pty.error", "target": target, "code": "not_found",
                            "message": "PTY target not found.",
                        }),
                    ),
                    Err(_) => pty_error(ws),
                }
            }
            Ok(ClientMessage::Detach) => {
                if let Some(target) = self.detach() {
                    send(ws, json!({"type": "pty.detached", "target": target}))?;
                }
                Ok(())
            }
            Ok(ClientMessage::Input { data }) => {
                if self
                    .target
                    .as_deref()
                    .is_some_and(|target| self.bridge.input(self.client, target, &data).is_ok())
                {
                    Ok(())
                } else {
                    pty_error(ws)
                }
            }
            Ok(ClientMessage::Resize { cols, rows }) if cols > 0 && rows > 0 => {
                if self.target.as_deref().is_some_and(|target| {
                    self.bridge.resize(self.client, target, cols, rows).is_ok()
                }) {
                    Ok(())
                } else {
                    pty_error(ws)
                }
            }
            _ => pty_error(ws),
        }
    }

    fn detach(&mut self) -> Option<String> {
        let target = self.target.take()?;
        self.bridge.detach(self.client, &target);
        Some(target)
    }
}

impl Drop for Attachment<'_> {
    fn drop(&mut self) {
        self.detach();
    }
}

fn pty_error(ws: &mut WebSocket<UpgradedStream<'_>>) -> tungstenite::Result<()> {
    send(
        ws,
        json!({"type": "pty.error", "message": "Invalid PTY message or unavailable attachment."}),
    )
}

fn send(ws: &mut WebSocket<UpgradedStream<'_>>, value: Value) -> tungstenite::Result<()> {
    ws.send(Message::Text(value.to_string()))
}

const GUID: &[u8] = b"258EAFA5-E914-47DA-95CA-C5AB0DC85B11";

pub(super) fn accept_key(key: &str) -> Option<String> {
    let bytes = key.as_bytes();
    if bytes.len() != 24
        || &bytes[22..] != b"=="
        || !bytes[..22].iter().all(|byte| BASE64.contains(byte))
        || !b"AQgw".contains(&bytes[21])
    {
        return None;
    }
    let digest = sha1(&[bytes, GUID].concat());
    let mut encoded = String::with_capacity(28);
    for chunk in digest.chunks(3) {
        let first = chunk[0];
        let second = chunk[1];
        encoded.push(char::from(BASE64[(first >> 2) as usize]));
        encoded.push(char::from(
            BASE64[(((first & 3) << 4) | (second >> 4)) as usize],
        ));
        let third = chunk.get(2).copied().unwrap_or_default();
        encoded.push(char::from(
            BASE64[(((second & 15) << 2) | (third >> 6)) as usize],
        ));
        encoded.push(if chunk.len() == 3 {
            char::from(BASE64[(third & 63) as usize])
        } else {
            '='
        });
    }
    Some(encoded)
}

fn sha1(input: &[u8]) -> [u8; 20] {
    let mut words = [0u32; 80];
    let mut state: [u32; 5] = [0x67452301, 0xefcdab89, 0x98badcfe, 0x10325476, 0xc3d2e1f0];
    let mut padded = input.to_vec();
    padded.push(0x80);
    padded.resize((padded.len() + 8).div_ceil(64) * 64 - 8, 0);
    padded.extend_from_slice(&(input.len() as u64 * 8).to_be_bytes());
    for block in padded.chunks_exact(64) {
        for (word, bytes) in words.iter_mut().zip(block.chunks_exact(4)) {
            *word = u32::from_be_bytes(bytes.try_into().unwrap());
        }
        for index in 16..80 {
            words[index] =
                (words[index - 3] ^ words[index - 8] ^ words[index - 14] ^ words[index - 16])
                    .rotate_left(1);
        }
        let [mut a, mut b, mut c, mut d, mut e] = state;
        for (index, word) in words.iter().enumerate() {
            let (round, constant) = match index {
                0..=19 => ((b & c) | (!b & d), 0x5a827999),
                20..=39 => (b ^ c ^ d, 0x6ed9eba1),
                40..=59 => ((b & c) | (b & d) | (c & d), 0x8f1bbcdc),
                _ => (b ^ c ^ d, 0xca62c1d6),
            };
            let next = a
                .rotate_left(5)
                .wrapping_add(round)
                .wrapping_add(e)
                .wrapping_add(constant)
                .wrapping_add(*word);
            [a, b, c, d, e] = [next, a, b.rotate_left(30), c, d];
        }
        for (total, value) in state.iter_mut().zip([a, b, c, d, e]) {
            *total = total.wrapping_add(value);
        }
    }
    let mut digest = [0u8; 20];
    for (bytes, word) in digest.chunks_exact_mut(4).zip(state) {
        bytes.copy_from_slice(&word.to_be_bytes());
    }
    digest
}
