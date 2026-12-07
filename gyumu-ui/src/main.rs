#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod process;
#[path = "../../src/ui/server_info.rs"]
mod server_info;

use std::collections::VecDeque;
use std::env;
use std::fs;
use std::io::{self, BufRead, BufReader, Read};
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use tauri::ipc::CapabilityBuilder;
use tauri::webview::{NewWindowResponse, PageLoadEvent};
use tauri::{Manager, RunEvent, WebviewWindow, WebviewWindowBuilder, WindowEvent};
use url::{Host, Url};

use process::ManagedChild;

const STARTUP_TIMEOUT: Duration = Duration::from_secs(12);
const STARTUP_LINE_LIMIT: usize = 8 * 1024;
const STARTUP_SCAN_LIMIT: usize = 16;
const STDERR_LIMIT: usize = 4 * 1024;

struct LaunchArgs {
    gyumu_bin: Option<PathBuf>,
    project: Option<PathBuf>,
    data_dir: Option<PathBuf>,
    connect_url: Option<String>,
}

fn parse_args() -> Result<LaunchArgs, String> {
    let mut options = LaunchArgs {
        gyumu_bin: env::var_os("GYUMU_BIN").map(PathBuf::from),
        project: None,
        data_dir: None,
        connect_url: env::var("GYUMU_UI_URL").ok(),
    };
    let mut args = env::args_os().skip(1);
    while let Some(arg) = args.next() {
        let mut value = || {
            args.next()
                .filter(|value| !value.is_empty() && !value.to_string_lossy().starts_with("--"))
                .ok_or_else(|| format!("{} の値を指定してください。", arg.to_string_lossy()))
        };
        match arg.to_str() {
            Some("--gyumu-bin") => options.gyumu_bin = Some(value()?.into()),
            Some("--project") => options.project = Some(value()?.into()),
            Some("--data-dir") => options.data_dir = Some(value()?.into()),
            Some("--url") => {
                options.connect_url = Some(
                    value()?
                        .into_string()
                        .map_err(|_| "--url に有効な URL を指定してください。")?,
                );
            }
            _ => {}
        }
    }
    Ok(options)
}

fn resolve_gyumu_binary(explicit: Option<PathBuf>) -> Result<PathBuf, String> {
    if let Some(path) = explicit {
        return match fs::canonicalize(&path) {
            #[cfg(windows)]
            Ok(path)
                if path.is_file()
                    && !path
                        .extension()
                        .is_some_and(|ext| ext.eq_ignore_ascii_case("exe")) =>
            {
                // Command can append .exe to a different filename even with an absolute path.
                Err(format!(
                    "gyumu CLI の .exe ファイルを指定してください。\n{}",
                    path.display()
                ))
            }
            Ok(path) if path.is_file() => Ok(path),
            _ => Err(format!(
                "指定した gyumu CLI が見つかりません。\n{}",
                path.display()
            )),
        };
    }

    let bin_name = if cfg!(windows) { "gyumu.exe" } else { "gyumu" };
    let exe = env::current_exe()
        .map_err(|err| format!("GYUMU-UI の実行ファイルの場所を取得できませんでした。\n{err}"))?;
    let dir = exe
        .parent()
        .ok_or("GYUMU-UI の実行ディレクトリを取得できませんでした。")?;
    let dir = fs::canonicalize(dir)
        .map_err(|err| format!("GYUMU-UI の実行ディレクトリを開けませんでした。\n{err}"))?;
    let sibling = dir.join(bin_name);
    if let Ok(path) = fs::canonicalize(&sibling) {
        if path.is_file() && path.parent() == Some(dir.as_path()) {
            return Ok(sibling);
        }
    }

    #[cfg(debug_assertions)]
    for ancestor in dir.ancestors().take(5) {
        for profile in ["release", "debug"] {
            let candidate = ancestor.join("target").join(profile).join(bin_name);
            if candidate.is_file() {
                return Ok(candidate);
            }
        }
    }

    Err(format!(
        "GYUMU-UI と同じディレクトリに gyumu CLI が見つかりません。\n{}\n\nCLI を同じディレクトリに配置するか、--gyumu-bin または GYUMU_BIN で場所を指定してください。",
        sibling.display()
    ))
}

struct Server {
    url: Url,
    _child: Option<ManagedChild>,
    reconnected: bool,
}

fn reconnect(project: &Path, data: &Path) -> Option<Server> {
    let project = project.canonicalize().ok()?;
    let saved = server_info::ServerInfo::read(data, &project).ok()?;
    if !saved.healthy() {
        return None;
    }
    Some(Server {
        url: parse_startup_url(&server_info::server_url(saved.address, &saved.token)).ok()?,
        _child: None,
        reconnected: true,
    })
}

fn launch_server(
    mut args: LaunchArgs,
    closing: &AtomicBool,
    local_data: Option<PathBuf>,
) -> Result<Server, String> {
    if let Some(url) = args.connect_url {
        let url = Url::parse(&url).map_err(|err| format!("接続 URL が無効です。\n{err}"))?;
        validate_loopback(&url)?;
        return Ok(Server {
            url,
            _child: None,
            reconnected: false,
        });
    }

    let project = args
        .project
        .take()
        .or_else(|| env::var("GYUMU_PROJECT_ROOT").ok().map(PathBuf::from))
        .unwrap_or_else(|| env::current_dir().unwrap_or_else(|_| PathBuf::from(".")));
    let data = args
        .data_dir
        .take()
        .or_else(|| env::var("GYUMU_DATA_DIR").ok().map(PathBuf::from))
        .or_else(|| local_data.map(|path| path.join("gyumu")));
    if let Some(server) = data.as_deref().and_then(|data| reconnect(&project, data)) {
        return Ok(server);
    }
    let bin = resolve_gyumu_binary(args.gyumu_bin)?;
    let mut command = Command::new(&bin);
    command.args(["ui", "--host", "127.0.0.1", "--port", "0"]);
    command.arg("--project").arg(&project);
    if let Some(data_dir) = &data {
        command.arg("--data-dir").arg(data_dir);
    }
    command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .env_remove("GYUMU_LEASE_TOKEN");

    let mut child = ManagedChild::spawn(&mut command).map_err(|err| {
        format!(
            "gyumu CLI を起動できませんでした。\n{}\n{err}",
            bin.display()
        )
    })?;
    let stdout = child
        .process
        .stdout
        .take()
        .ok_or("gyumu CLI の標準出力を取得できませんでした。")?;
    let stderr = child
        .process
        .stderr
        .take()
        .ok_or("gyumu CLI の標準エラー出力を取得できませんでした。")?;

    let stderr_tail = Arc::new(Mutex::new(VecDeque::with_capacity(STDERR_LIMIT)));
    let (stderr_done, stderr_finished) = mpsc::channel();
    let tail = Arc::clone(&stderr_tail);
    thread::Builder::new()
        .name("gyumu-stderr".into())
        .spawn(move || {
            drain_stderr(stderr, &tail);
            let _ = stderr_done.send(());
        })
        .map_err(|err| format!("gyumu CLI の標準エラー出力を監視できませんでした。\n{err}"))?;

    let (sender, receiver) = mpsc::channel();
    let stdout_worker = thread::Builder::new()
        .name("gyumu-stdout".into())
        .spawn(move || {
            let mut reader = BufReader::new(stdout);
            let _ = sender.send(scan_startup_url(&mut reader));
            io::copy(&mut reader, &mut io::sink()).ok();
        });
    let result = match stdout_worker {
        Ok(_) => wait_for_startup(receiver, closing),
        Err(err) => Err(format!(
            "gyumu CLI の標準出力を監視できませんでした。\n{err}"
        )),
    };

    let result = result.and_then(|url| match child.process.try_wait() {
        Ok(None) => Ok(url),
        Ok(Some(_)) => Err("gyumu CLI が起動直後に終了しました。".into()),
        Err(err) => Err(format!(
            "gyumu CLI の実行状態を確認できませんでした。\n{err}"
        )),
    });
    match result {
        Ok(url) => Ok(Server {
            url,
            _child: Some(child),
            reconnected: false,
        }),
        Err(err) => {
            let status = child.stop();
            if !closing.load(Ordering::Acquire) {
                if let Some(server) = data.as_deref().and_then(|data| reconnect(&project, data)) {
                    return Ok(server);
                }
            }
            // Descendants can retain the pipe on Unix. Read the available tail without
            // waiting indefinitely for all writers to close.
            let _ = stderr_finished.recv_timeout(Duration::from_millis(200));
            let tail: Vec<_> = stderr_tail.lock().unwrap().iter().copied().collect();
            let tail = String::from_utf8_lossy(&tail);
            let status = match status {
                Ok(status) => status.to_string(),
                Err(err) => format!("取得できませんでした ({err})"),
            };
            let stderr = if tail.trim().is_empty() {
                "出力なし"
            } else {
                tail.trim()
            };
            Err(format!(
                "{err}\n\n終了ステータス: {status}\n標準エラー出力（末尾）:\n{stderr}"
            ))
        }
    }
}

fn drain_stderr(mut stderr: impl Read, tail: &Mutex<VecDeque<u8>>) {
    let mut buffer = [0; STDERR_LIMIT];
    loop {
        let count = match stderr.read(&mut buffer) {
            Ok(0) => break,
            Ok(count) => count,
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(_) => break,
        };
        let mut tail = tail.lock().unwrap();
        let excess = (tail.len() + count).saturating_sub(STDERR_LIMIT);
        tail.drain(..excess);
        tail.extend(&buffer[..count]);
    }
}

fn wait_for_startup(
    receiver: mpsc::Receiver<Result<Url, String>>,
    closing: &AtomicBool,
) -> Result<Url, String> {
    let deadline = Instant::now() + STARTUP_TIMEOUT;
    loop {
        if closing.load(Ordering::Acquire) {
            return Err("GYUMU-UI が終了しました。".into());
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err("gyumu CLI の起動がタイムアウトしました。".into());
        }
        match receiver.recv_timeout(remaining.min(Duration::from_millis(50))) {
            Ok(result) => return result,
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                return Err("gyumu CLI の起動通知を受信できませんでした。".into());
            }
        }
    }
}

// The limit counts line contents, excluding the LF delimiter.
fn read_bounded_line(reader: &mut impl BufRead, line: &mut Vec<u8>) -> io::Result<bool> {
    line.clear();
    loop {
        let available = match reader.fill_buf() {
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            result => result?,
        };
        if available.is_empty() {
            return Ok(!line.is_empty());
        }
        let newline = available.iter().position(|&byte| byte == b'\n');
        let count = newline.unwrap_or(available.len());
        if count > STARTUP_LINE_LIMIT - line.len() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "起動通知の行が 8 KiB を超えています。",
            ));
        }
        line.extend_from_slice(&available[..count]);
        reader.consume(count + usize::from(newline.is_some()));
        if newline.is_some() {
            return Ok(true);
        }
    }
}

fn scan_startup_url(reader: &mut impl BufRead) -> Result<Url, String> {
    let mut line = Vec::with_capacity(STARTUP_LINE_LIMIT);
    for _ in 0..STARTUP_SCAN_LIMIT {
        if !read_bounded_line(reader, &mut line)
            .map_err(|err| format!("gyumu CLI の起動通知を読み取れませんでした。\n{err}"))?
        {
            break;
        }
        if let Ok(line) = std::str::from_utf8(&line) {
            let line = line.trim();
            if line.starts_with("http://") || line.starts_with("https://") {
                return parse_startup_url(line);
            }
        }
    }
    Err("gyumu CLI が起動 URL を出力しませんでした。".into())
}

fn parse_startup_url(line: &str) -> Result<Url, String> {
    let url = Url::parse(line).map_err(|_| "gyumu CLI の起動 URL が無効です。")?;
    validate_loopback(&url)?;
    // Url normalizes away an explicit port 80. Check the announcement's authority too.
    let authority = line
        .strip_prefix("http://")
        .and_then(|line| line.split_once('/'));
    let explicit_port = authority
        .and_then(|(authority, _)| authority.rsplit_once(':'))
        .and_then(|(_, port)| port.parse::<u16>().ok());
    let mut query = url.query_pairs();
    if !explicit_port.is_some_and(|port| port != 0)
        || url.path() != "/"
        || url.fragment().is_some()
        || !query
            .next()
            .is_some_and(|(key, value)| key == "token" && !value.is_empty())
        || query.next().is_some()
    {
        return Err("gyumu CLI の起動 URL にポート番号と起動トークンが必要です。".into());
    }
    Ok(url)
}

fn validate_loopback(url: &Url) -> Result<(), String> {
    let loopback = match url.host() {
        Some(Host::Domain("localhost")) => true,
        Some(Host::Ipv4(ip)) => ip.is_loopback(),
        Some(Host::Ipv6(ip)) => ip.is_loopback(),
        _ => false,
    };
    if loopback
        && url.scheme() == "http"
        && url.username().is_empty()
        && url.password().is_none()
        && url.port() != Some(0)
    {
        Ok(())
    } else {
        Err("gyumu CLI の接続先にはループバックの HTTP URL を指定してください。".into())
    }
}

fn is_bundled(url: &Url) -> bool {
    url.username().is_empty()
        && url.password().is_none()
        && url.port().is_none()
        && matches!(
            (url.scheme(), url.host_str()),
            ("tauri", Some("localhost")) | ("http" | "https", Some("tauri.localhost"))
        )
}

fn is_server_origin(url: &Url, server: &Url) -> bool {
    url.scheme() == server.scheme()
        && url.host() == server.host()
        && url.port_or_known_default() == server.port_or_known_default()
}

#[derive(Default)]
struct LaunchState {
    close_confirmed: AtomicBool,
    closing: AtomicBool,
    worker: Mutex<Option<JoinHandle<()>>>,
    server: Mutex<Option<Server>>,
}

impl LaunchState {
    fn shutdown(&self) {
        self.closing.store(true, Ordering::Release);
        if let Some(worker) = self.worker.lock().unwrap().take() {
            let _ = worker.join();
        }
        self.server.lock().unwrap().take();
    }
}

fn show_launch_error(window: &WebviewWindow, error: &str) {
    let message = format!(
        "{error}\n\nCLI の実行ファイル、プロジェクト、接続 URL の指定を確認してから再起動してください。"
    );
    let literal = serde_json::to_string(&message)
        .expect("serializing a string to JSON")
        .replace('\u{2028}', "\\u2028")
        .replace('\u{2029}', "\\u2029");
    if let Err(err) = window.eval(format!(
        "document.getElementById('status').textContent = '起動できませんでした';\n\
         document.getElementById('details').textContent = {literal};\n\
         document.getElementById('details').hidden = false;"
    )) {
        eprintln!("{message}\n{err}");
        let _ = window.set_title("GYUMU-UI – 起動できませんでした");
    }
}

fn start_worker(window: WebviewWindow, state: Arc<LaunchState>, args: Result<LaunchArgs, String>) {
    let local_data = window.path().local_data_dir().ok();
    let mut worker = state.worker.lock().unwrap();
    if state.closing.load(Ordering::Acquire) {
        return;
    }
    let launch_window = window.clone();
    let launch_state = Arc::clone(&state);
    match thread::Builder::new()
        .name("gyumu-launch".into())
        .spawn(move || {
            let result = std::panic::catch_unwind(|| {
                args.and_then(|args| launch_server(args, &launch_state.closing, local_data))
            })
            .unwrap_or_else(|_| Err("gyumu CLI の起動処理が中断されました。".into()));
            let destination = result.map(|server| {
                debug_assert!(!server.reconnected || server._child.is_none());
                let url = server.url.clone();
                *launch_state.server.lock().unwrap() = Some(server);
                url
            });
            if launch_state.closing.load(Ordering::Acquire) {
                return;
            }
            let ui_window = launch_window.clone();
            let ui_state = Arc::clone(&launch_state);
            if let Err(err) = launch_window.run_on_main_thread(move || {
                if ui_state.closing.load(Ordering::Acquire) {
                    return;
                }
                match destination {
                    Err(err) => show_launch_error(&ui_window, &err),
                    Ok(url) => {
                        let remote = CapabilityBuilder::new("desktop-server")
                            .local(false)
                            .window("main")
                            .remote(format!("{}/*", url.origin().ascii_serialization()))
                            .permission("allow-desktop-action");
                        if let Err(err) = ui_window
                            .add_capability(remote)
                            .and_then(|()| ui_window.navigate(url))
                        {
                            ui_state.server.lock().unwrap().take();
                            show_launch_error(
                                &ui_window,
                                &format!("gyumu CLI の画面を開けませんでした。\n{err}"),
                            );
                        }
                    }
                }
            }) {
                launch_state.server.lock().unwrap().take();
                eprintln!("起動結果を表示できませんでした。{err}");
            }
        }) {
        Ok(handle) => *worker = Some(handle),
        Err(err) => show_launch_error(
            &window,
            &format!("CLI 起動スレッドを開始できませんでした。\n{err}"),
        ),
    }
}

fn stop_server(window: &WebviewWindow, url: &Url) -> Result<(), String> {
    let token = url
        .query_pairs()
        .find(|(key, _)| key == "token")
        .map(|(_, value)| value.into_owned())
        .or_else(|| {
            window
                .cookies_for_url(url.clone())
                .ok()?
                .into_iter()
                .find(|cookie| cookie.name() == "gyumu_session")
                .map(|cookie| cookie.value().to_owned())
        })
        .ok_or("バックグラウンドを終了するには GYUMU の認証が必要です。")?;
    let host = match url.host() {
        Some(Host::Ipv4(ip)) => IpAddr::from(ip),
        Some(Host::Ipv6(ip)) => IpAddr::from(ip),
        _ => IpAddr::from(Ipv4Addr::LOCALHOST),
    };
    let port = url
        .port_or_known_default()
        .ok_or("接続ポートを取得できませんでした。")?;
    let address = SocketAddr::new(host, port);
    let response = server_info::request(address, &address.to_string(), &token, Some(true))
        .map_err(|err| format!("バックグラウンドを終了できませんでした。 {err}"))?;
    if response["stopped_background"] != true {
        return Err("バックグラウンドを終了できませんでした。".into());
    }
    Ok(())
}

#[tauri::command]
async fn desktop_action(
    window: WebviewWindow,
    state: tauri::State<'_, Arc<LaunchState>>,
    action: String,
) -> Result<(), String> {
    let url = window.url().map_err(|err| err.to_string())?;
    let server_url = state
        .server
        .lock()
        .unwrap()
        .as_ref()
        .map(|server| server.url.clone());
    let on_server = server_url
        .as_ref()
        .is_some_and(|server| is_server_origin(&url, server));
    if window.label() != "main" || !(on_server || is_bundled(&url)) {
        return Err("このページからウィンドウを操作できません。".into());
    }

    match action.as_str() {
        "minimize" => window.minimize(),
        "toggle_maximize" => {
            if window.is_maximized().map_err(|err| err.to_string())? {
                window.unmaximize()
            } else {
                window.maximize()
            }
        }
        "start_dragging" => window.start_dragging(),
        "close_keep_background" => {
            if on_server {
                if let Some(child) = state
                    .server
                    .lock()
                    .unwrap()
                    .as_mut()
                    .and_then(|server| server._child.as_mut())
                {
                    child
                        .detach()
                        .map_err(|err| format!("バックグラウンドで継続できませんでした。 {err}"))?;
                }
            }
            state.close_confirmed.store(true, Ordering::Release);
            window.close()
        }
        "close_stop_all" if on_server => {
            let shutdown_window = window.clone();
            let server_url = server_url.unwrap();
            tauri::async_runtime::spawn_blocking(move || {
                stop_server(&shutdown_window, &server_url)
            })
            .await
            .map_err(|err| err.to_string())??;
            state.close_confirmed.store(true, Ordering::Release);
            window.close()
        }
        _ => return Err("未対応のウィンドウ操作です。".into()),
    }
    .map_err(|err| err.to_string())
}

fn main() {
    let state = Arc::new(LaunchState::default());
    let app_state = Arc::clone(&state);
    let args = Mutex::new(Some(parse_args()));
    let app = tauri::Builder::default()
        .manage(Arc::clone(&state))
        .invoke_handler(tauri::generate_handler![desktop_action])
        .setup(move |app| {
            let navigation_state = Arc::clone(&app_state);
            let popup_state = Arc::clone(&app_state);
            let event_state = Arc::clone(&app_state);
            let window = WebviewWindowBuilder::from_config(app, &app.config().app.windows[0])?
                .initialization_script(include_str!("desktop.js"))
                .on_navigation(move |url| {
                    is_bundled(url)
                        || navigation_state
                            .server
                            .lock()
                            .unwrap()
                            .as_ref()
                            .is_some_and(|server| is_server_origin(url, &server.url))
                })
                .on_new_window(move |url, _| {
                    if matches!(url.scheme(), "http" | "https")
                        && !is_bundled(&url)
                        && !popup_state
                            .server
                            .lock()
                            .unwrap()
                            .as_ref()
                            .is_some_and(|server| is_server_origin(&url, &server.url))
                    {
                        process::open_external(url);
                    }
                    NewWindowResponse::Deny
                })
                .on_page_load(move |window, payload| {
                    if payload.event() == PageLoadEvent::Finished && is_bundled(payload.url()) {
                        if let Some(args) = args.lock().unwrap().take() {
                            start_worker(window, Arc::clone(&app_state), args);
                        }
                    }
                })
                .build()?;
            let event_window = window.clone();
            window.on_window_event(move |event| {
                if let WindowEvent::CloseRequested { api, .. } = event {
                    if !event_state.close_confirmed.load(Ordering::Acquire) {
                        api.prevent_close();
                        let _ = event_window.eval(
                            "if (window.__gyumuRequestClose) window.__gyumuRequestClose(); \
                             else window.__GYUMU_DESKTOP__.close(false).catch(console.error);",
                        );
                    }
                }
            });
            Ok(())
        })
        .build(tauri::generate_context!())
        .expect("failed to build GYUMU-UI Tauri application");

    app.run(move |_handle, event| {
        if matches!(event, RunEvent::Exit) {
            state.shutdown();
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(windows)]
    #[test]
    fn explicit_binary_requires_an_existing_exe() {
        let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        assert!(resolve_gyumu_binary(Some(manifest_dir.join("missing.exe"))).is_err());
        assert!(resolve_gyumu_binary(Some(manifest_dir.join("Cargo.toml"))).is_err());
        assert!(resolve_gyumu_binary(Some(env::current_exe().unwrap())).is_ok());
    }

    #[test]
    fn loopback_validation_supports_ipv4_ipv6_and_localhost() {
        for address in [
            "http://127.0.0.1:8770/",
            "http://127.42.0.9:8770/",
            "http://[::1]:8770/",
            "http://localhost:8770/",
        ] {
            assert!(
                validate_loopback(&Url::parse(address).unwrap()).is_ok(),
                "{address}"
            );
        }
        for address in [
            "http://192.0.2.1:8770/",
            "http://[::2]:8770/",
            "http://localhost.example:8770/",
            "http://tauri.localhost:8770/",
            "https://localhost:8770/",
            "http://user:password@localhost:8770/",
            "http://localhost:0/",
            "file:///localhost",
        ] {
            assert!(
                validate_loopback(&Url::parse(address).unwrap()).is_err(),
                "{address}"
            );
        }
    }

    #[test]
    fn navigation_uses_exact_server_origin_and_bundled_origins() {
        let server = Url::parse("http://127.0.0.1:8770/?token=startup").unwrap();
        let same = Url::parse("http://127.0.0.1:8770/api").unwrap();
        assert!(is_server_origin(&same, &server));
        for address in [
            "https://127.0.0.1:8770/",
            "http://127.0.0.1:8771/",
            "http://localhost:8770/",
            "http://[::1]:8770/",
            "http://example.com:8770/",
        ] {
            assert!(
                !is_server_origin(&Url::parse(address).unwrap(), &server),
                "{address}"
            );
        }
        for address in [
            "tauri://localhost/",
            "http://tauri.localhost/",
            "https://tauri.localhost/",
        ] {
            assert!(is_bundled(&Url::parse(address).unwrap()), "{address}");
        }
        for address in [
            "tauri://example.com/",
            "tauri://localhost:8770/",
            "http://tauri.localhost:8770/",
            "https://tauri.localhost.example/",
            "http://localhost/",
        ] {
            assert!(!is_bundled(&Url::parse(address).unwrap()), "{address}");
        }
    }

    #[test]
    fn startup_url_requires_loopback_port_root_and_token() {
        for address in [
            "http://127.0.0.1:8770/?token=startup",
            "http://[::1]:8770/?token=startup",
            "http://localhost:80/?token=startup",
        ] {
            assert_eq!(
                parse_startup_url(address).unwrap().query(),
                Some("token=startup")
            );
        }
        for address in [
            "http://localhost/?token=startup",
            "http://localhost:8770/",
            "http://localhost:8770/?token=",
            "http://localhost:8770/?token=startup&token=second",
            "http://localhost:8770/path?token=startup",
            "http://localhost:8770/?token=startup#fragment",
            "http://example.com:8770/?token=startup",
            "https://localhost:8770/?token=startup",
            "http://[",
        ] {
            assert!(parse_startup_url(address).is_err(), "{address}");
        }
    }

    #[test]
    fn startup_scan_skips_logs_and_leaves_following_output_for_drain() {
        let input = b"log\r\n\xff\r\nhttp://[::1]:8770/?token=startup\r\nmore\n";
        let mut reader = BufReader::with_capacity(5, &input[..]);
        assert_eq!(
            scan_startup_url(&mut reader).unwrap().host_str(),
            Some("[::1]")
        );
        let mut rest = String::new();
        reader.read_to_string(&mut rest).unwrap();
        assert_eq!(rest, "more\n");

        let input = format!(
            "{}http://localhost:8770/?token=startup\n",
            "log\n".repeat(STARTUP_SCAN_LIMIT)
        );
        assert!(scan_startup_url(&mut input.as_bytes()).is_err());
    }

    #[test]
    fn line_reading_bounds_allocation_and_handles_eof() {
        let mut input = vec![b'x'; STARTUP_LINE_LIMIT];
        input.extend_from_slice(b"\nlast");
        let mut reader = BufReader::with_capacity(256, input.as_slice());
        let mut line = Vec::with_capacity(STARTUP_LINE_LIMIT);
        assert!(read_bounded_line(&mut reader, &mut line).unwrap());
        assert_eq!(line.len(), STARTUP_LINE_LIMIT);
        assert!(read_bounded_line(&mut reader, &mut line).unwrap());
        assert_eq!(line, b"last");
        assert!(!read_bounded_line(&mut reader, &mut line).unwrap());

        let oversized = vec![b'x'; STARTUP_LINE_LIMIT * 2];
        let mut reader = BufReader::with_capacity(256, oversized.as_slice());
        let err = read_bounded_line(&mut reader, &mut line).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        assert_eq!(line.len(), STARTUP_LINE_LIMIT);
        assert_eq!(line.capacity(), STARTUP_LINE_LIMIT);
    }

    #[test]
    fn stderr_keeps_only_the_tail() {
        let input: Vec<_> = (0..(STDERR_LIMIT * 3 + 213))
            .map(|index| (index % 251) as u8)
            .collect();
        let tail = Mutex::new(VecDeque::new());
        drain_stderr(input.as_slice(), &tail);
        assert_eq!(
            tail.into_inner().unwrap(),
            &input[input.len() - STDERR_LIMIT..]
        );
    }

    #[cfg(windows)]
    #[test]
    fn managed_child_starts_and_is_reaped() {
        let mut command = Command::new(env::var_os("ComSpec").unwrap());
        command
            .args(["/d", "/c", "set /p reply=ready"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped());
        let mut child = ManagedChild::spawn(&mut command).unwrap();
        let mut prompt = [0; 5];
        child
            .process
            .stdout
            .as_mut()
            .unwrap()
            .read_exact(&mut prompt)
            .unwrap();
        assert_eq!(&prompt, b"ready");
        assert!(child.process.try_wait().unwrap().is_none());
        let status = child.stop().unwrap();
        assert_eq!(child.process.try_wait().unwrap(), Some(status));
    }

    #[test]
    fn managed_child_can_outlive_its_owner() {
        #[cfg(windows)]
        let mut command = {
            let mut command = Command::new(env::var_os("ComSpec").unwrap());
            command.args(["/d", "/c", "set /p value=ready && echo alive"]);
            command
        };
        #[cfg(unix)]
        let mut command = {
            let mut command = Command::new("/bin/sh");
            command.args(["-c", "printf ready; read value; printf 'alive\\n'"]);
            command
        };
        command.stdin(Stdio::piped()).stdout(Stdio::piped());
        let mut child = ManagedChild::spawn(&mut command).unwrap();
        let mut input = child.process.stdin.take().unwrap();
        let mut output = child.process.stdout.take().unwrap();
        let mut ready = [0; 5];
        output.read_exact(&mut ready).unwrap();
        assert_eq!(&ready, b"ready");
        child.detach().unwrap();
        drop(child);
        {
            use std::io::Write;
            input.write_all(b"exit\r\n").unwrap();
        }
        drop(input);
        let mut response = String::new();
        output.read_to_string(&mut response).unwrap();
        assert_eq!(response.trim(), "alive");
    }

    #[test]
    fn reconnect_checks_project_token_and_health_pid() {
        use std::io::Write;
        use std::net::TcpListener;

        let dir = env::temp_dir().join(format!("gyumu-ui-probe-{}", std::process::id()));
        fs::create_dir(&dir).unwrap();
        let project = dir.canonicalize().unwrap();
        let descriptor = server_info::descriptor_path(&dir, &project);
        assert!(reconnect(&project, &dir).is_none());

        for accepted in [true, false] {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let address = listener.local_addr().unwrap();
            let url = server_info::server_url(address, "startup-token");
            let value = serde_json::json!({
                "pid": 123, "host": address.ip(), "port": address.port(),
                "url": url, "token": "startup-token", "project_root": project,
            });
            fs::write(&descriptor, value.to_string()).unwrap();
            let responder = thread::spawn(move || {
                let (mut stream, _) = listener.accept().unwrap();
                let mut lines = BufReader::new(&stream).lines();
                assert_eq!(lines.next().unwrap().unwrap(), "GET /api/health HTTP/1.1");
                assert!(lines
                    .map(|line| line.unwrap())
                    .take_while(|line| !line.is_empty())
                    .any(|line| line == "X-GYUMU-Token: startup-token"));
                let pid = if accepted { 123 } else { 456 };
                write!(
                    stream,
                    "HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n{{\"ok\":true,\"pid\":{pid}}}"
                )
                .unwrap();
            });
            let reconnected = reconnect(&project, &dir);
            responder.join().unwrap();
            if accepted {
                let server = reconnected.unwrap();
                assert!(server.reconnected && server._child.is_none());
                assert_eq!(server.url.as_str(), url);
            } else {
                assert!(reconnected.is_none());
            }
        }
        fs::write(&descriptor, b"{\"url\":\"http://192.0.2.1/\"}").unwrap();
        assert!(reconnect(&project, &dir).is_none());
        fs::remove_file(descriptor).unwrap();
        fs::remove_dir(dir).unwrap();
    }
}
