use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::{Read, Write};
use std::path::PathBuf;
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, Ordering},
};
use std::thread;

use portable_pty::{CommandBuilder, MasterPty, PtySize, native_pty_system};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::core::error::{GyumuError, Result};
use crate::terminal::osc7501::OscBypassExtractor;

use super::BASE64;
use super::settings::Settings;
use super::ws::WsHub;

const RING_LIMIT: usize = 64 * 1024;

#[derive(Debug, Clone)]
pub(super) struct PtyLaunchSpec {
    pub(super) workdir: PathBuf,
    pub(super) command: Option<String>,
    pub(super) env: BTreeMap<String, String>,
}

#[derive(Debug, Clone)]
pub(super) enum PtyTargetPlan {
    Active(PtyLaunchSpec),
    Stopped,
    Unknown,
}

pub trait PtyBridge: Send + Sync {
    fn attach(&self, client: Uuid, target: &str) -> Result<()>;
    fn detach(&self, client: Uuid, target: &str);
    fn input(&self, client: Uuid, target: &str, data: &str) -> Result<()>;
    fn resize(&self, client: Uuid, target: &str, cols: u16, rows: u16) -> Result<()>;
    fn reconcile_live(&self, _live_ids: &HashSet<String>) {}
}

struct LivePtySession {
    master: Box<dyn MasterPty + Send>,
    writer: Box<dyn Write + Send>,
    child: Box<dyn portable_pty::Child + Send + Sync>,
    ring: Arc<Mutex<Vec<u8>>>,
    subscribers: Arc<Mutex<HashSet<Uuid>>>,
    alive: Arc<AtomicBool>,
}

impl LivePtySession {
    fn write_input(&mut self, data: &str) -> Result<()> {
        self.writer.write_all(data.as_bytes())?;
        self.writer.flush()?;
        Ok(())
    }

    fn terminate(&mut self) {
        self.alive.store(false, Ordering::SeqCst);
        let _ = self.child.kill();
    }
}

pub(super) struct PortablePtyHub {
    settings: Arc<Mutex<Settings>>,
    hub: Mutex<Option<Arc<WsHub>>>,
    sessions: Mutex<HashMap<String, LivePtySession>>,
}

impl PortablePtyHub {
    pub(super) fn new(settings: Arc<Mutex<Settings>>) -> Self {
        Self {
            settings,
            hub: Mutex::new(None),
            sessions: Mutex::new(HashMap::new()),
        }
    }

    pub(super) fn bind_hub(&self, hub: Arc<WsHub>) {
        *self.hub.lock().unwrap() = Some(hub);
    }

    fn ws_hub(&self) -> Option<Arc<WsHub>> {
        self.hub.lock().unwrap().clone()
    }

    pub(super) fn send_workspace_chat(&self, target: &str, message: &str) {
        let mut sessions = self.sessions.lock().unwrap();
        if let Some(session) = sessions
            .get_mut(target)
            .filter(|session| session.alive.load(Ordering::Relaxed))
        {
            let enter = if cfg!(windows) { '\r' } else { '\n' };
            if session.write_input(&format!("{message}{enter}")).is_err() {
                tracing::warn!("Could not send workspace chat to its PTY");
            }
        }
    }

    fn spawn_session(&self, target: &str, spec: PtyLaunchSpec) -> Result<LivePtySession> {
        let pty_system = native_pty_system();
        let pair = pty_system
            .openpty(PtySize {
                rows: 28,
                cols: 100,
                pixel_width: 0,
                pixel_height: 0,
            })
            .map_err(|err| GyumuError::Io(std::io::Error::other(err.to_string())))?;

        let mut cmd = build_shell_command(spec.command.as_deref());
        cmd.cwd(strip_windows_verbatim(&spec.workdir));
        cmd.env("TERM", "xterm-256color");
        for (key, value) in &spec.env {
            cmd.env(key, value);
        }
        cmd.env_remove("GYUMU_LEASE_TOKEN");

        let child = pair
            .slave
            .spawn_command(cmd)
            .map_err(|err| GyumuError::Io(std::io::Error::other(err.to_string())))?;
        drop(pair.slave);

        let mut reader = pair
            .master
            .try_clone_reader()
            .map_err(|err| GyumuError::Io(std::io::Error::other(err.to_string())))?;
        let writer = pair
            .master
            .take_writer()
            .map_err(|err| GyumuError::Io(std::io::Error::other(err.to_string())))?;

        let ring = Arc::new(Mutex::new(Vec::new()));
        let subscribers = Arc::new(Mutex::new(HashSet::new()));
        let alive = Arc::new(AtomicBool::new(true));

        let ring_bg = Arc::clone(&ring);
        let subs_bg = Arc::clone(&subscribers);
        let alive_bg = Arc::clone(&alive);
        let target_bg = target.to_owned();
        let hub_bg = self.ws_hub();
        let settings = Arc::clone(&self.settings);

        thread::spawn(move || {
            let mut buf = [0u8; 4096];
            let mut extractor = OscBypassExtractor::new();
            while alive_bg.load(Ordering::Relaxed) {
                match reader.read(&mut buf) {
                    Ok(0) => break,
                    Ok(count) => {
                        let raw = &buf[..count];
                        let oscs = extractor.feed(raw);
                        if let Some(hub) = hub_bg.as_ref() {
                            for seq in oscs {
                                if let Some((protocol, payload)) = parse_osc_sequence(&seq) {
                                    hub.broadcast(json!({
                                        "type": "osc",
                                        "target": target_bg,
                                        "protocol": protocol,
                                        "payload": payload,
                                    }));
                                    if protocol == "osc7577"
                                        && let Some(message) = decode_osc7577_chat_message(&payload)
                                    {
                                        match settings
                                            .lock()
                                            .unwrap()
                                            .record_osc7577_reply(&target_bg, message)
                                        {
                                            Ok(Some(entry)) => hub.broadcast(json!({
                                                "type": "chat.reply",
                                                "target": target_bg,
                                                "entry": entry,
                                            })),
                                            Ok(None) => {}
                                            Err(_) => {
                                                tracing::warn!("Could not store OSC 7577 reply")
                                            }
                                        }
                                    }
                                }
                            }
                        }
                        let clean = sanitize_terminal_output(raw);
                        if clean.is_empty() {
                            continue;
                        }
                        {
                            let mut guard = ring_bg.lock().unwrap();
                            guard.extend_from_slice(clean.as_bytes());
                            if guard.len() > RING_LIMIT {
                                let drain = guard.len() - RING_LIMIT;
                                guard.drain(..drain);
                            }
                        }
                        let text = clean;
                        if let Some(hub) = hub_bg.as_ref() {
                            let clients: Vec<Uuid> =
                                subs_bg.lock().unwrap().iter().copied().collect();
                            if !clients.is_empty() {
                                let event = json!({
                                    "type": "pty.out",
                                    "target": target_bg,
                                    "data": text,
                                });
                                for client in clients {
                                    hub.send_to_client(client, event.clone());
                                }
                            }
                        }
                    }
                    Err(_) => break,
                }
            }
            alive_bg.store(false, Ordering::SeqCst);
        });

        Ok(LivePtySession {
            master: pair.master,
            writer,
            child,
            ring,
            subscribers,
            alive,
        })
    }
}

impl PtyBridge for PortablePtyHub {
    fn attach(&self, client: Uuid, target: &str) -> Result<()> {
        let plan = self.settings.lock().unwrap().pty_target_plan(target)?;
        match plan {
            PtyTargetPlan::Stopped => {
                return Err(GyumuError::InvalidArgument(
                    "Session is stopped for this status.".into(),
                ));
            }
            PtyTargetPlan::Unknown => {
                return Ok(());
            }
            PtyTargetPlan::Active(spec) => {
                let mut sessions = self.sessions.lock().unwrap();
                let need_spawn = sessions
                    .get(target)
                    .is_none_or(|session| !session.alive.load(Ordering::Relaxed));
                if need_spawn {
                    if let Some(mut old) = sessions.remove(target) {
                        old.terminate();
                    }
                    let session = self.spawn_session(target, spec)?;
                    sessions.insert(target.to_owned(), session);
                }
                let Some(session) = sessions.get(target) else {
                    return Err(GyumuError::NotFound(format!("pty session '{target}'")));
                };
                session.subscribers.lock().unwrap().insert(client);
                let snapshot = {
                    let guard = session.ring.lock().unwrap();
                    if guard.is_empty() {
                        None
                    } else {
                        Some(String::from_utf8_lossy(&guard).into_owned())
                    }
                };
                if let (Some(hub), Some(data)) = (self.ws_hub(), snapshot) {
                    hub.send_to_client(
                        client,
                        json!({
                            "type": "pty.out",
                            "target": target,
                            "data": data,
                            "snapshot": true,
                        }),
                    );
                }
                Ok(())
            }
        }
    }

    fn detach(&self, client: Uuid, target: &str) {
        let sessions = self.sessions.lock().unwrap();
        if let Some(session) = sessions.get(target) {
            session.subscribers.lock().unwrap().remove(&client);
        }
    }

    fn input(&self, _client: Uuid, target: &str, data: &str) -> Result<()> {
        let mut sessions = self.sessions.lock().unwrap();
        let Some(session) = sessions.get_mut(target) else {
            return Ok(());
        };
        if !session.alive.load(Ordering::Relaxed) {
            return Err(GyumuError::InvalidArgument("PTY session exited.".into()));
        }
        session.write_input(data)
    }

    fn resize(&self, _client: Uuid, target: &str, cols: u16, rows: u16) -> Result<()> {
        let sessions = self.sessions.lock().unwrap();
        let Some(session) = sessions.get(target) else {
            return Ok(());
        };
        let _ = session.master.resize(PtySize {
            rows,
            cols,
            pixel_width: 0,
            pixel_height: 0,
        });
        Ok(())
    }

    fn reconcile_live(&self, live_ids: &HashSet<String>) {
        let mut sessions = self.sessions.lock().unwrap();
        let stopped: Vec<String> = sessions
            .keys()
            .filter(|id| !live_ids.contains(*id))
            .cloned()
            .collect();
        for id in stopped {
            if let Some(mut session) = sessions.remove(&id) {
                session.terminate();
                if let Some(hub) = self.ws_hub() {
                    let clients: Vec<Uuid> = session.subscribers.lock().unwrap().drain().collect();
                    let event: Value = json!({
                        "type": "pty.detached",
                        "target": id,
                        "reason": "session_stopped",
                    });
                    for client in clients {
                        hub.send_to_client(client, event.clone());
                    }
                }
            }
        }
    }
}

impl Drop for PortablePtyHub {
    fn drop(&mut self) {
        if let Ok(mut sessions) = self.sessions.lock() {
            for (_, mut session) in sessions.drain() {
                session.terminate();
            }
        }
    }
}

fn strip_windows_verbatim(path: &std::path::Path) -> PathBuf {
    #[cfg(windows)]
    {
        if let Some(text) = path.to_str() {
            if let Some(stripped) = text.strip_prefix(r"\\?\UNC\") {
                return PathBuf::from(format!(r"\\{stripped}"));
            }
            if let Some(stripped) = text.strip_prefix(r"\\?\") {
                return PathBuf::from(stripped);
            }
        }
    }
    path.to_path_buf()
}

fn build_shell_command(command: Option<&str>) -> CommandBuilder {
    let trimmed = command.map(str::trim).filter(|value| !value.is_empty());
    if cfg!(windows) {
        let mut cmd = CommandBuilder::new("cmd.exe");
        match trimmed {
            Some(line) => {
                cmd.arg("/Q");
                cmd.arg("/K");
                cmd.arg(format!("chcp 65001>nul & {line}"));
            }
            None => {
                cmd.arg("/Q");
                cmd.arg("/K");
                cmd.arg("chcp 65001>nul");
            }
        }
        cmd
    } else {
        let mut cmd = CommandBuilder::new("/bin/sh");
        match trimmed {
            Some(line) => {
                cmd.arg("-lc");
                cmd.arg(line);
            }
            None => {
                cmd.arg("-i");
            }
        }
        cmd
    }
}

fn parse_osc_sequence(seq: &[u8]) -> Option<(&'static str, String)> {
    let inner = seq.strip_prefix(b"\x1b]")?;
    let trimmed = inner
        .strip_suffix(b"\x1b\\")
        .or_else(|| inner.strip_suffix(b"\x07"))?;
    if let Some(payload) = trimmed.strip_prefix(b"7501;") {
        Some(("osc7501", String::from_utf8_lossy(payload).into_owned()))
    } else if let Some(payload) = trimmed.strip_prefix(b"7577;") {
        Some(("osc7577", String::from_utf8_lossy(payload).into_owned()))
    } else {
        None
    }
}

fn decode_osc7577_chat_message(payload: &str) -> Option<String> {
    let payload = payload.trim();
    let message = if let Some(encoded) = payload
        .strip_prefix("msg=")
        .or_else(|| payload.strip_prefix("text="))
    {
        decode_base64_utf8(encoded)?
    } else if let Ok(Value::Object(fields)) = serde_json::from_str(payload) {
        fields
            .get("message")
            .and_then(Value::as_str)
            .or_else(|| fields.get("text").and_then(Value::as_str))
            .unwrap_or(payload)
            .to_owned()
    } else {
        payload.to_owned()
    };
    (!message.trim().is_empty()).then_some(message)
}

fn decode_base64_utf8(encoded: &str) -> Option<String> {
    let digits = encoded.trim_end_matches('=');
    let padding = encoded.len() - digits.len();
    if digits.len() % 4 == 1 || (padding != 0 && (padding > 2 || encoded.len() % 4 != 0)) {
        return None;
    }
    let mut bytes = Vec::with_capacity(digits.len() / 4 * 3 + 2);
    let mut bits = 0;
    let mut remaining = 0;
    for digit in digits.bytes() {
        let value = BASE64.iter().position(|&byte| byte == digit)? as u16;
        bits = (bits << 6) | value;
        remaining += 6;
        if remaining >= 8 {
            remaining -= 8;
            bytes.push((bits >> remaining) as u8);
            bits &= (1 << remaining) - 1;
        }
    }
    if bits != 0 {
        return None;
    }
    String::from_utf8(bytes).ok()
}

/// Strip ANSI / VT100 escape sequences (CSI, OSC, DCS, 2-byte ESC) so plain `<pre>`
/// displays clean readable UTF-8 text without `□[?25l` / `□[K` artifacts.
fn sanitize_terminal_output(bytes: &[u8]) -> String {
    let mut clean = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        if b == 0x1b {
            if i + 1 >= bytes.len() {
                break;
            }
            match bytes[i + 1] {
                // CSI: ESC [ ... final byte 0x40..=0x7E
                b'[' => {
                    i += 2;
                    while i < bytes.len() && !(0x40..=0x7e).contains(&bytes[i]) {
                        i += 1;
                    }
                    if i < bytes.len() {
                        i += 1;
                    }
                }
                // OSC / DCS / APC / PM / SOS: terminated by BEL or ST (ESC \)
                b']' | b'P' | b'_' | b'^' | b'X' => {
                    i += 2;
                    while i < bytes.len() {
                        if bytes[i] == 0x07 {
                            i += 1;
                            break;
                        }
                        if bytes[i] == 0x1b && i + 1 < bytes.len() && bytes[i + 1] == b'\\' {
                            i += 2;
                            break;
                        }
                        i += 1;
                    }
                }
                // Charset designation: ESC ( X, ESC ) X, etc.
                b'(' | b')' | b'*' | b'+' => {
                    i = (i + 3).min(bytes.len());
                }
                // 2-byte ESC sequence
                _ => {
                    i = (i + 2).min(bytes.len());
                }
            }
            continue;
        }
        if b == b'\r' {
            if i + 1 < bytes.len() && bytes[i + 1] == b'\n' {
                i += 1;
                continue;
            }
            i += 1;
            continue;
        }
        if b == 0x07 || (b < 0x20 && b != b'\n' && b != b'\t') {
            i += 1;
            continue;
        }
        clean.push(b);
        i += 1;
    }
    String::from_utf8_lossy(&clean).into_owned()
}

#[cfg(test)]
mod tests {
    use super::decode_osc7577_chat_message;

    #[test]
    fn decodes_plain_and_structured_osc7577_chat_messages() {
        for (payload, expected) in [
            ("  返信です  ", "返信です"),
            ("msg=5LiA6KGM55uuCuS6jOihjOebrg==", "一行目\n二行目"),
            ("text=5pel5pys6Kqe", "日本語"),
            (r#"{"message":"返信\n続き"}"#, "返信\n続き"),
            (r#"{"message":null,"text":"返信"}"#, "返信"),
            (r#"{"other":"返信"}"#, r#"{"other":"返信"}"#),
        ] {
            assert_eq!(
                decode_osc7577_chat_message(payload).as_deref(),
                Some(expected)
            );
        }
    }

    #[test]
    fn ignores_blank_or_malformed_osc7577_chat_messages() {
        for payload in [
            "",
            "  \t ",
            r#"{"text":" "}"#,
            "msg=",
            "msg=IA==",
            "text=😀",
            "msg=/w==",
        ] {
            assert_eq!(decode_osc7577_chat_message(payload), None);
        }
    }
}
