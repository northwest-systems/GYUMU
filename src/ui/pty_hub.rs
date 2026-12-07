use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::{Read, Write};
use std::path::PathBuf;
use std::sync::{
    Arc, Mutex, Weak,
    atomic::{AtomicBool, Ordering},
    mpsc,
};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use portable_pty::{CommandBuilder, MasterPty, PtySize, native_pty_system};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::core::error::{GyumuError, Result};

use super::BASE64;
use super::settings::Settings;
use super::ws::WsHub;

const RING_LIMIT: usize = 64 * 1024;

#[derive(Debug, Clone)]
pub(super) struct PtyLaunchSpec {
    pub(super) workdir: PathBuf,
    pub(super) command: PtyCommand,
    pub(super) env: BTreeMap<String, String>,
}

#[derive(Debug, Clone)]
pub(super) enum PtyCommand {
    Shell(Option<String>),
    Program { program: String, args: Vec<String> },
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
}

const INPUT_QUEUE: usize = 32;
const CHAT_WRITE_TIMEOUT: Duration = Duration::from_secs(1);
const PTY_POLL_INTERVAL: Duration = Duration::from_millis(20);

struct PtyInput {
    data: String,
    confirmation: Option<(Instant, mpsc::Sender<bool>)>,
}

#[derive(Default)]
struct PtyOutput {
    ring: String,
    subscribers: HashSet<Uuid>,
    exited: bool,
}

pub(super) struct LivePtySession {
    master: Arc<Mutex<Option<Box<dyn MasterPty + Send>>>>,
    writer: mpsc::SyncSender<PtyInput>,
    output: Arc<Mutex<PtyOutput>>,
    alive: Arc<AtomicBool>,
    accept_events: Arc<AtomicBool>,
    stop: mpsc::Sender<()>,
    worker: JoinHandle<()>,
}

impl LivePtySession {
    fn stop(&self) {
        self.accept_events.store(false, Ordering::Release);
        self.alive.store(false, Ordering::Release);
        let _ = self.stop.send(());
    }

    pub(super) fn join(self) {
        drop(self.writer);
        let _ = self.worker.join();
    }
}

pub(super) struct PortablePtyHub {
    settings: Arc<Mutex<Settings>>,
    hub: Mutex<Weak<WsHub>>,
    sessions: Mutex<HashMap<String, LivePtySession>>,
}

impl PortablePtyHub {
    pub(super) fn new(settings: Arc<Mutex<Settings>>) -> Self {
        Self {
            settings,
            hub: Mutex::new(Weak::new()),
            sessions: Mutex::new(HashMap::new()),
        }
    }

    pub(super) fn bind_hub(&self, hub: Weak<WsHub>) {
        *self.hub.lock().unwrap() = hub;
    }

    fn input_sender(
        &self,
        client: Option<Uuid>,
        target: &str,
    ) -> Result<mpsc::SyncSender<PtyInput>> {
        let not_found = || GyumuError::NotFound(format!("active PTY session '{target}'"));
        let (writer, output) = {
            let sessions = self.sessions.lock().unwrap();
            let session = sessions
                .get(target)
                .filter(|session| session.alive.load(Ordering::Acquire))
                .ok_or_else(not_found)?;
            (
                session.writer.clone(),
                client.map(|_| Arc::clone(&session.output)),
            )
        };
        if let Some((client, output)) = client.zip(output)
            && !output.lock().unwrap().subscribers.contains(&client)
        {
            return Err(not_found());
        }
        Ok(writer)
    }

    pub(super) fn send_workspace_chat(&self, target: &str, message: &str) -> bool {
        let Ok(writer) = self.input_sender(None, target) else {
            return false;
        };
        let (sent, result) = mpsc::channel();
        let deadline = Instant::now() + CHAT_WRITE_TIMEOUT;
        writer
            .try_send(PtyInput {
                data: format!("{message}\r"),
                confirmation: Some((deadline, sent)),
            })
            .is_ok()
            && result
                .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                .unwrap_or(false)
    }

    pub(super) fn ensure_running(
        &self,
        settings: &Settings,
        target: &str,
        retired: &mut Vec<LivePtySession>,
    ) -> Result<()> {
        let mut sessions = self.sessions.lock().unwrap();
        if super::shutdown::Shutdown.requested() {
            return Err(GyumuError::InvalidArgument("Server is stopping.".into()));
        }
        if sessions
            .get(target)
            .is_some_and(|session| session.alive.load(Ordering::Acquire))
        {
            return Ok(());
        }
        let spec = match settings.pty_target_plan(target)? {
            PtyTargetPlan::Active(spec) => spec,
            PtyTargetPlan::Stopped => {
                return Err(GyumuError::InvalidArgument("Session is stopped.".into()));
            }
            PtyTargetPlan::Unknown => {
                return Err(GyumuError::NotFound(format!("PTY target '{target}'")));
            }
        };
        let session = self.spawn_session(target, spec)?;
        retired.extend(sessions.insert(target.to_owned(), session));
        Ok(())
    }

    pub(super) fn remove_stopped(&self, live_ids: &HashSet<String>) -> Vec<LivePtySession> {
        let mut sessions = self.sessions.lock().unwrap();
        let stopped: Vec<_> = sessions
            .keys()
            .filter(|target| !live_ids.contains(*target))
            .cloned()
            .collect();
        stopped
            .into_iter()
            .filter_map(|target| {
                let session = sessions.remove(&target)?;
                let mut output = session.output.lock().unwrap();
                if let Some(hub) = self.hub.lock().unwrap().upgrade() {
                    let event = json!({
                        "type": "pty.detached", "target": target, "reason": "session_stopped",
                    });
                    for client in output.subscribers.drain() {
                        hub.send_to_client(client, event.clone());
                    }
                }
                drop(output);
                session.stop();
                Some(session)
            })
            .collect()
    }

    pub(super) fn shutdown_all(&self) {
        let sessions = std::mem::take(&mut *self.sessions.lock().unwrap());
        for session in sessions.values() {
            session.stop();
        }
        for session in sessions.into_values() {
            session.join();
        }
    }

    fn spawn_session(&self, target: &str, spec: PtyLaunchSpec) -> Result<LivePtySession> {
        let pty_error = |err: &dyn std::fmt::Display| std::io::Error::other(err.to_string());
        let pair = native_pty_system()
            .openpty(PtySize {
                rows: 28,
                cols: 100,
                pixel_width: 0,
                pixel_height: 0,
            })
            .map_err(|err| pty_error(&err))?;

        let mut cmd = match spec.command {
            PtyCommand::Shell(command) => build_shell_command(command.as_deref()),
            PtyCommand::Program { program, args } => build_program_command(&program, &args)?,
        };
        cmd.cwd(strip_windows_verbatim(&spec.workdir));
        cmd.env("TERM", "xterm-256color");
        for (key, value) in &spec.env {
            cmd.env(key, value);
        }
        cmd.env_remove("GYUMU_LEASE_TOKEN");

        #[cfg(unix)]
        set_nonblocking(&*pair.master)?;
        let mut reader = pair
            .master
            .try_clone_reader()
            .map_err(|err| pty_error(&err))?;
        let mut pty_writer = pair.master.take_writer().map_err(|err| pty_error(&err))?;
        let mut child = pair
            .slave
            .spawn_command(cmd)
            .map_err(|err| pty_error(&err))?;
        drop(pair.slave);
        let master = Arc::new(Mutex::new(Some(pair.master)));
        let output = Arc::new(Mutex::new(PtyOutput::default()));
        let alive = Arc::new(AtomicBool::new(true));
        let accept_events = Arc::new(AtomicBool::new(true));
        let (writer, input) = mpsc::sync_channel::<PtyInput>(INPUT_QUEUE);
        let (stop, stopped) = mpsc::channel();

        let writer_alive = Arc::clone(&alive);
        let writer_thread = thread::spawn(move || {
            while writer_alive.load(Ordering::Acquire) {
                let input = match input.recv_timeout(PTY_POLL_INTERVAL) {
                    Ok(input) => input,
                    Err(mpsc::RecvTimeoutError::Timeout) => continue,
                    Err(mpsc::RecvTimeoutError::Disconnected) => break,
                };
                let deadline = input.confirmation.as_ref().map(|(deadline, _)| *deadline);
                let sent = write_pty(
                    &mut pty_writer,
                    input.data.as_bytes(),
                    &writer_alive,
                    deadline,
                );
                if let Some((_, confirmation)) = input.confirmation {
                    let _ = confirmation.send(sent);
                }
            }
        });

        let reader_output = Arc::clone(&output);
        let reader_alive = Arc::clone(&alive);
        let reader_target = target.to_owned();
        let hub = self.hub.lock().unwrap().clone();
        let reader_hub = hub.clone();
        let settings = Arc::clone(&self.settings);
        let reader_accept_events = Arc::clone(&accept_events);
        let reader_thread = thread::spawn(move || {
            let mut buf = [0u8; 4096];
            let mut sanitizer = TerminalOutput::default();
            let mut mask = SecretMask::new(std::env::var("GYUMU_LEASE_TOKEN").ok());
            #[cfg(unix)]
            let mut remaining_after_exit = RING_LIMIT;
            loop {
                match reader.read(&mut buf) {
                    Ok(0) => break,
                    Ok(count) => {
                        let (plain, sequences) = sanitizer.feed(&buf[..count]);
                        for seq in sequences {
                            let Some((protocol, payload)) = parse_osc_sequence(&seq) else {
                                continue;
                            };
                            if let Some(hub) = reader_hub.upgrade() {
                                if protocol == "osc7577" {
                                    if let Some(message) = decode_osc7577_chat_message(&payload) {
                                        let message = super::settings::display_text(message);
                                        {
                                            let output = reader_output.lock().unwrap();
                                            let event = json!({
                                                "type": "osc", "target": reader_target, "protocol": protocol,
                                                "payload": message,
                                            });
                                            for &client in &output.subscribers {
                                                hub.send_to_client(client, event.clone());
                                            }
                                        }
                                        let entry = {
                                            let settings = settings.lock().unwrap();
                                            if !reader_accept_events.load(Ordering::Acquire) {
                                                continue;
                                            }
                                            settings.record_osc7577_reply(&reader_target, message)
                                        };
                                        match entry {
                                            Ok(Some(entry)) => hub.broadcast(json!({
                                                "type": "chat.reply", "target": reader_target, "entry": entry,
                                            })),
                                            Ok(None) => {}
                                            Err(_) => tracing::warn!("Could not store OSC 7577 reply"),
                                        }
                                    }
                                } else {
                                    let payload = super::settings::display_text(payload);
                                    {
                                        let settings = settings.lock().unwrap();
                                        if !reader_accept_events.load(Ordering::Acquire) {
                                            continue;
                                        }
                                        if settings
                                            .record_osc7501_notification(
                                                &reader_target,
                                                payload.clone(),
                                            )
                                            .is_err()
                                        {
                                            tracing::warn!("Could not store OSC 7501 notification");
                                        }
                                    }
                                    hub.broadcast(json!({
                                        "type": "osc", "target": reader_target, "protocol": protocol,
                                        "payload": payload,
                                    }));
                                }
                            }
                        }
                        publish_output(
                            &reader_output,
                            &reader_hub,
                            &reader_target,
                            mask.feed(&plain),
                        );
                        #[cfg(unix)]
                        if !reader_alive.load(Ordering::Acquire) {
                            remaining_after_exit = remaining_after_exit.saturating_sub(count);
                            if remaining_after_exit == 0 {
                                break;
                            }
                        }
                    }
                    Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                        if !reader_alive.load(Ordering::Acquire) {
                            break;
                        }
                        thread::sleep(PTY_POLL_INTERVAL);
                    }
                    Err(_) => break,
                }
            }
            let text = mask.feed(&sanitizer.finish()) + &mask.finish();
            publish_output(&reader_output, &reader_hub, &reader_target, text);
        });

        let worker_master = Arc::clone(&master);
        let worker_alive = Arc::clone(&alive);
        let worker_output = Arc::clone(&output);
        let target = target.to_owned();
        let worker = thread::spawn(move || {
            loop {
                if !matches!(child.try_wait(), Ok(None)) {
                    break;
                }
                if stopped.recv_timeout(PTY_POLL_INTERVAL) != Err(mpsc::RecvTimeoutError::Timeout) {
                    let _ = child.kill();
                    break;
                }
            }
            let _ = child.wait();
            worker_alive.store(false, Ordering::Release);
            // ConPTY closes its pipes while the reader is still draining them.
            let master = worker_master.lock().unwrap().take();
            drop(master);
            let _ = writer_thread.join();
            let _ = reader_thread.join();
            let mut output = worker_output.lock().unwrap();
            output.exited = true;
            if let Some(hub) = hub.upgrade() {
                let event = json!({ "type": "pty.exit", "target": target });
                for client in output.subscribers.drain() {
                    hub.send_to_client(client, event.clone());
                }
            }
        });
        Ok(LivePtySession {
            master,
            writer,
            output,
            alive,
            accept_events,
            stop,
            worker,
        })
    }
}

impl PtyBridge for PortablePtyHub {
    fn attach(&self, client: Uuid, target: &str) -> Result<()> {
        // Status changes and PTY registration both take Settings before sessions.
        let settings = self.settings.lock().unwrap();
        let mut retired = Vec::new();
        self.ensure_running(&settings, target, &mut retired)?;
        let sessions = self.sessions.lock().unwrap();
        let mut output = sessions[target].output.lock().unwrap();
        if !output.exited {
            output.subscribers.insert(client);
        }
        if let Some(hub) = self.hub.lock().unwrap().upgrade() {
            if !output.ring.is_empty() {
                hub.send_to_client(
                    client,
                    json!({
                        "type": "pty.out", "target": target, "data": output.ring, "snapshot": true,
                    }),
                );
            }
            if output.exited {
                hub.send_to_client(client, json!({ "type": "pty.exit", "target": target }));
            }
        }
        drop(output);
        drop(sessions);
        drop(settings);
        for session in retired {
            session.join();
        }
        Ok(())
    }

    fn detach(&self, client: Uuid, target: &str) {
        if let Some(session) = self.sessions.lock().unwrap().get(target) {
            session.output.lock().unwrap().subscribers.remove(&client);
        }
    }

    fn input(&self, client: Uuid, target: &str, data: &str) -> Result<()> {
        self.input_sender(Some(client), target)?
            .try_send(PtyInput {
                data: data.to_owned(),
                confirmation: None,
            })
            .map_err(|_| GyumuError::Conflict("PTY input queue unavailable.".into()))
    }

    fn resize(&self, client: Uuid, target: &str, cols: u16, rows: u16) -> Result<()> {
        let master = {
            let sessions = self.sessions.lock().unwrap();
            let session = sessions
                .get(target)
                .filter(|session| session.output.lock().unwrap().subscribers.contains(&client))
                .ok_or_else(|| GyumuError::NotFound(format!("PTY session '{target}'")))?;
            Arc::clone(&session.master)
        };
        let master = master.lock().unwrap();
        let master = master
            .as_ref()
            .ok_or_else(|| GyumuError::NotFound(format!("PTY session '{target}'")))?;
        master
            .resize(PtySize {
                rows,
                cols,
                pixel_width: 0,
                pixel_height: 0,
            })
            .map_err(|err| std::io::Error::other(err.to_string()).into())
    }
}

#[cfg(unix)]
fn set_nonblocking(master: &dyn MasterPty) -> std::io::Result<()> {
    let fd = master
        .as_raw_fd()
        .ok_or_else(|| std::io::Error::other("PTY file descriptor unavailable"))?;
    // The cloned reader and writer share the master's open file description.
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    if flags == -1 || unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } == -1 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

fn write_pty(
    writer: &mut impl Write,
    mut data: &[u8],
    alive: &AtomicBool,
    deadline: Option<Instant>,
) -> bool {
    while !data.is_empty() {
        if !alive.load(Ordering::Acquire)
            || deadline.is_some_and(|deadline| Instant::now() >= deadline)
        {
            return false;
        }
        match writer.write(data) {
            Ok(0) => return false,
            Ok(count) => data = &data[count..],
            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => {}
            Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                thread::sleep(PTY_POLL_INTERVAL)
            }
            Err(_) => return false,
        }
    }
    writer.flush().is_ok()
}

fn publish_output(output: &Mutex<PtyOutput>, hub: &Weak<WsHub>, target: &str, text: String) {
    if text.is_empty() {
        return;
    }
    let mut output = output.lock().unwrap();
    output.ring.push_str(&text);
    if output.ring.len() > RING_LIMIT {
        let start = output
            .ring
            .ceil_char_boundary(output.ring.len() - RING_LIMIT);
        output.ring.drain(..start);
    }
    if let Some(hub) = hub.upgrade() {
        let event = json!({ "type": "pty.out", "target": target, "data": text });
        for &client in &output.subscribers {
            hub.send_to_client(client, event.clone());
        }
    }
}

pub(super) fn strip_windows_verbatim(path: &std::path::Path) -> PathBuf {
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

fn build_program_command(program: &str, args: &[String]) -> Result<CommandBuilder> {
    #[cfg(windows)]
    if std::path::Path::new(program)
        .extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case("cmd") || ext.eq_ignore_ascii_case("bat"))
    {
        if let Some((node, entry)) = npm_shim_entry(std::path::Path::new(program)) {
            let mut command = CommandBuilder::new(node);
            command.arg(entry);
            command.args(args);
            return Ok(command);
        }
        let command_interpreter = std::env::var_os("SystemRoot")
            .map(PathBuf::from)
            .map_or_else(
                || PathBuf::from("cmd.exe"),
                |root| root.join("System32").join("cmd.exe"),
            );
        let mut command = CommandBuilder::new(command_interpreter);
        command.args(["/D", "/V:ON", "/C", "!GYUMU_PTY_WRAPPER!"]);
        let mut invocation = quote_windows_arg(program)?;
        // npm-style wrappers forward %*. Expand each value only after cmd has parsed
        // the wrapper's command line, so context text cannot become shell syntax.
        for (index, arg) in args.iter().enumerate() {
            let key = format!("GYUMU_PTY_ARG_{index}");
            command.env(&key, quote_windows_arg(arg)?);
            invocation.push_str(&format!(" !{key}!"));
        }
        command.env("GYUMU_PTY_WRAPPER", invocation);
        return Ok(command);
    }
    if program.contains('\0') || args.iter().any(|arg| arg.contains('\0')) {
        return Err(GyumuError::InvalidArgument(
            "Invalid provider command argument.".into(),
        ));
    }
    let mut command = CommandBuilder::new(program);
    command.args(args);
    Ok(command)
}

#[cfg(windows)]
fn npm_shim_entry(wrapper: &std::path::Path) -> Option<(PathBuf, PathBuf)> {
    // A standard npm shim invokes node with one package entry point and forwards %*.
    // Resolve that entry directly to avoid cmd's smaller command-line limit.
    let text = std::fs::read_to_string(wrapper).ok()?;
    let entry = text.lines().find_map(|line| {
        let target = line
            .strip_prefix("endLocal & goto #_undefined_# 2>NUL || title %COMSPEC% & \"%_prog%\"")?;
        target
            .trim()
            .strip_prefix("\"%dp0%\\node_modules\\")?
            .strip_suffix("\" %*")
    })?;
    let relative = std::path::Path::new(entry);
    if !relative
        .components()
        .all(|part| matches!(part, std::path::Component::Normal(_)))
    {
        return None;
    }
    let directory = wrapper.parent()?;
    let entry = directory.join("node_modules").join(relative);
    if !entry.is_file() {
        return None;
    }
    let local_node = directory.join("node.exe");
    let node = if local_node.is_file() {
        local_node
    } else {
        PathBuf::from(crate::provider::which_binary("node")?)
    };
    Some((node, entry))
}

#[cfg(windows)]
fn quote_windows_arg(arg: &str) -> Result<String> {
    if arg.contains('\0') {
        return Err(GyumuError::InvalidArgument(
            "Invalid provider command argument.".into(),
        ));
    }
    let mut quoted = String::from("\"");
    let mut backslashes = 0;
    for ch in arg.chars() {
        if ch == '\\' {
            backslashes += 1;
            continue;
        }
        quoted.extend(std::iter::repeat_n(
            '\\',
            if ch == '"' {
                backslashes * 2 + 1
            } else {
                backslashes
            },
        ));
        quoted.push(ch);
        backslashes = 0;
    }
    quoted.extend(std::iter::repeat_n('\\', backslashes * 2));
    quoted.push('"');
    Ok(quoted)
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

#[derive(Default)]
enum EscapeState {
    #[default]
    Text,
    Esc,
    Intermediate,
    Csi,
    ControlString {
        osc: bool,
        escaped: bool,
    },
}

#[derive(Default)]
struct TerminalOutput {
    state: EscapeState,
    utf8: Vec<u8>,
    osc: Vec<u8>,
}

impl TerminalOutput {
    fn feed(&mut self, bytes: &[u8]) -> (String, Vec<Vec<u8>>) {
        let mut sequences = Vec::new();
        for &byte in bytes {
            match self.state {
                EscapeState::Text => match byte {
                    0x1b => self.state = EscapeState::Esc,
                    b'\n' | b'\t' | 0x20..=0x7e | 0x80..=0xff => self.utf8.push(byte),
                    _ => {}
                },
                EscapeState::Esc => match byte {
                    b'[' => self.state = EscapeState::Csi,
                    b']' | b'P' | b'_' | b'^' | b'X' => {
                        self.osc.clear();
                        self.osc.extend_from_slice(b"\x1b]");
                        self.state = EscapeState::ControlString {
                            osc: byte == b']',
                            escaped: false,
                        };
                    }
                    0x20..=0x2f => self.state = EscapeState::Intermediate,
                    0x1b => {}
                    _ => self.state = EscapeState::Text,
                },
                EscapeState::Intermediate | EscapeState::Csi => {
                    let final_byte = if matches!(self.state, EscapeState::Csi) {
                        0x40
                    } else {
                        0x30
                    };
                    if (final_byte..=0x7e).contains(&byte) {
                        self.state = EscapeState::Text;
                    } else if byte == 0x1b {
                        self.state = EscapeState::Esc;
                    }
                }
                EscapeState::ControlString { osc, escaped } => {
                    if (osc && byte == 0x07) || (escaped && byte == b'\\') {
                        if osc && !self.osc.is_empty() {
                            if byte == b'\\' {
                                self.osc.push(0x1b);
                            }
                            self.osc.push(byte);
                            sequences.push(std::mem::take(&mut self.osc));
                        }
                        self.state = EscapeState::Text;
                    } else {
                        if osc && !self.osc.is_empty() {
                            if escaped || self.osc.len() == 64 * 1024 {
                                self.osc.clear();
                            } else if byte != 0x1b {
                                self.osc.push(byte);
                            }
                        }
                        self.state = EscapeState::ControlString {
                            osc,
                            escaped: byte == 0x1b && (osc || !escaped),
                        };
                    }
                }
            }
        }
        let mut text = String::new();
        let mut remaining = self.utf8.as_slice();
        while !remaining.is_empty() {
            match std::str::from_utf8(remaining) {
                Ok(valid) => {
                    text.push_str(valid);
                    remaining = &[];
                }
                Err(error) => {
                    let (valid, invalid) = remaining.split_at(error.valid_up_to());
                    text.push_str(std::str::from_utf8(valid).unwrap());
                    remaining = invalid;
                    let Some(len) = error.error_len() else { break };
                    text.push('\u{fffd}');
                    remaining = &invalid[len..];
                }
            }
        }
        let consumed = self.utf8.len() - remaining.len();
        self.utf8.drain(..consumed);
        (text, sequences)
    }

    fn finish(&mut self) -> String {
        String::from_utf8_lossy(&std::mem::take(&mut self.utf8)).into_owned()
    }
}

const SECRET_PREFIXES: &[&str] = &[
    "GYUMU_LEASE_TOKEN=",
    "sk-proj-",
    "sk-ant-",
    "ghp_",
    "gho_",
    "github_pat_",
    "AIzaSy",
    "AKIA",
    "xoxb-",
    "xoxp-",
    "Bearer ",
    "bearer ",
];

struct SecretMask {
    lease: Option<String>,
    pending: String,
    masking: bool,
    word_boundary: bool,
}

impl SecretMask {
    fn new(lease: Option<String>) -> Self {
        Self {
            lease: lease.filter(|token| !token.is_empty()),
            pending: String::new(),
            masking: false,
            word_boundary: true,
        }
    }

    fn feed(&mut self, text: &str) -> String {
        let mut redacted = String::new();
        for ch in text.chars() {
            if self.masking {
                if ch.is_whitespace()
                    || matches!(ch, '"' | '\'' | ',' | ';' | ')' | '(' | '<' | '>')
                {
                    self.masking = false;
                } else {
                    continue;
                }
            }
            self.pending.push(ch);
            while !self.pending.is_empty() {
                let exact = self.lease.as_deref() == Some(&self.pending);
                let prefix = SECRET_PREFIXES.contains(&self.pending.as_str())
                    || (self.word_boundary && self.pending == "sk-");
                if exact || prefix {
                    redacted.push_str("[hidden credential-like value]");
                    self.pending.clear();
                    self.masking = prefix;
                    self.word_boundary = false;
                } else if self
                    .lease
                    .as_ref()
                    .is_some_and(|lease| lease.starts_with(&self.pending))
                    || SECRET_PREFIXES
                        .iter()
                        .any(|prefix| prefix.starts_with(&self.pending))
                    || (self.word_boundary && "sk-".starts_with(&self.pending))
                {
                    break;
                } else {
                    let first = self.pending.chars().next().unwrap();
                    redacted.push(first);
                    self.pending.drain(..first.len_utf8());
                    self.word_boundary = !first.is_alphanumeric() && first != '_';
                }
            }
        }
        redacted
    }

    fn finish(&mut self) -> String {
        std::mem::take(&mut self.pending)
    }
}

#[cfg(test)]
mod tests {
    use super::{SecretMask, TerminalOutput, decode_osc7577_chat_message, parse_osc_sequence};

    #[test]
    fn preserves_utf8_and_control_sequences_at_every_read_boundary() {
        let input = "あ\x1b[31mい\x1b(B\x1b]0;secret title\x07\x1b]7577;応答\x1b\\\x1bPconcealed\x1b\\\r\nう";
        for split in 0..=input.len() {
            let mut output = TerminalOutput::default();
            let (left, mut sequences) = output.feed(&input.as_bytes()[..split]);
            let (right, trailing) = output.feed(&input.as_bytes()[split..]);
            assert_eq!(left + &right + &output.finish(), "あい\nう", "{split}");
            sequences.extend(trailing);
            assert_eq!(sequences.len(), 2, "{split}");
            assert_eq!(parse_osc_sequence(&sequences[0]), None);
            assert_eq!(
                parse_osc_sequence(&sequences[1]),
                Some(("osc7577", "応答".into()))
            );
        }
    }

    #[test]
    fn masks_terminal_secrets_split_across_reads_and_ansi_sequences() {
        let input = b"before sk-\x1b[32mproj-fake-token ghp_fake gho_fake lease-fixture GYUMU_LEASE_TOKEN=another after";
        let hidden = "[hidden credential-like value]";
        for split in 0..=input.len() {
            let mut output = TerminalOutput::default();
            let mut mask = SecretMask::new(Some("lease-fixture".into()));
            let left = mask.feed(&output.feed(&input[..split]).0);
            let right = mask.feed(&output.feed(&input[split..]).0);
            assert_eq!(
                left + &right + &mask.finish(),
                format!("before {hidden} {hidden} {hidden} {hidden} {hidden} after"),
                "{split}"
            );
        }
    }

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
