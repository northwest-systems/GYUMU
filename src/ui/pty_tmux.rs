use std::io;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use portable_pty::CommandBuilder;

use crate::terminal::tmux::shell_quote;

use super::pty_hub::{PtyLaunchSpec, strip_windows_verbatim};
use super::server_info::project_hash;
use super::shells::{executable, windows_to_wsl};

#[derive(Clone)]
pub(super) struct PtyTmux {
    program: PathBuf,
    socket: String,
}

impl PtyTmux {
    pub(super) fn detect(project: &Path) -> Option<Self> {
        if std::env::var("GYUMU_UI_NO_TMUX").as_deref() == Ok("1") {
            return None;
        }
        let program = if cfg!(windows) {
            let wsl = executable("wsl.exe")?;
            let mut probe = Command::new(&wsl)
                .args(["--", "sh", "-c", "case $(uname -r) in *WSL2*|*microsoft-standard*) command -v tmux;; *) exit 1;; esac"])
                .stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null())
                .spawn().ok()?;
            let deadline = Instant::now() + Duration::from_secs(2);
            loop {
                if let Some(status) = probe.try_wait().ok()? {
                    if !status.success() {
                        return None;
                    }
                    break;
                }
                if Instant::now() >= deadline {
                    let _ = probe.kill();
                    let _ = probe.wait();
                    return None;
                }
                thread::sleep(Duration::from_millis(20));
            }
            wsl
        } else {
            executable("tmux")?
        };
        Some(Self {
            program,
            socket: format!("gyumu-ui-{}", project_hash(project)),
        })
    }

    fn args(&self) -> Vec<&str> {
        let mut args = if cfg!(windows) {
            vec!["--", "tmux"]
        } else {
            vec![]
        };
        args.extend(["-L", &self.socket, "-f", "/dev/null"]);
        args
    }

    fn run(&self, args: &[&str]) -> io::Result<Output> {
        Command::new(&self.program)
            .args(self.args())
            .args(args)
            .env_remove("TMUX")
            .env_remove("GYUMU_LEASE_TOKEN")
            .stdin(Stdio::null())
            .output()
    }

    fn checked(&self, args: &[&str]) -> io::Result<Output> {
        let output = self.run(args)?;
        if output.status.success() {
            Ok(output)
        } else {
            Err(io::Error::other(
                String::from_utf8_lossy(&output.stderr).trim().to_owned(),
            ))
        }
    }

    fn session(target: &str) -> String {
        format!(
            "t-{}",
            target
                .to_ascii_lowercase()
                .replace(|ch: char| !ch.is_ascii_alphanumeric() && ch != '-', "-")
        )
    }

    fn list(&self, format: &str) -> io::Result<Output> {
        let output = self.run(&["list-sessions", "-F", format])?;
        if !output.status.success() {
            let error = String::from_utf8_lossy(&output.stderr);
            if !error.contains("no server running")
                && !error.contains("No such file or directory")
                && error.trim() != "no sessions"
            {
                return Err(io::Error::other(error.into_owned()));
            }
        }
        Ok(output)
    }

    pub(super) fn targets(&self) -> io::Result<Vec<String>> {
        let output = self.list("#{session_name}")?;
        Ok(String::from_utf8_lossy(&output.stdout)
            .lines()
            .filter_map(|name| name.strip_prefix("t-").map(str::to_owned))
            .collect())
    }

    pub(super) fn running_targets(&self) -> io::Result<Vec<String>> {
        let output = self.list("#{session_name} #{pane_dead}")?;
        Ok(String::from_utf8_lossy(&output.stdout)
            .lines()
            .filter_map(|row| {
                row.strip_prefix("t-")?
                    .strip_suffix(" 0")
                    .map(str::to_owned)
            })
            .collect())
    }

    pub(super) fn stop(&self, target: &str) -> io::Result<()> {
        let exact = format!("={}", Self::session(target));
        if self.run(&["has-session", "-t", &exact])?.status.success() {
            self.checked(&["kill-session", "-t", &exact])?;
        }
        Ok(())
    }

    pub(super) fn stop_all(&self) -> io::Result<()> {
        if !self.targets()?.is_empty() {
            self.checked(&["kill-server"])?;
        }
        Ok(())
    }

    pub(super) fn setup_attach(
        &self,
        target: &str,
        spec: &PtyLaunchSpec,
        mut line: String,
    ) -> io::Result<(CommandBuilder, Option<String>)> {
        let session = Self::session(target);
        let exact = format!("={session}");
        let session_target = format!("={session}:");
        if self.run(&["has-session", "-t", &exact])?.status.success() {
            let state = self.checked(&["display-message", "-p", "-t", &session_target, "#{pane_dead}"])?;
            if state.stdout.starts_with(b"1") {
                self.stop(target)?;
            } else {
                let gate = self.checked(&["show-options", "-qv", "-t", &session_target, "@gyumu-start"])?;
                let gate = String::from_utf8_lossy(&gate.stdout).trim().to_owned();
                return Ok((
                    self.attach_command(&session),
                    (!gate.is_empty()).then_some(gate),
                ));
            }
        }
        let workdir = strip_windows_verbatim(&spec.workdir);
        let to_wsl = |path: &str| {
            windows_to_wsl(path).ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "WSL requires a drive-mounted Windows path.",
                )
            })
        };
        let workdir = workdir.to_string_lossy();
        let workdir = if cfg!(windows) {
            to_wsl(&workdir)?
        } else {
            workdir.into_owned()
        };
        let exe = std::env::current_exe()?;
        let exe = exe.to_string_lossy();
        let exe = if cfg!(windows) {
            to_wsl(&exe)?
        } else {
            exe.into_owned()
        };
        let mut environment = Vec::new();
        for (key, value) in &spec.env {
            if cfg!(windows) && key == "PATH" {
                continue;
            }
            let converted = if cfg!(windows) && key.starts_with("GYUMU_") {
                windows_to_wsl(value)
            } else {
                None
            };
            environment.push(shell_quote(&format!(
                "{key}={}",
                converted.as_deref().unwrap_or(value)
            )));
        }
        if !environment.is_empty() {
            line = format!(
                "exec env {} sh -c {}",
                environment.join(" "),
                shell_quote(&line)
            );
        }
        let gate = format!("start-{}", uuid::Uuid::new_v4().simple());
        let startup = format!("tmux -L {} wait-for {gate}; {line}", self.socket);
        let pane = self.checked(&[
            "new-session",
            "-d",
            "-P",
            "-F",
            "#{pane_id}",
            "-s",
            &session,
            "-c",
            &workdir.replace('#', "##"),
            "-x",
            "100",
            "-y",
            "28",
            "/bin/sh",
            "-c",
            &startup,
        ])?;
        let pane = String::from_utf8_lossy(&pane.stdout);
        let pane = pane.trim();
        let setup = (|| {
            // Older tmux versions can still carry raw OSC through the pipe-pane relay.
            if self
                .checked(&["set-option", "-g", "allow-passthrough", "all"])
                .is_err()
            {
                let _ = self.run(&["set-option", "-g", "allow-passthrough", "on"]);
            }
            self.checked(&["set-option", "-g", "status", "off"])?;
            self.checked(&["set-option", "-t", &session_target, "@gyumu-start", &gate])?;
            self.checked(&["set-window-option", "-t", pane, "remain-on-exit", "on"])?;
            self.checked(&[
                "set-hook",
                "-t",
                &session_target,
                "pane-died",
                &format!("detach-client -s ={session}"),
            ])?;
            let relay = format!(
                "exec {} _osc7501-relay --socket {} --session {session} --reply-pane {pane}",
                shell_quote(&exe),
                self.socket
            );
            self.checked(&["pipe-pane", "-O", "-t", pane, &relay.replace('#', "##")])?;
            Ok((self.attach_command(&session), Some(gate)))
        })();
        if setup.is_err() {
            let _ = self.stop(target);
        }
        setup
    }

    fn attach_command(&self, session: &str) -> CommandBuilder {
        let mut command = CommandBuilder::new(&self.program);
        command.args(self.args());
        command.args(["attach-session", "-t", &format!("={session}")]);
        command.env_remove("TMUX");
        command
    }

    pub(super) fn release_start(&self, target: &str, gate: &str) {
        let session = Self::session(target);
        let deadline = Instant::now() + Duration::from_secs(1);
        while let Ok(output) = self.run(&["list-clients", "-t", &session, "-F", "#{client_tty}"]) {
            if !output.stdout.is_empty() || Instant::now() >= deadline {
                break;
            }
            thread::sleep(Duration::from_millis(20));
        }
        let _ = self.run(&["wait-for", "-S", gate]);
        let _ = self.run(&[
            "set-option",
            "-u",
            "-t",
            &format!("={session}:"),
            "@gyumu-start",
        ]);
    }

    pub(super) fn reply(&self, target: &str, reply: &[u8]) {
        let session = Self::session(target);
        let _ = send_osc_reply(&self.program, &self.socket, &session, reply);
    }
}

pub(crate) fn send_osc_reply(
    program: &Path,
    socket: &str,
    pane: &str,
    reply: &[u8],
) -> io::Result<()> {
    let mut command = Command::new(program);
    if cfg!(windows) {
        command.args(["--", "tmux"]);
    }
    let status = command
        .args(["-L", socket, "send-keys", "-t", pane, "-H"])
        .args(reply.iter().map(|byte| format!("{byte:02x}")))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()?;
    if status.success() {
        Ok(())
    } else {
        Err(io::Error::other("Unable to send tmux pane reply"))
    }
}
