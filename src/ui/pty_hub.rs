use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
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
use crate::terminal::osc7501::OscBypassExtractor;

use super::BASE64;
use super::pty_tmux::PtyTmux;
use super::settings::{SessionStatus, Settings, display_text};
use super::shells::{self, Shell};
use super::ws::WsHub;

const RING_LIMIT: usize = 64 * 1024;

#[derive(Debug, Clone)]
pub(super) struct PtyLaunchSpec {
    pub(super) workdir: PathBuf,
    pub(super) command: PtyCommand,
    pub(super) shell: Option<String>,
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
const CHAT_STARTUP_TIMEOUT: Duration = Duration::from_secs(2);
const CHAT_SUBMIT_DELAY: Duration = Duration::from_millis(100);
const PTY_POLL_INTERVAL: Duration = Duration::from_millis(20);
const OSC_7501_CAPABILITIES: &str =
    "\x1b]7501;?:states=idle,working,done,blocked,error:kinds=permission,question,auth";

struct PtyInput {
    data: String,
    confirmation: Option<(Instant, mpsc::Sender<bool>)>,
}

struct PtyOutput {
    stream_id: String,
    ring: VecDeque<String>,
    ring_bytes: usize,
    ring_start: usize,
    offset: usize,
    subscribers: HashSet<Uuid>,
    exited: bool,
}

impl Default for PtyOutput {
    fn default() -> Self {
        Self {
            stream_id: Uuid::new_v4().simple().to_string(),
            ring: VecDeque::new(),
            ring_bytes: 0,
            ring_start: 0,
            offset: 0,
            subscribers: HashSet::new(),
            exited: false,
        }
    }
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
    tmux: Option<PtyTmux>,
    tmux_targets: Mutex<HashSet<String>>,
    shells: Vec<Shell>,
    pub(super) usage: Arc<super::usage::UsageHub>,
}

impl PortablePtyHub {
    pub(super) fn new(settings: Arc<Mutex<Settings>>) -> Self {
        let tmux = PtyTmux::detect(&settings.lock().unwrap().project);
        let targets = tmux
            .as_ref()
            .and_then(|backend| backend.targets().ok())
            .unwrap_or_default();
        let shells = shells::detect(tmux.is_some());
        Self {
            tmux,
            tmux_targets: Mutex::new(targets.into_iter().collect()),
            shells,
            settings,
            hub: Mutex::new(Weak::new()),
            sessions: Mutex::new(HashMap::new()),
            usage: Arc::default(),
        }
    }

    pub(super) fn shells(&self) -> Value {
        json!({"default": shells::default_id(&self.shells), "shells": self.shells})
    }

    pub(super) fn has_tmux_target(&self, target: &str) -> bool {
        self.tmux_targets.lock().unwrap().contains(target)
    }

    pub(super) fn persistent_targets(&self) -> Vec<String> {
        let mut targets: Vec<_> = self.tmux_targets.lock().unwrap().iter().cloned().collect();
        targets.sort();
        targets
    }

    pub(super) fn running_targets(&self) -> HashSet<String> {
        let native = self
            .sessions
            .lock()
            .unwrap()
            .iter()
            .filter(|(_, session)| session.alive.load(Ordering::Acquire))
            .map(|(target, _)| target.clone())
            .collect::<HashSet<_>>();
        let has_persistent = !self.tmux_targets.lock().unwrap().is_empty();
        if has_persistent
            && let Some(tmux) = &self.tmux
            && let Ok(persistent) = tmux.running_targets()
        {
            return native.into_iter().chain(persistent).collect();
        }
        native
    }

    pub(super) fn counts(&self) -> (usize, usize) {
        let sessions = self.sessions.lock().unwrap();
        let active = sessions
            .values()
            .filter(|session| session.alive.load(Ordering::Acquire))
            .count();
        (active, self.tmux_targets.lock().unwrap().len())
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
        let deadline = Instant::now() + CHAT_STARTUP_TIMEOUT + CHAT_WRITE_TIMEOUT;
        writer
            .try_send(PtyInput {
                data: message.to_owned(),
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
        if let Some(previous) = sessions.insert(target.to_owned(), session) {
            previous.stop();
            retired.push(previous);
        }
        if target == crate::profile::SECRETARY_ID {
            match settings.secretary_pty_started() {
                Ok(true) => {
                    if let Some(hub) = self.hub.lock().unwrap().upgrade() {
                        hub.broadcast(json!({
                            "type": "status.changed", "target": target,
                            "status": SessionStatus::Idle, "source": "start",
                        }));
                    }
                }
                Ok(false) => {}
                Err(_) => tracing::warn!("Could not store secretary PTY startup status"),
            }
        }
        Ok(())
    }

    pub(super) fn remove_stopped(&self, live_ids: &HashSet<String>) -> Result<Vec<LivePtySession>> {
        let mut sessions = self.sessions.lock().unwrap();
        let mut persistent = self.tmux_targets.lock().unwrap();
        if let Some(tmux) = &self.tmux {
            for target in persistent.clone().difference(live_ids) {
                tmux.stop(target)?;
                persistent.remove(target);
            }
        }
        let stopped: Vec<_> = sessions
            .keys()
            .filter(|target| {
                let marker = if target.starts_with("editor:") {
                    target
                        .rsplit_once(':')
                        .map_or(target.as_str(), |(marker, _)| marker)
                } else {
                    target.as_str()
                };
                !live_ids.contains(marker)
            })
            .cloned()
            .collect();
        Ok(stopped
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
            .collect())
    }

    pub(super) fn stop_background(&self) -> Result<()> {
        if let Some(tmux) = &self.tmux {
            tmux.stop_all()?;
            self.tmux_targets.lock().unwrap().clear();
        }
        Ok(())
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

    pub(super) fn start_editor(
        &self,
        team: &str,
        workdir: PathBuf,
        file: PathBuf,
    ) -> Result<String> {
        use sha2::{Digest, Sha256};
        let program = super::lsp::micro()
            .ok_or_else(|| GyumuError::Unsupported("micro is unavailable".into()))?;
        let target = format!(
            "editor:{team}:{}",
            hex::encode(Sha256::digest(file.as_os_str().as_encoded_bytes(),))
        );
        let previous = {
            let mut sessions = self.sessions.lock().unwrap();
            if super::shutdown::Shutdown.requested() {
                return Err(GyumuError::Unsupported("Server is stopping".into()));
            }
            if sessions
                .get(&target)
                .is_some_and(|session| session.alive.load(Ordering::Acquire))
            {
                return Ok(target);
            }
            let spec = PtyLaunchSpec {
                workdir,
                command: PtyCommand::Program {
                    program: program.to_string_lossy().into_owned(),
                    args: vec![strip_windows_verbatim(&file).to_string_lossy().into_owned()],
                },
                shell: None,
                env: BTreeMap::new(),
            };
            let session = self.spawn_session(&target, spec)?;
            sessions.insert(target.clone(), session)
        };
        if let Some(previous) = previous {
            previous.join();
        }
        Ok(target)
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

        let shell_id = spec
            .shell
            .as_deref()
            .unwrap_or_else(|| shells::default_id(&self.shells));
        let shell = self
            .shells
            .iter()
            .find(|shell| shell.id == shell_id)
            .ok_or_else(|| {
                GyumuError::InvalidArgument(format!(
                    "Shell '{shell_id}' is unavailable on this host."
                ))
            })?;
        let editor = target.starts_with("editor:");
        let tmux = self
            .tmux
            .as_ref()
            .filter(|_| shell.persistent_tmux && !editor);
        let (mut cmd, gate) = if let Some(tmux) = tmux {
            let (command, gate) = tmux.setup_attach(target, &spec, posix_launch(&spec, shell))?;
            self.tmux_targets.lock().unwrap().insert(target.into());
            (command, gate)
        } else if editor && let PtyCommand::Program { program, args } = &spec.command {
            (build_program_command(program, args)?, None)
        } else {
            (native_launch(&spec, shell)?, None)
        };
        cmd.cwd(strip_windows_verbatim(&spec.workdir));
        cmd.env("TERM", "xterm-256color");
        if tmux.is_none() && shell.id != "wsl" {
            for (key, value) in &spec.env {
                cmd.env(key, value);
            }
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
        let ready = Arc::new(AtomicBool::new(false));
        let startup_deadline = Instant::now() + CHAT_STARTUP_TIMEOUT;
        let accept_events = Arc::new(AtomicBool::new(true));
        let (writer, input) = mpsc::sync_channel::<PtyInput>(INPUT_QUEUE);
        // Replies share the writer but have their own queue so full user input cannot drop a reply.
        let (reply, replies) = mpsc::channel::<String>();
        let (stop, stopped) = mpsc::channel();

        let reply_tmux = tmux.cloned();
        let reply_target = target.to_owned();
        let writer_alive = Arc::clone(&alive);
        let writer_ready = Arc::clone(&ready);
        let writer_thread = thread::spawn(move || {
            while writer_alive.load(Ordering::Acquire) {
                while let Ok(reply) = replies.try_recv() {
                    if let Some(tmux) = &reply_tmux {
                        tmux.reply(&reply_target, reply.as_bytes());
                        continue;
                    }
                    #[cfg(windows)]
                    let reply = conpty_literal_input(&reply);
                    write_pty(&mut pty_writer, reply.as_bytes(), &writer_alive, None);
                }
                let input = match input.recv_timeout(PTY_POLL_INTERVAL) {
                    Ok(input) => input,
                    Err(mpsc::RecvTimeoutError::Timeout) => continue,
                    Err(mpsc::RecvTimeoutError::Disconnected) => break,
                };
                let deadline = input.confirmation.as_ref().map(|(deadline, _)| *deadline);
                if let Some((_, confirmation)) = input.confirmation {
                    while writer_alive.load(Ordering::Acquire)
                        && !writer_ready.load(Ordering::Acquire)
                        && Instant::now() < startup_deadline
                    {
                        thread::sleep(PTY_POLL_INTERVAL);
                    }
                    let sent = submit_chat(&mut pty_writer, &input.data, &writer_alive, deadline);
                    let _ = confirmation.send(sent);
                } else {
                    write_pty(&mut pty_writer, input.data.as_bytes(), &writer_alive, None);
                }
            }
        });

        let reader_output = Arc::clone(&output);
        let reader_alive = Arc::clone(&alive);
        let reader_target = target.to_owned();
        let hub = self.hub.lock().unwrap().clone();
        let reader_hub = hub.clone();
        let settings = Arc::clone(&self.settings);
        let reader_settings = Arc::clone(&settings);
        let reader_accept_events = Arc::clone(&accept_events);
        let reader_usage = Arc::clone(&self.usage);
        let provider = spec.env.get("GYUMU_PROVIDER").cloned();
        let reader_thread = thread::spawn(move || {
            let mut buf = [0u8; 4096];
            let mut terminal = TerminalOutput::new(std::env::var("GYUMU_LEASE_TOKEN").ok());
            let mut quota = super::usage::PtyObserver::default();
            #[cfg(unix)]
            let mut remaining_after_exit = RING_LIMIT;
            loop {
                match reader.read(&mut buf) {
                    Ok(0) => break,
                    Ok(count) => {
                        let (text, mut sequences) = terminal.feed(&buf[..count]);
                        if let Some(provider) = &provider {
                            quota.feed(&reader_usage, provider, &text);
                        }
                        // ConPTY may emit VT initialization before the program emits text or OSC.
                        // Mark readiness before recording OSC, which can need the Settings lock.
                        if terminal.has_text || !sequences.is_empty() {
                            ready.store(true, Ordering::Release);
                        }
                        sequences.retain(|seq| !queue_osc7501_reply(&reply, seq));
                        for seq in sequences {
                            let Some((protocol, payload)) = osc_bypass_payload(&seq) else {
                                continue;
                            };
                            if let Some(hub) = reader_hub.upgrade() {
                                if protocol == "osc7577" {
                                    if let Some(message) = decode_osc7577_chat_message(payload) {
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
                                            let settings = reader_settings.lock().unwrap();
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
                                    if payload.starts_with("?:") {
                                        continue;
                                    }
                                    let (status, detail) = parse_osc7501(payload);
                                    let payload = display_text(payload.to_owned());
                                    let settings = reader_settings.lock().unwrap();
                                    if !reader_accept_events.load(Ordering::Acquire) {
                                        continue;
                                    }
                                    match settings.record_osc7501(
                                        &reader_target,
                                        payload.clone(),
                                        status,
                                        detail.clone(),
                                    ) {
                                        Ok(true) => hub.broadcast(json!({
                                            "type": "status.changed", "target": reader_target,
                                            "status": status, "source": "osc7501",
                                        })),
                                        Ok(false) => {}
                                        Err(_) => tracing::warn!("Could not store OSC 7501 state"),
                                    }
                                    hub.broadcast(json!({
                                        "type": "osc", "target": reader_target, "protocol": protocol,
                                        "payload": payload, "detail": detail,
                                    }));
                                }
                            }
                        }
                        publish_output(&reader_output, &reader_hub, &reader_target, text);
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
            let text = terminal.finish();
            if let Some(provider) = &provider {
                quota.feed(&reader_usage, provider, &text);
            }
            publish_output(&reader_output, &reader_hub, &reader_target, text);
        });

        let worker_master = Arc::clone(&master);
        let worker_alive = Arc::clone(&alive);
        let worker_output = Arc::clone(&output);
        let accept_worker_events = Arc::clone(&accept_events);
        let target_for_launch = target.to_owned();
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
            {
                let settings = settings.lock().unwrap();
                if accept_worker_events.load(Ordering::Acquire) {
                    match settings.pty_exited(&target) {
                        Ok(true) => {
                            if let Some(hub) = hub.upgrade() {
                                hub.broadcast(json!({
                                    "type": "status.changed", "target": target,
                                    "status": SessionStatus::Stopped, "source": "exit",
                                }));
                            }
                        }
                        Ok(false) => {}
                        Err(_) => tracing::warn!("Could not store PTY exit status"),
                    }
                }
            }
            let mut output = worker_output.lock().unwrap();
            output.exited = true;
            if let Some(hub) = hub.upgrade() {
                let event = json!({ "type": "pty.exit", "target": target });
                for client in output.subscribers.drain() {
                    hub.send_to_client(client, event.clone());
                }
            }
        });
        if let Some((tmux, gate)) = tmux.zip(gate) {
            tmux.release_start(&target_for_launch, &gate);
        }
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
            let snapshot: String = output.ring.iter().map(String::as_str).collect();
            hub.send_to_client(
                client,
                json!({
                    "type": "pty.out", "target": target, "data": snapshot, "snapshot": true,
                    "stream_id": output.stream_id, "offset": output.ring_start,
                }),
            );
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

fn submit_chat(
    writer: &mut impl Write,
    message: &str,
    alive: &AtomicBool,
    deadline: Option<Instant>,
) -> bool {
    if !write_pty(writer, message.as_bytes(), alive, deadline) {
        return false;
    }
    thread::sleep(CHAT_SUBMIT_DELAY);
    write_pty(writer, b"\r", alive, deadline)
}

fn publish_output(output: &Mutex<PtyOutput>, hub: &Weak<WsHub>, target: &str, text: String) {
    if text.is_empty() {
        return;
    }
    let mut output = output.lock().unwrap();
    if let Some(hub) = hub.upgrade() {
        let event = json!({
            "type": "pty.out", "target": target, "data": text,
            "stream_id": output.stream_id, "offset": output.offset,
        });
        for &client in &output.subscribers {
            hub.send_to_client(client, event.clone());
        }
    }
    // Replay offsets count UTF-16 code units so the browser can slice at the same boundary.
    // Each chunk ends at a UTF-8 and escape sequence boundary.
    output.offset += text.encode_utf16().count();
    output.ring_bytes += text.len();
    output.ring.push_back(text);
    while output.ring_bytes > RING_LIMIT {
        let discarded = output.ring.pop_front().unwrap();
        output.ring_bytes -= discarded.len();
        output.ring_start += discarded.encode_utf16().count();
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
        let interpreter = shells::executable("cmd.exe").unwrap_or_else(|| PathBuf::from("cmd.exe"));
        return cmd_program(&interpreter, program, args);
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
fn cmd_program(
    interpreter: &std::path::Path,
    program: &str,
    args: &[String],
) -> Result<CommandBuilder> {
    let mut command = CommandBuilder::new(interpreter);
    command.args(["/D", "/V:ON", "/C", "!GYUMU_PTY_WRAPPER!"]);
    let mut invocation = quote_windows_arg(program)?;
    // Expand each value after cmd has parsed the wrapper's command line.
    for (index, arg) in args.iter().enumerate() {
        let key = format!("GYUMU_PTY_ARG_{index}");
        command.env(&key, quote_windows_arg(arg)?);
        invocation.push_str(&format!(" !{key}!"));
    }
    command.env("GYUMU_PTY_WRAPPER", invocation);
    Ok(command)
}

#[cfg(windows)]
pub(super) fn npm_shim_entry(wrapper: &std::path::Path) -> Option<(PathBuf, PathBuf)> {
    // A standard npm shim invokes node with one package entry point and forwards %*.
    // Resolve that entry directly to avoid cmd's smaller command-line limit.
    if !wrapper
        .extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case("cmd") || ext.eq_ignore_ascii_case("bat"))
    {
        return None;
    }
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

fn posix_launch(spec: &PtyLaunchSpec, shell: &Shell) -> String {
    use crate::terminal::tmux::shell_quote;
    match &spec.command {
        PtyCommand::Shell(line) if shell.id == "wsl" => {
            shells::wsl_shell_line(line.as_deref().filter(|line| !line.trim().is_empty()))
        }
        PtyCommand::Shell(line) => {
            let cmd = shells::shell_command(shell, line.as_deref());
            let argv = cmd
                .get_argv()
                .iter()
                .map(|arg| shell_quote(&arg.to_string_lossy()));
            format!("exec {}", argv.collect::<Vec<_>>().join(" "))
        }
        PtyCommand::Program { program, args } => {
            let argv = std::iter::once(program)
                .chain(args)
                .map(|arg| {
                    let path = (shell.id == "wsl")
                        .then(|| shells::windows_to_wsl(arg))
                        .flatten();
                    shell_quote(path.as_deref().unwrap_or(arg))
                })
                .collect::<Vec<_>>()
                .join(" ");
            if shell.id == "wsl" {
                shells::wsl_shell_line(Some(&format!("exec {argv}")))
            } else if spec.shell.is_some() {
                format!(
                    "exec {} -lc {}",
                    shell_quote(&shell.program.to_string_lossy()),
                    shell_quote(&format!("exec {argv}"))
                )
            } else {
                format!("exec {argv}")
            }
        }
    }
}

fn native_launch(spec: &PtyLaunchSpec, shell: &Shell) -> Result<CommandBuilder> {
    if shell.id == "wsl" {
        use crate::terminal::tmux::shell_quote;
        let workdir = shells::windows_to_wsl(&spec.workdir.to_string_lossy()).ok_or_else(|| {
            GyumuError::InvalidArgument("WSL requires a drive-mounted Windows path.".into())
        })?;
        let line = posix_launch(spec, shell);
        let mut cmd = CommandBuilder::new(&shell.program);
        cmd.args(["--cd", &workdir, "--", "sh", "-c"]);
        let env = spec
            .env
            .iter()
            .filter(|(key, _)| key.as_str() != "PATH")
            .map(|(key, value)| {
                let path = key
                    .starts_with("GYUMU_")
                    .then(|| shells::windows_to_wsl(value))
                    .flatten();
                shell_quote(&format!("{key}={}", path.as_deref().unwrap_or(value)))
            })
            .collect::<Vec<_>>()
            .join(" ");
        cmd.arg(format!("exec env {env} sh -c {}", shell_quote(&line)));
        return Ok(cmd);
    }
    match &spec.command {
        PtyCommand::Shell(line) => Ok(shells::shell_command(shell, line.as_deref())),
        PtyCommand::Program { .. } if cfg!(unix) && spec.shell.is_some() => {
            let mut cmd = CommandBuilder::new("/bin/sh");
            cmd.args(["-c", &posix_launch(spec, shell)]);
            Ok(cmd)
        }
        #[cfg(windows)]
        PtyCommand::Program { program, args } if shell.id == "cmd" && spec.shell.is_some() => {
            let path = std::path::Path::new(program);
            if let Some((node, entry)) = npm_shim_entry(path) {
                let mut argv = Vec::with_capacity(args.len() + 1);
                argv.push(entry.to_string_lossy().into_owned());
                argv.extend_from_slice(args);
                cmd_program(&shell.program, &node.to_string_lossy(), &argv)
            } else {
                cmd_program(&shell.program, program, args)
            }
        }
        PtyCommand::Program { program, args }
            if spec.shell.is_some() && matches!(shell.id, "pwsh" | "powershell") =>
        {
            let quote = |text: &str| format!("'{}'", text.replace('\'', "''"));
            let arguments = args
                .iter()
                .map(|arg| quote(arg))
                .collect::<Vec<_>>()
                .join(" ");
            let script = format!("& {} {arguments}; exit $LASTEXITCODE", quote(program));
            let encoded = super::encode_base64(
                &script
                    .encode_utf16()
                    .flat_map(u16::to_le_bytes)
                    .collect::<Vec<_>>(),
            );
            let mut cmd = CommandBuilder::new(&shell.program);
            cmd.args(["-NoLogo", "-EncodedCommand", &encoded]);
            Ok(cmd)
        }
        PtyCommand::Program { program, args } => build_program_command(program, args),
    }
}

fn osc_bypass_payload(seq: &str) -> Option<(&'static str, &str)> {
    let inner = seq.strip_prefix("\x1b]")?;
    let trimmed = inner
        .strip_suffix("\x1b\\")
        .or_else(|| inner.strip_suffix('\x07'))?;
    if let Some(payload) = trimmed.strip_prefix("7501;") {
        Some(("osc7501", payload))
    } else {
        trimmed
            .strip_prefix("7577;")
            .map(|payload| ("osc7577", payload))
    }
}

pub(crate) fn osc7501_capabilities(seq: &str) -> Option<String> {
    if osc_bypass_payload(seq) != Some(("osc7501", "?")) {
        return None;
    }
    let terminator = if seq.ends_with('\x07') {
        "\x07"
    } else {
        "\x1b\\"
    };
    Some(format!("{OSC_7501_CAPABILITIES}{terminator}"))
}

fn queue_osc7501_reply(writer: &mpsc::Sender<String>, seq: &str) -> bool {
    let Some(reply) = osc7501_capabilities(seq) else {
        return false;
    };
    let _ = writer.send(reply);
    true
}

#[cfg(windows)]
fn conpty_literal_input(reply: &str) -> String {
    use std::fmt::Write as _;

    // Inbox ConPTY can consume OSC input. Its Win32 key protocol carries the
    // reply characters through to the child's input without parsing them as OSC.
    let mut input = String::new();
    for byte in reply.bytes() {
        let _ = write!(input, "\x1b[0;0;{byte};1;0;1_");
    }
    input
}

fn parse_osc7501(payload: &str) -> (Option<SessionStatus>, Option<String>) {
    let mut state = "";
    let mut kind = None;
    let mut message = None;
    for (key, value) in payload.split(':').filter_map(|field| field.split_once('=')) {
        match key {
            "state" => state = value,
            "kind" => kind = Some(value),
            "msg" => message = Some(value),
            _ => {}
        }
    }
    let status = match state {
        "working" => SessionStatus::Working,
        "idle" | "done" | "clear" => SessionStatus::Idle,
        "blocked" => SessionStatus::Ask,
        "error" => SessionStatus::Stopped,
        _ => return (None, None),
    };
    let detail = if matches!(status, SessionStatus::Ask | SessionStatus::Stopped) {
        let message =
            message.map(|text| decode_base64_utf8(text).unwrap_or_else(|| text.to_owned()));
        let detail = match (kind, message) {
            (Some(kind), Some(message)) => format!("{kind}: {message}"),
            (Some(kind), None) => kind.to_owned(),
            (None, Some(message)) => message,
            (None, None) => format!("state={state}"),
        };
        Some(display_text(detail))
    } else {
        None
    };
    (Some(status), detail)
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

struct TerminalOutput {
    state: EscapeState,
    utf8_tail: Vec<u8>,
    sequence: String,
    mask: SecretMask,
    has_text: bool,
}

impl TerminalOutput {
    fn new(lease: Option<String>) -> Self {
        Self {
            state: EscapeState::Text,
            utf8_tail: Vec::new(),
            sequence: String::new(),
            mask: SecretMask::new(lease),
            has_text: false,
        }
    }

    fn feed(&mut self, bytes: &[u8]) -> (String, Vec<String>) {
        let mut input = std::mem::take(&mut self.utf8_tail);
        input.extend_from_slice(bytes);
        let mut end = input.len();
        let tail = input
            .iter()
            .rev()
            .take(3)
            .take_while(|&&b| b & 0xc0 == 0x80)
            .count();
        if tail < input.len() {
            let start = input.len() - tail - 1;
            if std::str::from_utf8(&input[start..]).is_err_and(|error| error.error_len().is_none())
            {
                end = start;
            }
        }
        self.utf8_tail.extend_from_slice(&input[end..]);
        let input = &input[..end];
        if let Ok(text) = std::str::from_utf8(input) {
            return self.consume(text);
        }
        let mut text = String::new();
        for chunk in input.utf8_chunks() {
            text.push_str(chunk.valid());
            match chunk.invalid() {
                [] => {}
                [byte @ 0x80..=0x9f] => text.push(char::from(*byte)),
                _ => text.push('\u{fffd}'),
            }
        }
        self.consume(&text)
    }

    fn consume(&mut self, input: &str) -> (String, Vec<String>) {
        let mut output = String::new();
        let mut bypass = Vec::new();
        for ch in input.chars() {
            if let EscapeState::ControlString { osc, escaped } = self.state {
                if matches!(ch, '\x18' | '\x1a') {
                    self.sequence.clear();
                    self.state = EscapeState::Text;
                    continue;
                }
                if ch == '\u{9c}' || (osc && ch == '\x07') || (escaped && ch == '\\') {
                    let suffix = if escaped && ch == '\\' {
                        2
                    } else {
                        ch.len_utf8()
                    };
                    self.finish_control_string(ch, suffix, osc, &mut bypass, &mut output);
                    continue;
                }
                if !osc || !escaped {
                    if !self.sequence.is_empty() {
                        self.sequence.push(ch);
                        if self.sequence.len() > RING_LIMIT {
                            self.sequence.clear();
                        }
                    }
                    self.state = EscapeState::ControlString {
                        osc,
                        escaped: ch == '\x1b' && (osc || !escaped),
                    };
                    continue;
                }
                // ESC cancels OSC unless it is part of its terminator.
                self.sequence.clear();
                self.sequence.push('\x1b');
                self.state = EscapeState::Esc;
            }

            match ch {
                '\x1b' => {
                    self.sequence.clear();
                    self.sequence.push(ch);
                    self.state = EscapeState::Esc;
                    continue;
                }
                '\x18' | '\x1a' if !matches!(self.state, EscapeState::Text) => {
                    self.sequence.clear();
                    self.state = EscapeState::Text;
                    continue;
                }
                _ => {}
            }

            let complete = match self.state {
                EscapeState::Text => {
                    self.state = match ch {
                        '\u{9b}' => EscapeState::Csi,
                        '\u{90}' | '\u{98}' | '\u{9d}' | '\u{9e}' | '\u{9f}' => {
                            EscapeState::ControlString {
                                osc: ch == '\u{9d}',
                                escaped: false,
                            }
                        }
                        _ => {
                            if ch.is_control() && !matches!(ch, '\t' | '\n' | '\x0b' | '\x0c') {
                                self.mask.control(ch.to_string(), &mut output);
                            } else {
                                self.has_text |= !ch.is_whitespace();
                                self.mask.push(ch, &mut output);
                            }
                            continue;
                        }
                    };
                    self.sequence.push(ch);
                    false
                }
                EscapeState::Esc => {
                    self.sequence.push(ch);
                    self.state = match ch {
                        '[' => EscapeState::Csi,
                        ']' | 'P' | 'X' | '^' | '_' => EscapeState::ControlString {
                            osc: ch == ']',
                            escaped: false,
                        },
                        ' '..='/' => EscapeState::Intermediate,
                        '\x00'..='\x1f' | '\x7f' => EscapeState::Esc,
                        _ => EscapeState::Text,
                    };
                    matches!(self.state, EscapeState::Text)
                }
                EscapeState::Intermediate | EscapeState::Csi => {
                    if self.sequence.len() < RING_LIMIT {
                        self.sequence.push(ch);
                    }
                    let first_final = if matches!(self.state, EscapeState::Csi) {
                        '@'
                    } else {
                        '0'
                    };
                    (first_final..='~').contains(&ch)
                }
                EscapeState::ControlString { .. } => unreachable!(),
            };
            if complete {
                self.state = EscapeState::Text;
                let sequence = std::mem::take(&mut self.sequence);
                if sequence.len() < RING_LIMIT {
                    self.mask.control(sequence, &mut output);
                }
            }
        }
        (output, bypass)
    }

    fn finish_control_string(
        &mut self,
        terminator: char,
        suffix: usize,
        osc: bool,
        bypass: &mut Vec<String>,
        output: &mut String,
    ) {
        self.state = EscapeState::Text;
        if self.sequence.is_empty() {
            return;
        }
        let mut sequence = std::mem::take(&mut self.sequence);
        sequence.push(terminator);
        let prefix = if sequence.starts_with('\x1b') {
            2
        } else {
            sequence.chars().next().unwrap().len_utf8()
        };
        if osc && let Some(command) = extract_osc(&sequence, prefix, suffix) {
            bypass.push(command);
            return;
        }

        let tail = sequence.split_off(sequence.len() - suffix);
        let payload = sequence.split_off(prefix);
        let mut mask = SecretMask::new(self.mask.lease.clone());
        for ch in payload.chars() {
            if ch.is_control() && !ch.is_whitespace() {
                mask.control(ch.to_string(), &mut sequence);
            } else {
                mask.push(ch, &mut sequence);
            }
        }
        mask.finish(&mut sequence);
        sequence.push_str(&tail);
        self.mask.control(sequence, output);
    }

    fn finish(&mut self) -> String {
        let tail = std::mem::take(&mut self.utf8_tail);
        let (mut output, _) = self.consume(&String::from_utf8_lossy(&tail));
        self.mask.finish(&mut output);
        output
    }
}

fn extract_osc(sequence: &str, prefix: usize, suffix: usize) -> Option<String> {
    let mut normalized = String::new();
    let raw = if sequence.starts_with("\x1b]") && !sequence.ends_with('\u{9c}') {
        sequence
    } else {
        normalized.push_str("\x1b]");
        normalized.push_str(&sequence[prefix..sequence.len() - suffix]);
        normalized.push_str(if sequence.ends_with('\x07') {
            "\x07"
        } else {
            "\x1b\\"
        });
        &normalized
    };
    OscBypassExtractor::new()
        .feed(raw.as_bytes())
        .into_iter()
        .next()
        .and_then(|bytes| String::from_utf8(bytes).ok())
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
    controls: VecDeque<(usize, String)>,
    control_bytes: usize,
    masking: bool,
    word_boundary: bool,
}

impl SecretMask {
    fn new(lease: Option<String>) -> Self {
        Self {
            lease: lease.filter(|token| !token.is_empty()),
            pending: String::new(),
            controls: VecDeque::new(),
            control_bytes: 0,
            masking: false,
            word_boundary: true,
        }
    }

    fn control(&mut self, sequence: String, output: &mut String) {
        if self.control_bytes + sequence.len() > RING_LIMIT {
            self.release_controls(output);
        }
        if self.pending.is_empty() {
            output.push_str(&sequence);
        } else {
            self.control_bytes += sequence.len();
            self.controls.push_back((self.pending.len(), sequence));
        }
    }

    fn release_controls(&mut self, output: &mut String) {
        for (_, sequence) in self.controls.drain(..) {
            output.push_str(&sequence);
        }
        self.control_bytes = 0;
    }

    fn push(&mut self, ch: char, output: &mut String) {
        if self.masking {
            if ch.is_whitespace() || matches!(ch, '"' | '\'' | ',' | ';' | ')' | '(' | '<' | '>') {
                self.masking = false;
            } else {
                return;
            }
        }
        self.pending.push(ch);
        while !self.pending.is_empty() {
            let exact = self.lease.as_deref() == Some(&self.pending);
            let prefix = SECRET_PREFIXES.contains(&self.pending.as_str())
                || (self.word_boundary && self.pending == "sk-");
            if exact || prefix {
                output.push_str("[hidden credential-like value]");
                self.pending.clear();
                self.release_controls(output);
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
                self.emit_first(output);
            }
        }
    }

    fn emit_first(&mut self, output: &mut String) {
        let first = self.pending.chars().next().unwrap();
        output.push(first);
        self.pending.drain(..first.len_utf8());
        self.word_boundary = !first.is_alphanumeric() && first != '_';
        for (offset, _) in &mut self.controls {
            *offset -= first.len_utf8();
        }
        while self
            .controls
            .front()
            .is_some_and(|(offset, _)| *offset == 0)
        {
            let (_, sequence) = self.controls.pop_front().unwrap();
            self.control_bytes -= sequence.len();
            output.push_str(&sequence);
        }
    }

    fn finish(&mut self, output: &mut String) {
        while !self.pending.is_empty() {
            self.emit_first(output);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn queues_exact_osc7501_capabilities_with_matching_terminators() {
        for (query, expected) in [
            (
                b"\x1b]7501;?\x1b\\".as_slice(),
                "\x1b]7501;?:states=idle,working,done,blocked,error:kinds=permission,question,auth\x1b\\",
            ),
            (
                b"\x1b]7501;?\x07",
                "\x1b]7501;?:states=idle,working,done,blocked,error:kinds=permission,question,auth\x07",
            ),
            (
                b"\x9d7501;?\x9c",
                "\x1b]7501;?:states=idle,working,done,blocked,error:kinds=permission,question,auth\x1b\\",
            ),
        ] {
            for split in 0..=query.len() {
                let mut terminal = TerminalOutput::new(None);
                let (left, mut sequences) = terminal.feed(&query[..split]);
                let (right, trailing) = terminal.feed(&query[split..]);
                assert_eq!(left + &right + &terminal.finish(), "");
                sequences.extend(trailing);
                let (sender, receiver) = mpsc::channel();
                assert_eq!(sequences.len(), 1);
                assert!(queue_osc7501_reply(&sender, &sequences[0]));
                let mut stdin = Vec::new();
                write_pty(
                    &mut stdin,
                    receiver.try_recv().unwrap().as_bytes(),
                    &AtomicBool::new(true),
                    None,
                );
                assert_eq!(stdin, expected.as_bytes());
            }
        }
    }

    #[test]
    fn parses_osc7501_states_and_decodes_blocked_details() {
        for (payload, status, detail) in [
            ("state=working:app=codex", SessionStatus::Working, None),
            ("state=idle:app=codex", SessionStatus::Idle, None),
            ("state=done", SessionStatus::Idle, None),
            ("state=clear", SessionStatus::Idle, None),
            (
                "state=blocked:kind=permission:msg=56K66KqN",
                SessionStatus::Ask,
                Some("permission: 確認"),
            ),
            (
                "state=blocked:kind=auth:msg=Sign in!",
                SessionStatus::Ask,
                Some("auth: Sign in!"),
            ),
            ("state=error", SessionStatus::Stopped, Some("state=error")),
        ] {
            let (actual, actual_detail) = parse_osc7501(payload);
            assert!(actual == Some(status), "{payload}");
            assert_eq!(actual_detail.as_deref(), detail, "{payload}");
        }
    }

    #[test]
    fn chat_flushes_body_then_submits_carriage_return_separately() {
        #[derive(Default)]
        struct Writer {
            writes: Vec<(Option<Vec<u8>>, Instant)>,
        }
        impl Write for Writer {
            fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
                self.writes.push((Some(bytes.to_vec()), Instant::now()));
                Ok(bytes.len())
            }

            fn flush(&mut self) -> std::io::Result<()> {
                self.writes.push((None, Instant::now()));
                Ok(())
            }
        }
        let mut writer = Writer::default();
        assert!(submit_chat(
            &mut writer,
            "first\nsecond",
            &AtomicBool::new(true),
            None,
        ));
        assert_eq!(
            writer
                .writes
                .iter()
                .map(|(bytes, _)| bytes.as_deref())
                .collect::<Vec<_>>(),
            [
                Some(b"first\nsecond".as_slice()),
                None,
                Some(b"\r".as_slice()),
                None
            ],
        );
        assert!(writer.writes[2].1.duration_since(writer.writes[1].1) >= CHAT_SUBMIT_DELAY);
    }

    #[test]
    fn preserves_utf8_and_control_sequences_at_every_read_boundary() {
        let input = "あ\x1b[31mい\x1b(B\x1b]0;title\x07\x1b]7501;idle\x07\x1b]7577;応答\x1b\\\x1bPignored\x1b\\\r\nう😀";
        for split in 0..=input.len() {
            let mut output = TerminalOutput::new(None);
            let (left, mut sequences) = output.feed(&input.as_bytes()[..split]);
            let (right, trailing) = output.feed(&input.as_bytes()[split..]);
            assert_eq!(
                left + &right + &output.finish(),
                "あ\x1b[31mい\x1b(B\x1b]0;title\x07\x1bPignored\x1b\\\r\nう😀",
                "{split}"
            );
            sequences.extend(trailing);
            assert_eq!(sequences.len(), 2, "{split}");
            assert_eq!(osc_bypass_payload(&sequences[0]), Some(("osc7501", "idle")));
            assert_eq!(osc_bypass_payload(&sequences[1]), Some(("osc7577", "応答")));
        }
    }

    #[test]
    fn extracts_c1_osc_and_keeps_c1_csi_and_complete_ring_chunks() {
        let mut terminal = TerminalOutput::new(None);
        let (first, events) = terminal.feed(b"\x9b2J\x9d7501;idle\x9c\xf0\x9f");
        assert_eq!(first, "\u{9b}2J");
        assert_eq!(osc_bypass_payload(&events[0]), Some(("osc7501", "idle")));
        assert!(!terminal.has_text);
        let (second, events) = terminal.feed(b"\x98\x80");
        assert_eq!(second, "😀");
        assert!(terminal.has_text);
        assert!(events.is_empty());

        let output = Mutex::new(PtyOutput::default());
        let hub = Weak::new();
        publish_output(&output, &hub, "terminal-test", first);
        publish_output(&output, &hub, "terminal-test", second);
        publish_output(&output, &hub, "terminal-test", "A".repeat(RING_LIMIT - 4));
        let output = output.lock().unwrap();
        assert_eq!(output.ring_start, 3);
        assert_eq!(output.offset, RING_LIMIT + 1);
        assert_eq!(output.ring[0], "😀");
        assert_eq!(output.ring_bytes, RING_LIMIT);
    }

    #[test]
    fn masks_terminal_secrets_split_across_reads_and_ansi_sequences() {
        let input = b"before sk-\x1b[32mproj-fake-token ghp_fake gho_fake lease-\x1b[0mfixture GYUMU_LEASE_TOKEN=another after\x1b]2;ghp_title\x07";
        let hidden = "[hidden credential-like value]";
        for split in 0..=input.len() {
            let mut output = TerminalOutput::new(Some("lease-fixture".into()));
            let (left, _) = output.feed(&input[..split]);
            let (right, _) = output.feed(&input[split..]);
            assert_eq!(
                left + &right + &output.finish(),
                format!(
                    "before {hidden}\x1b[32m {hidden} {hidden} {hidden}\x1b[0m {hidden} after\x1b]2;{hidden}\x07"
                ),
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
