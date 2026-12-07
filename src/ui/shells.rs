use std::path::{Path, PathBuf};

use portable_pty::CommandBuilder;
use serde::Serialize;

use crate::core::error::{GyumuError, Result};
use crate::terminal::tmux::shell_quote;

const WINDOWS: &[(&str, &str, &str)] = &[
    ("pwsh", "PowerShell 7 (pwsh)", "pwsh.exe"),
    ("powershell", "Windows PowerShell", "powershell.exe"),
    ("cmd", "Command Prompt (cmd)", "cmd.exe"),
    ("wsl", "Windows Subsystem for Linux (WSL)", "wsl.exe"),
];
const UNIX: &[(&str, &str, &str)] = &[
    ("bash", "Bash", "bash"),
    ("zsh", "Zsh", "zsh"),
    ("fish", "Fish", "fish"),
    ("sh", "POSIX Shell (sh)", "sh"),
];

#[derive(Serialize)]
pub(super) struct Shell {
    pub id: &'static str,
    label: &'static str,
    pub program: PathBuf,
    pub persistent_tmux: bool,
}

pub(super) fn executable(name: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH").unwrap_or_default();
    let mut candidates: Vec<_> = std::env::split_paths(&path)
        .filter(|dir| dir.is_absolute())
        .map(|dir| dir.join(name))
        .collect();
    if cfg!(windows) {
        if let Some(root) = std::env::var_os("SystemRoot").map(PathBuf::from) {
            candidates.push(root.join("System32").join(name));
            candidates.push(root.join("System32/WindowsPowerShell/v1.0").join(name));
        }
    } else if name == "sh" {
        candidates.push(Path::new("/bin").join(name));
    }
    candidates.into_iter().find(|path| {
        let Ok(metadata) = path.metadata() else {
            return false;
        };
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            metadata.is_file() && metadata.permissions().mode() & 0o111 != 0
        }
        #[cfg(not(unix))]
        metadata.is_file()
    })
}

pub(super) fn detect(tmux: bool) -> Vec<Shell> {
    let candidates = if cfg!(windows) { WINDOWS } else { UNIX };
    candidates
        .iter()
        .filter_map(|&(id, label, name)| {
            Some(Shell {
                id,
                label,
                program: executable(name)?,
                persistent_tmux: tmux && (!cfg!(windows) || id == "wsl"),
            })
        })
        .collect()
}

pub(super) fn default_id(shells: &[Shell]) -> &'static str {
    let fallback = if cfg!(windows) { "cmd" } else { "sh" };
    shells
        .iter()
        .find(|shell| shell.id == fallback)
        .or_else(|| shells.first())
        .map_or(fallback, |shell| shell.id)
}

pub(super) fn validate_shell(shell: Option<String>) -> Result<Option<String>> {
    match shell {
        None => Ok(None),
        Some(id) if id.is_empty() => Ok(None),
        Some(id) if WINDOWS.iter().chain(UNIX).any(|entry| entry.0 == id) => Ok(Some(id)),
        _ => Err(GyumuError::InvalidArgument("Unknown shell ID.".into())),
    }
}

pub(super) fn windows_to_wsl(path: &str) -> Option<String> {
    let path = path.strip_prefix(r"\\?\").unwrap_or(path);
    let (drive, rest) = path.split_once(':')?;
    let mut bytes = drive.bytes();
    let letter = bytes.next()?.to_ascii_lowercase();
    if !letter.is_ascii_lowercase() || bytes.next().is_some() || !rest.starts_with(['\\', '/']) {
        return None;
    }
    Some(format!(
        "/mnt/{}{}",
        char::from(letter),
        rest.replace('\\', "/")
    ))
}

pub(super) fn shell_command(shell: &Shell, line: Option<&str>) -> CommandBuilder {
    let mut cmd = CommandBuilder::new(&shell.program);
    let line = line.map(str::trim).filter(|line| !line.is_empty());
    match shell.id {
        "cmd" => {
            let startup = line.map_or_else(
                || "chcp 65001>nul".to_owned(),
                |line| format!("chcp 65001>nul & {line}"),
            );
            cmd.args(["/Q", "/K", &startup]);
        }
        "pwsh" | "powershell" => {
            cmd.arg("-NoLogo");
            if let Some(line) = line {
                cmd.args(["-NoExit", "-Command", line]);
            }
        }
        "wsl" => {
            if let Some(line) = line {
                cmd.args(["--", "sh", "-lc", line]);
            }
        }
        _ => match line {
            Some(line) => cmd.args(["-lc", line]),
            None => cmd.arg("-i"),
        },
    }
    cmd
}

pub(super) fn wsl_shell_line(line: Option<&str>) -> String {
    line.map_or_else(
        || "exec \"${SHELL:-/bin/sh}\" -i".into(),
        |line| format!("exec \"${{SHELL:-/bin/sh}}\" -lc {}", shell_quote(line)),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shell_ids_are_exact_and_known() {
        for &(id, _, _) in WINDOWS.iter().chain(UNIX) {
            assert_eq!(
                validate_shell(Some(id.into())).unwrap().as_deref(),
                Some(id)
            );
        }
        for id in [
            "/bin/bash",
            "bash -i",
            "pwsh.exe",
            "wsl;cmd",
            " pwsh",
            "CMD",
        ] {
            assert!(validate_shell(Some(id.into())).is_err(), "{id}");
        }
        assert_eq!(validate_shell(Some(String::new())).unwrap(), None);
        assert_eq!(validate_shell(None).unwrap(), None);
        let shells = detect(false);
        assert!(shells.iter().any(|shell| shell.id == default_id(&shells)));
    }

    #[test]
    fn windows_paths_convert_to_wsl_mounts() {
        assert_eq!(
            windows_to_wsl(r"C:\Users\foo").as_deref(),
            Some("/mnt/c/Users/foo")
        );
        assert_eq!(windows_to_wsl(r"\\?\D:\a b").as_deref(), Some("/mnt/d/a b"));
        assert_eq!(windows_to_wsl(r"\\server\share"), None);
        assert_eq!(windows_to_wsl("C:relative"), None);
    }
}
