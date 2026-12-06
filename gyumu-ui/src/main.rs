#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use std::env;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use tauri::{Manager, RunEvent};

struct ManagedGyumu {
    child: Mutex<Option<Child>>,
}

impl ManagedGyumu {
    fn new(child: Child) -> Self {
        Self {
            child: Mutex::new(Some(child)),
        }
    }

    fn shutdown(&self) {
        if let Ok(mut guard) = self.child.lock() {
            if let Some(mut child) = guard.take() {
                let _ = child.kill();
                let _ = child.wait();
            }
        }
    }
}

impl Drop for ManagedGyumu {
    fn drop(&mut self) {
        self.shutdown();
    }
}

struct LaunchArgs {
    gyumu_bin: Option<PathBuf>,
    project: Option<PathBuf>,
    data_dir: Option<PathBuf>,
    connect_url: Option<String>,
}

fn parse_args() -> LaunchArgs {
    let mut out = LaunchArgs {
        gyumu_bin: env::var_os("GYUMU_BIN").map(PathBuf::from),
        project: None,
        data_dir: None,
        connect_url: env::var("GYUMU_UI_URL").ok(),
    };
    let mut args = env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--gyumu-bin" => out.gyumu_bin = args.next().map(PathBuf::from),
            "--project" => out.project = args.next().map(PathBuf::from),
            "--data-dir" => out.data_dir = args.next().map(PathBuf::from),
            "--url" => out.connect_url = args.next(),
            _ => {}
        }
    }
    out
}

fn resolve_gyumu_binary(explicit: Option<PathBuf>) -> PathBuf {
    if let Some(path) = explicit {
        return path;
    }
    let bin_name = if cfg!(windows) { "gyumu.exe" } else { "gyumu" };
    if let Ok(exe) = env::current_exe() {
        if let Some(dir) = exe.parent() {
            let sibling = dir.join(bin_name);
            if sibling.is_file() {
                return sibling;
            }
            // When launched from gyumu-ui/target/{release,debug}/, check ../target/{release,debug}/gyumu
            for ancestor in dir.ancestors().take(5) {
                for profile in ["release", "debug"] {
                    let candidate = ancestor.join("target").join(profile).join(bin_name);
                    if candidate.is_file() {
                        return candidate;
                    }
                }
            }
        }
    }
    PathBuf::from(bin_name)
}

fn spawn_gyumu_ui(args: &LaunchArgs) -> Result<(Option<Child>, String), String> {
    if let Some(url) = &args.connect_url {
        let parsed = url::Url::parse(url).map_err(|e| format!("Invalid --url: {e}"))?;
        validate_loopback(&parsed)?;
        return Ok((None, parsed.to_string()));
    }

    let bin = resolve_gyumu_binary(args.gyumu_bin.clone());
    let mut cmd = Command::new(&bin);
    cmd.arg("ui")
        .arg("--host")
        .arg("127.0.0.1")
        .arg("--port")
        .arg("0");

    if let Some(project) = &args.project {
        cmd.arg("--project").arg(project);
    } else if let Ok(cwd) = env::current_dir() {
        cmd.arg("--project").arg(cwd);
    }
    if let Some(data_dir) = &args.data_dir {
        cmd.arg("--data-dir").arg(data_dir);
    }

    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .env_remove("GYUMU_LEASE_TOKEN");

    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }

    let mut child = cmd.spawn().map_err(|err| {
        format!(
            "gyumu CLI ({}) を起動できませんでした: {err}",
            display_path(&bin)
        )
    })?;

    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| "gyumu ui stdout unavailable".to_string())?;
    let (tx, rx) = std::sync::mpsc::channel::<Result<String, String>>();
    thread::spawn(move || {
        let mut reader = BufReader::new(stdout);
        let mut line = String::new();
        match reader.read_line(&mut line) {
            Ok(0) => {
                let _ = tx.send(Err("gyumu ui exited before printing URL".into()));
            }
            Ok(_) => {
                let _ = tx.send(Ok(line.trim().to_string()));
            }
            Err(err) => {
                let _ = tx.send(Err(format!("Failed reading gyumu ui URL: {err}")));
            }
        }
    });

    let deadline = Instant::now() + Duration::from_secs(12);
    let url_str = loop {
        match rx.recv_timeout(Duration::from_millis(50)) {
            Ok(Ok(line)) => break line,
            Ok(Err(err)) => {
                let _ = child.kill();
                return Err(err);
            }
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    return Err("gyumu ui の起動がタイムアウトしました".into());
                }
            }
            Err(_) => {
                let _ = child.kill();
                return Err("gyumu ui 出力チャネルが切断されました".into());
            }
        }
    };

    let parsed = url::Url::parse(&url_str)
        .map_err(|e| format!("gyumu ui returned invalid URL '{url_str}': {e}"))?;
    validate_loopback(&parsed)?;
    Ok((Some(child), parsed.to_string()))
}

fn validate_loopback(url: &url::Url) -> Result<(), String> {
    if url.scheme() != "http" {
        return Err("Loopback HTTP URL is required.".into());
    }
    match url.host_str() {
        Some("127.0.0.1" | "localhost" | "::1") => Ok(()),
        _ => Err("GYUMU-UI connects only to loopback gyumu CLI servers.".into()),
    }
}

fn display_path(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

fn main() {
    let args = parse_args();
    let launch_result = spawn_gyumu_ui(&args);
    let (managed, target_url, launch_error) = match launch_result {
        Ok((child, url)) => (child.map(|c| Arc::new(ManagedGyumu::new(c))), Some(url), None),
        Err(err) => (None, None, Some(err)),
    };

    let managed_for_exit = managed.clone();
    let app = tauri::Builder::default()
        .setup(move |app| {
            if let Some(window) = app.get_webview_window("main") {
                if let Some(url_str) = target_url.as_deref() {
                    if let Ok(parsed) = url::Url::parse(url_str) {
                        let _ = window.navigate(parsed);
                    }
                } else if let Some(err) = launch_error.as_deref() {
                    let escaped = err.replace('\\', "\\\\").replace('\'', "\\'").replace('\n', " ");
                    let _ = window.eval(&format!(
                        "document.getElementById('status').textContent = '{escaped}';"
                    ));
                }
            }
            Ok(())
        })
        .build(tauri::generate_context!())
        .expect("failed to build GYUMU-UI Tauri application");

    app.run(move |_handle, event| {
        if matches!(event, RunEvent::Exit | RunEvent::ExitRequested { .. }) {
            if let Some(m) = &managed_for_exit {
                m.shutdown();
            }
        }
    });
}
