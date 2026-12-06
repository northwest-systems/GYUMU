use std::collections::BTreeMap;
use std::io::{self, Write};
use std::process::{Command, Stdio};

use crate::core::error::{GyumuError, Result};
use crate::core::ids::IndividualId;
use crate::environment::LocalEnvironment;
use crate::terminal::{
    AttachMode, LaunchSpec, PaneHandle, PaneObservation, ProcessHandle, ShellSpec, TerminalBackend,
    TerminalCapabilities, TerminalHandle, TerminalObservation,
};

#[derive(Debug, Clone)]
pub struct TmuxBackend {
    socket_name: String,
}

impl TmuxBackend {
    pub fn new(socket_name: impl Into<String>) -> Self {
        Self {
            socket_name: socket_name.into(),
        }
    }

    pub fn socket_name(&self) -> &str {
        &self.socket_name
    }

    fn tmux_cmd(&self) -> Command {
        let mut cmd = Command::new("tmux");
        cmd.arg("-L")
            .arg(&self.socket_name)
            .env_remove("GYUMU_LEASE_TOKEN");
        cmd
    }

    fn run_output(&self, args: &[&str]) -> Result<std::process::Output> {
        let out = self
            .tmux_cmd()
            .args(args)
            .output()
            .map_err(|e| GyumuError::External {
                tool: "tmux".to_string(),
                message: format!("failed to execute tmux: {e}"),
            })?;
        Ok(out)
    }

    fn run_checked(&self, args: &[&str]) -> Result<String> {
        let out = self.run_output(args)?;
        if !out.status.success() {
            let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
            return Err(GyumuError::External {
                tool: "tmux".to_string(),
                message: format!("tmux {:?} failed: {stderr}", args),
            });
        }
        Ok(String::from_utf8_lossy(&out.stdout).trim_end().to_string())
    }

    pub(crate) fn send_chat(&self, session_name: &str, pane_id: &str, message: &str) -> Result<()> {
        if !pane_id.strip_prefix('%').is_some_and(|number| {
            !number.is_empty() && number.bytes().all(|byte| byte.is_ascii_digit())
        }) {
            return Err(GyumuError::InvalidArgument("invalid chat pane".into()));
        }
        let buffer = format!("gyumu-chat-{}", uuid::Uuid::new_v4().simple());
        let mut child = self
            .tmux_cmd()
            .args(["load-buffer", "-b", &buffer, "-"])
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()?;
        let write = child
            .stdin
            .take()
            .ok_or_else(|| io::Error::other("tmux input pipe is missing"))
            .and_then(|mut input| input.write_all(message.as_bytes()));
        let status = child.wait()?;
        if let Err(error) = write {
            let _ = self.run_output(&["delete-buffer", "-b", &buffer]);
            return Err(error.into());
        }
        if !status.success() {
            return Err(GyumuError::External {
                tool: "tmux".into(),
                message: "could not load chat text".into(),
            });
        }

        let target = format!("={session_name}:=ai.{pane_id}");
        let paste = self.run_checked(&[
            "paste-buffer",
            "-d",
            "-p",
            "-r",
            "-b",
            &buffer,
            "-t",
            &target,
        ]);
        if paste.is_err() {
            let _ = self.run_output(&["delete-buffer", "-b", &buffer]);
        }
        paste?;
        self.run_checked(&["send-keys", "-t", &target, "C-m"])?;
        Ok(())
    }

    fn has_session(&self, session_name: &str) -> Result<bool> {
        let out = self.run_output(&["has-session", "-t", session_name])?;
        Ok(out.status.success())
    }

    fn list_window_panes(&self, session_name: &str) -> Result<Vec<PaneObservation>> {
        let out = self.run_output(&[
            "list-panes",
            "-s",
            "-t",
            session_name,
            "-F",
            "#{pane_id}\t#{window_name}\t#{pane_pid}\t#{pane_dead}\t#{pane_dead_status}",
        ])?;
        if !out.status.success() {
            return Ok(Vec::new());
        }
        let stdout = String::from_utf8_lossy(&out.stdout);
        let mut panes = Vec::new();
        for line in stdout.lines() {
            let parts: Vec<&str> = line.split('\t').collect();
            if parts.len() < 4 {
                continue;
            }
            let pane_id = parts[0].to_string();
            let window_name = parts[1].to_string();
            let pid = parts[2].parse::<u32>().ok();
            let dead = parts[3] == "1";
            let dead_status = parts.get(4).and_then(|s| s.parse::<i32>().ok());
            panes.push(PaneObservation {
                pane_id,
                window_name,
                pid,
                dead,
                dead_status,
            });
        }
        Ok(panes)
    }

    fn find_window_pane(
        &self,
        session_name: &str,
        window_name: &str,
    ) -> Result<Option<PaneObservation>> {
        let panes = self.list_window_panes(session_name)?;
        Ok(panes.into_iter().find(|p| p.window_name == window_name))
    }

    fn build_shell_command_line(
        program: &str,
        args: &[String],
        env: &BTreeMap<String, String>,
    ) -> String {
        let mut prefix = String::new();
        for (k, v) in env {
            prefix.push_str(&format!("export {}={}; ", k, shell_quote(v)));
        }
        let mut cmd_parts = vec![shell_quote(program)];
        for a in args {
            cmd_parts.push(shell_quote(a));
        }
        format!("{prefix}exec {}", cmd_parts.join(" "))
    }

    fn build_standalone_shell_line(spec: &ShellSpec) -> String {
        let mut prefix = String::new();
        // Proposal 6: Explicitly unset AI lease token in user/standalone shells unless requested.
        prefix.push_str("unset GYUMU_LEASE_TOKEN; ");
        for (k, v) in &spec.env {
            prefix.push_str(&format!("export {}={}; ", k, shell_quote(v)));
        }
        let shell_bin = spec
            .shell
            .clone()
            .or_else(|| std::env::var("SHELL").ok())
            .unwrap_or_else(|| "/bin/bash".to_string());
        if let Some(cmd) = &spec.initial_command {
            format!(
                "{prefix}{}; status=$?; echo \"[gyumu-shell exited with status $status]\"; exit $status",
                cmd
            )
        } else {
            format!("{prefix}exec {}", shell_quote(&shell_bin))
        }
    }

    pub fn kill_server(&self) -> Result<()> {
        let _ = self.run_output(&["kill-server"])?;
        Ok(())
    }

    /// Enable tmux `allow-passthrough all` and attach the lightweight OSC 7501 bypass relay via `pipe-pane -O`.
    fn enable_osc7501_bypass(&self, session_name: &str, pane_id: &str) {
        let _ = self.run_output(&["set-option", "-g", "allow-passthrough", "all"]);
        let Some(gyumu_bin) = resolve_gyumu_binary() else {
            return;
        };
        let mut cmd = format!(
            "exec {} _osc7501-relay --socket {} --session {}",
            shell_quote(&gyumu_bin),
            shell_quote(&self.socket_name),
            shell_quote(session_name),
        );
        if std::env::var("TMUX").is_ok() {
            cmd.push_str(" --wrap-dcs");
        }
        if let Ok(sink) = std::env::var("GYUMU_OSC7501_SINK") {
            if !sink.is_empty() {
                cmd.push_str(&format!(" --sink {}", shell_quote(&sink)));
            }
        }
        let _ = self.run_output(&["pipe-pane", "-O", "-t", pane_id, &cmd]);
    }
}

fn resolve_gyumu_binary() -> Option<String> {
    if let Ok(explicit) = std::env::var("GYUMU_BIN") {
        if !explicit.is_empty() {
            return Some(explicit);
        }
    }
    if let Ok(exe) = std::env::current_exe() {
        if let Some(name) = exe.file_name().and_then(|n| n.to_str()) {
            if name == "gyumu" || name == "gyumu.exe" {
                return Some(exe.to_string_lossy().to_string());
            }
        }
    }
    let out = Command::new("which").arg("gyumu").output().ok()?;
    if out.status.success() {
        let path = String::from_utf8_lossy(&out.stdout).trim().to_string();
        if !path.is_empty() {
            return Some(path);
        }
    }
    None
}

impl TerminalBackend for TmuxBackend {
    fn doctor(&self) -> Result<TerminalCapabilities> {
        let out = Command::new("tmux").arg("-V").output();
        match out {
            Ok(o) if o.status.success() => {
                let ver = String::from_utf8_lossy(&o.stdout).trim().to_string();
                Ok(TerminalCapabilities {
                    backend: "tmux".to_string(),
                    available: true,
                    version: Some(ver),
                    supports_read_only_ignore_size: true,
                    supports_remain_on_exit: true,
                    supports_detach: true,
                    supports_osc7501_passthrough: true,
                    supports_osc7577_passthrough: true,
                })
            }
            _ => Ok(TerminalCapabilities {
                backend: "tmux".to_string(),
                available: false,
                version: None,
                supports_read_only_ignore_size: false,
                supports_remain_on_exit: false,
                supports_detach: false,
                supports_osc7501_passthrough: false,
                supports_osc7577_passthrough: false,
            }),
        }
    }

    fn ensure_session(&self, individual: &IndividualId) -> Result<TerminalHandle> {
        Ok(TerminalHandle {
            socket_name: self.socket_name.clone(),
            session_name: individual.as_str().to_string(),
        })
    }

    fn start_ai(&self, terminal: &TerminalHandle, spec: &LaunchSpec) -> Result<ProcessHandle> {
        let cmdline = Self::build_shell_command_line(&spec.program, &spec.args, &spec.env);
        let session_exists = self.has_session(&terminal.session_name)?;

        let pane_info = if !session_exists {
            // Set remain-on-exit atomically on creation so fast-exiting commands never vanish before capture.
            self.run_checked(&[
                "new-session",
                "-d",
                "-s",
                &terminal.session_name,
                "-n",
                "ai",
                "-c",
                &spec.workdir,
                "-P",
                "-F",
                "#{pane_id}\t#{pane_pid}",
                "sh",
                "-c",
                &cmdline,
                ";",
                "set-window-option",
                "-t",
                &format!("{}:ai", terminal.session_name),
                "remain-on-exit",
                "on",
            ])?
        } else if let Some(existing_ai) = self.find_window_pane(&terminal.session_name, "ai")? {
            self.run_checked(&[
                "respawn-pane",
                "-k",
                "-t",
                &existing_ai.pane_id,
                "-c",
                &spec.workdir,
                "sh",
                "-c",
                &cmdline,
            ])?;
            self.run_checked(&[
                "display-message",
                "-p",
                "-t",
                &existing_ai.pane_id,
                "#{pane_id}\t#{pane_pid}",
            ])?
        } else {
            self.run_checked(&[
                "new-window",
                "-d",
                "-t",
                &terminal.session_name,
                "-n",
                "ai",
                "-c",
                &spec.workdir,
                "-P",
                "-F",
                "#{pane_id}\t#{pane_pid}",
                "sh",
                "-c",
                &cmdline,
                ";",
                "set-window-option",
                "-t",
                &format!("{}:ai", terminal.session_name),
                "remain-on-exit",
                "on",
            ])?
        };

        let (pane_id, pid) = parse_pane_id_pid(&pane_info)?;
        self.enable_osc7501_bypass(&terminal.session_name, &pane_id);
        let identity = LocalEnvironment::capture_identity(pid, Some(pane_id.clone()));
        Ok(ProcessHandle {
            pane: PaneHandle {
                socket_name: self.socket_name.clone(),
                session_name: terminal.session_name.clone(),
                window_name: "ai".to_string(),
                pane_id,
            },
            process_identity: identity,
        })
    }

    fn ensure_shell(&self, terminal: &TerminalHandle, spec: &ShellSpec) -> Result<PaneHandle> {
        if let Some(existing) = self.find_window_pane(&terminal.session_name, "shell")? {
            if !existing.dead {
                return Ok(PaneHandle {
                    socket_name: self.socket_name.clone(),
                    session_name: terminal.session_name.clone(),
                    window_name: "shell".to_string(),
                    pane_id: existing.pane_id,
                });
            }
        }

        let cmdline = Self::build_standalone_shell_line(spec);
        let session_exists = self.has_session(&terminal.session_name)?;
        let pane_info = if !session_exists {
            self.run_checked(&[
                "new-session",
                "-d",
                "-s",
                &terminal.session_name,
                "-n",
                "shell",
                "-c",
                &spec.workdir,
                "-P",
                "-F",
                "#{pane_id}\t#{pane_pid}",
                "sh",
                "-c",
                &cmdline,
            ])?
        } else if let Some(dead_shell) = self.find_window_pane(&terminal.session_name, "shell")? {
            self.run_checked(&[
                "respawn-pane",
                "-k",
                "-t",
                &dead_shell.pane_id,
                "-c",
                &spec.workdir,
                "sh",
                "-c",
                &cmdline,
            ])?;
            self.run_checked(&[
                "display-message",
                "-p",
                "-t",
                &dead_shell.pane_id,
                "#{pane_id}\t#{pane_pid}",
            ])?
        } else {
            self.run_checked(&[
                "new-window",
                "-d",
                "-t",
                &terminal.session_name,
                "-n",
                "shell",
                "-c",
                &spec.workdir,
                "-P",
                "-F",
                "#{pane_id}\t#{pane_pid}",
                "sh",
                "-c",
                &cmdline,
            ])?
        };

        let target_win = format!("{}:shell", terminal.session_name);
        let _ = self.run_output(&[
            "set-window-option",
            "-t",
            &target_win,
            "remain-on-exit",
            "on",
        ]);

        let (pane_id, _pid) = parse_pane_id_pid(&pane_info)?;
        self.enable_osc7501_bypass(&terminal.session_name, &pane_id);
        Ok(PaneHandle {
            socket_name: self.socket_name.clone(),
            session_name: terminal.session_name.clone(),
            window_name: "shell".to_string(),
            pane_id,
        })
    }

    fn start_standalone_shell(
        &self,
        terminal: &TerminalHandle,
        spec: &ShellSpec,
    ) -> Result<ProcessHandle> {
        let cmdline = Self::build_standalone_shell_line(spec);
        let session_exists = self.has_session(&terminal.session_name)?;
        let pane_info = if !session_exists {
            self.run_checked(&[
                "new-session",
                "-d",
                "-s",
                &terminal.session_name,
                "-n",
                "shell",
                "-c",
                &spec.workdir,
                "-P",
                "-F",
                "#{pane_id}\t#{pane_pid}",
                "sh",
                "-c",
                &cmdline,
                ";",
                "set-window-option",
                "-t",
                &format!("{}:shell", terminal.session_name),
                "remain-on-exit",
                "on",
            ])?
        } else {
            return Err(GyumuError::Conflict(format!(
                "shell session '{}' already exists",
                terminal.session_name
            )));
        };

        let (pane_id, pid) = parse_pane_id_pid(&pane_info)?;
        self.enable_osc7501_bypass(&terminal.session_name, &pane_id);
        let identity = LocalEnvironment::capture_identity(pid, Some(pane_id.clone()));
        Ok(ProcessHandle {
            pane: PaneHandle {
                socket_name: self.socket_name.clone(),
                session_name: terminal.session_name.clone(),
                window_name: "shell".to_string(),
                pane_id,
            },
            process_identity: identity,
        })
    }

    fn observe(&self, terminal: &TerminalHandle) -> Result<TerminalObservation> {
        let server_check = self.run_output(&[
            "list-sessions",
            "-F",
            "#{session_name}\t#{session_attached}",
        ])?;
        if !server_check.status.success() {
            return Ok(TerminalObservation {
                server_alive: false,
                session_exists: false,
                attached_clients: 0,
                ai_pane: None,
                shell_pane: None,
            });
        }
        let stdout = String::from_utf8_lossy(&server_check.stdout);
        let mut session_exists = false;
        let mut attached_clients = 0u32;
        for line in stdout.lines() {
            let mut parts = line.split('\t');
            if let Some(name) = parts.next() {
                if name == terminal.session_name {
                    session_exists = true;
                    attached_clients = parts
                        .next()
                        .and_then(|s| s.parse::<u32>().ok())
                        .unwrap_or(0);
                    break;
                }
            }
        }
        if !session_exists {
            return Ok(TerminalObservation {
                server_alive: true,
                session_exists: false,
                attached_clients: 0,
                ai_pane: None,
                shell_pane: None,
            });
        }

        let panes = self.list_window_panes(&terminal.session_name)?;
        let ai_pane = panes.iter().find(|p| p.window_name == "ai").cloned();
        let shell_pane = panes.iter().find(|p| p.window_name == "shell").cloned();
        Ok(TerminalObservation {
            server_alive: true,
            session_exists: true,
            attached_clients,
            ai_pane,
            shell_pane,
        })
    }

    fn attach(&self, target: &PaneHandle, mode: AttachMode) -> Result<()> {
        let win_target = format!("{}:{}", target.session_name, target.window_name);
        let _ = self.run_output(&["select-window", "-t", &win_target]);
        let mut cmd = self.tmux_cmd();
        cmd.arg("attach-session");
        if mode == AttachMode::ReadOnly {
            // Proposal 7 / T10: tmux -r is alias for -f read-only,ignore-size
            cmd.arg("-r");
        }
        cmd.arg("-t").arg(&target.session_name);
        cmd.stdin(Stdio::inherit())
            .stdout(Stdio::inherit())
            .stderr(Stdio::inherit());
        let status = cmd.status().map_err(|e| GyumuError::External {
            tool: "tmux".to_string(),
            message: format!("attach failed: {e}"),
        })?;
        if !status.success() {
            return Err(GyumuError::External {
                tool: "tmux".to_string(),
                message: format!("tmux attach exited with status {status}"),
            });
        }
        Ok(())
    }

    fn switch(&self, target: &PaneHandle, mode: AttachMode) -> Result<()> {
        let win_target = format!("{}:{}", target.session_name, target.window_name);
        if std::env::var("TMUX").is_ok() {
            let mut args = vec!["switch-client"];
            if mode == AttachMode::ReadOnly {
                args.push("-r");
            }
            args.push("-t");
            args.push(&win_target);
            if self.run_output(&args)?.status.success() {
                return Ok(());
            }
        }
        self.attach(target, mode)
    }

    fn detach(&self, terminal: &TerminalHandle) -> Result<()> {
        let out = self.run_output(&["detach-client", "-s", &terminal.session_name])?;
        if !out.status.success() {
            let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
            // No attached clients is a safe no-op.
            if !stderr.contains("no clients") && !stderr.contains("can't find") {
                return Err(GyumuError::External {
                    tool: "tmux".to_string(),
                    message: format!("detach failed: {stderr}"),
                });
            }
        }
        Ok(())
    }

    fn capture(&self, target: &PaneHandle, lines: usize) -> Result<String> {
        let start = format!("-{lines}");
        self.run_checked(&[
            "capture-pane",
            "-J",
            "-t",
            &target.pane_id,
            "-p",
            "-S",
            &start,
        ])
    }

    fn send_input(&self, target: &PaneHandle, text: &str, press_enter: bool) -> Result<()> {
        if !text.is_empty() {
            self.run_checked(&["send-keys", "-t", &target.pane_id, "-l", text])?;
        }
        if press_enter {
            self.run_checked(&["send-keys", "-t", &target.pane_id, "C-m"])?;
        }
        Ok(())
    }

    fn close_pane(&self, target: &PaneHandle) -> Result<()> {
        let _ = self.run_output(&["kill-pane", "-t", &target.pane_id])?;
        Ok(())
    }

    fn close(&self, terminal: &TerminalHandle) -> Result<()> {
        let _ = self.run_output(&["kill-session", "-t", &terminal.session_name])?;
        Ok(())
    }
}

fn parse_pane_id_pid(raw: &str) -> Result<(String, u32)> {
    let mut parts = raw.trim().split('\t');
    let pane_id = parts
        .next()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| GyumuError::External {
            tool: "tmux".to_string(),
            message: format!("unexpected tmux output (missing pane_id): {raw}"),
        })?
        .to_string();
    let pid = parts
        .next()
        .and_then(|s| s.parse::<u32>().ok())
        .ok_or_else(|| GyumuError::External {
            tool: "tmux".to_string(),
            message: format!("unexpected tmux output (missing pane_pid): {raw}"),
        })?;
    Ok((pane_id, pid))
}

pub fn shell_quote(s: &str) -> String {
    if s.is_empty() {
        return "''".to_string();
    }
    if s.chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.' | '/' | ':' | '=' | '@'))
    {
        return s.to_string();
    }
    format!("'{}'", s.replace('\'', "'\"'\"'"))
}
