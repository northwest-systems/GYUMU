mod pty_hub;
mod pty_tmux;
mod server_info;
mod shells;
pub(crate) use pty_hub::osc7501_capabilities;
pub(crate) use pty_tmux::send_osc_reply;
mod settings;
mod shutdown;
mod ws;

use std::fs::{self, OpenOptions};
use std::io::{self, Read, Write};
use std::net::{IpAddr, Ipv4Addr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use uuid::Uuid;

use crate::core::error::{GyumuError, Result};

use settings::Settings;
use ws::WsHub;

pub(crate) use settings::workspace_status;

const GYUMU_VERSION: &str = env!("CARGO_PKG_VERSION");
const UI_VERSION: &str = env!("CARGO_PKG_VERSION");
const INDEX: &str = include_str!("index.html");

fn embedded_icon_gif(path: &str) -> Option<&'static [u8]> {
    match path {
        "/assets/icons/base-idle.gif" => Some(include_bytes!("assets/icons/base-idle.gif")),
        "/assets/icons/base-ask.gif" => Some(include_bytes!("assets/icons/base-ask.gif")),
        "/assets/icons/base-running.gif" => Some(include_bytes!("assets/icons/base-running.gif")),
        "/assets/icons/base-stop.gif" => Some(include_bytes!("assets/icons/base-stop.gif")),
        "/assets/icons/universal-idle.gif" => {
            Some(include_bytes!("assets/icons/universal-idle.gif"))
        }
        "/assets/icons/universal-ask.gif" => Some(include_bytes!("assets/icons/universal-ask.gif")),
        "/assets/icons/universal-running.gif" => {
            Some(include_bytes!("assets/icons/universal-running.gif"))
        }
        "/assets/icons/universal-stop.gif" => {
            Some(include_bytes!("assets/icons/universal-stop.gif"))
        }
        "/assets/icons/manager-idle.gif" => Some(include_bytes!("assets/icons/manager-idle.gif")),
        "/assets/icons/manager-ask.gif" => Some(include_bytes!("assets/icons/manager-ask.gif")),
        "/assets/icons/manager-running.gif" => {
            Some(include_bytes!("assets/icons/manager-running.gif"))
        }
        "/assets/icons/manager-stop.gif" => Some(include_bytes!("assets/icons/manager-stop.gif")),
        _ => None,
    }
}
const LOGIN: &str = r#"<!doctype html><html lang="ja"><meta charset="utf-8">
<title>GYUMU の認証</title><h1>GYUMU の認証</h1>
<form method="get" action="/"><label>起動時に表示されたトークン
<input name="token" type="password" required autocomplete="off"></label>
<button>接続</button></form></html>"#;
const HEADER_LIMIT: usize = 16 * 1024;
const BODY_LIMIT: usize = 1024 * 1024;
const READ_TIMEOUT: Duration = Duration::from_secs(5);
const BASE64: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

pub(crate) fn encode_base64(bytes: &[u8]) -> String {
    let mut encoded = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let first = chunk[0];
        let second = chunk.get(1).copied().unwrap_or_default();
        encoded.push(char::from(BASE64[(first >> 2) as usize]));
        encoded.push(char::from(
            BASE64[(((first & 3) << 4) | (second >> 4)) as usize],
        ));
        let third = chunk.get(2).copied().unwrap_or_default();
        encoded.push(if chunk.len() > 1 {
            char::from(BASE64[(((second & 15) << 2) | (third >> 6)) as usize])
        } else {
            '='
        });
        encoded.push(if chunk.len() == 3 {
            char::from(BASE64[(third & 63) as usize])
        } else {
            '='
        });
    }
    encoded
}

pub(crate) fn serve(
    project_root: &Path,
    data_dir: Option<&Path>,
    host: &str,
    port: u16,
    open: bool,
    ephemeral: bool,
) -> Result<()> {
    let address = if host.eq_ignore_ascii_case("localhost") {
        IpAddr::V4(Ipv4Addr::LOCALHOST)
    } else {
        host.strip_prefix('[')
            .and_then(|value| value.strip_suffix(']'))
            .unwrap_or(host)
            .parse::<IpAddr>()
            .ok()
            .filter(IpAddr::is_loopback)
            .ok_or_else(|| {
                GyumuError::InvalidArgument("--host must be a loopback address".into())
            })?
    };
    let listener = TcpListener::bind((address, port))?;
    listener.set_nonblocking(true)?;
    let local_addr = listener.local_addr()?;
    let authority = local_addr.to_string();
    let origin = format!(
        "http://{}",
        authority.strip_suffix(":80").unwrap_or(&authority)
    );
    let shutdown = shutdown::install()?;
    let settings = Settings::new(project_root, data_dir)?;
    let _server_lock = ServerDescriptor::lock(&settings)?;
    let settings = Arc::new(Mutex::new(settings));
    let pty_hub = Arc::new(pty_hub::PortablePtyHub::new(Arc::clone(&settings)));
    let hub = Arc::new(WsHub::new(pty_hub.clone()));
    pty_hub.bind_hub(Arc::downgrade(&hub));
    let mut token = [0u8; 32];
    getrandom::fill(&mut token).map_err(|error| io::Error::other(error.to_string()))?;
    let token = hex::encode(token);
    if shutdown.requested() {
        return Ok(());
    }
    let url = server_info::server_url(local_addr, &token);
    let descriptor = {
        let settings = settings.lock().unwrap();
        ServerDescriptor::publish(&settings, &url, &token, local_addr)?
    };
    println!("{url}");
    io::stdout().flush()?;
    if open && open_browser(&url).is_err() {
        eprintln!("Could not open a browser. Open the displayed URL.");
    }
    let result = thread::scope(|scope| {
        let result = loop {
            if shutdown.requested() {
                break Ok(());
            }
            match listener.accept() {
                Ok((mut stream, _)) => {
                    let (authority, origin, token, settings, hub, pty_hub) = (
                        &authority,
                        &origin,
                        &token,
                        settings.as_ref(),
                        hub.as_ref(),
                        pty_hub.as_ref(),
                    );
                    let descriptor = &descriptor;
                    scope.spawn(move || {
                        if stream.set_nonblocking(false).is_ok()
                            && stream.set_write_timeout(Some(READ_TIMEOUT)).is_ok()
                        {
                            match handle(
                                &mut stream,
                                authority,
                                origin,
                                token,
                                settings,
                                hub,
                                pty_hub,
                                descriptor,
                                ephemeral,
                            ) {
                                Ok(Some(response)) | Err(response) => {
                                    let _ = response.write(&mut stream);
                                }
                                Ok(None) => {}
                            }
                        }
                    });
                }
                Err(err) if err.kind() == io::ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(30));
                }
                Err(err) if err.kind() == io::ErrorKind::Interrupted => {}
                Err(err) => {
                    shutdown.stop();
                    break Err(err.into());
                }
            }
        };
        hub.disconnect_all();
        result
    });
    pty_hub.shutdown_all();
    result
}

struct ServerDescriptor {
    path: PathBuf,
    token: String,
}

impl ServerDescriptor {
    fn lock(settings: &Settings) -> Result<fs::File> {
        let path =
            server_info::descriptor_path(&settings.data, &settings.project).with_extension("lock");
        // Keep the lock file so all server processes lock the same inode.
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(path)?;
        match file.try_lock() {
            Ok(()) => Ok(file),
            Err(fs::TryLockError::WouldBlock) => Err(GyumuError::Conflict(
                "A GYUMU UI server is already running for this project.".into(),
            )),
            Err(fs::TryLockError::Error(error)) => Err(error.into()),
        }
    }

    fn publish(
        settings: &Settings,
        url: &str,
        token: &str,
        address: std::net::SocketAddr,
    ) -> Result<Self> {
        let path = server_info::descriptor_path(&settings.data, &settings.project);
        let temporary = settings
            .data
            .join(format!(".gyumu-ui-{}.tmp", Uuid::new_v4()));
        let value = json!({
            "pid": std::process::id(), "url": url, "host": address.ip().to_string(),
            "port": address.port(), "token": token, "project_root": settings.project,
        });
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let result = (|| -> io::Result<()> {
            let mut file = options.open(&temporary)?;
            file.write_all(value.to_string().as_bytes())?;
            file.sync_all()?;
            drop(file);
            fs::rename(&temporary, &path)
        })();
        if result.is_err() {
            let _ = fs::remove_file(&temporary);
        }
        result?;
        Ok(Self {
            path,
            token: token.into(),
        })
    }

    fn remove(&self) {
        if fs::read(&self.path)
            .ok()
            .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
            .is_some_and(|value| value["token"] == self.token)
        {
            let _ = fs::remove_file(&self.path);
        }
    }
}

impl Drop for ServerDescriptor {
    fn drop(&mut self) {
        self.remove();
    }
}

pub(crate) fn stop(project: &Path, data: Option<&Path>) -> Result<()> {
    let project = project.canonicalize()?;
    let data = crate::core::config::DataPaths::user_data_root(data)?;
    let server = server_info::ServerInfo::read(&data, &project)?;
    if !server.healthy() {
        return Err(GyumuError::NotFound("Running GYUMU UI server.".into()));
    }
    let result = server_info::request(
        server.address,
        &server.address.to_string(),
        &server.token,
        Some(true),
    )?;
    if result["stopped_background"] != true {
        return Err(io::Error::other("GYUMU UI server did not stop background sessions.").into());
    }
    Ok(())
}

fn open_browser(url: &str) -> io::Result<()> {
    let launch = |program: &str, args: &[&str]| {
        Command::new(program)
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .env_remove("GYUMU_LEASE_TOKEN")
            .spawn()
    };
    let windows_browser = || launch("rundll32.exe", &["url.dll,FileProtocolHandler", url]);
    let mut child = if cfg!(windows) {
        windows_browser()
    } else if cfg!(target_os = "macos") {
        launch("open", &[url])
    } else if cfg!(target_os = "linux") && std::env::var_os("WSL_INTEROP").is_some() {
        windows_browser().or_else(|_| launch("xdg-open", &[url]))
    } else {
        launch("xdg-open", &[url])
    }?;
    thread::spawn(move || {
        if !child.wait().is_ok_and(|status| status.success()) {
            eprintln!("Could not open a browser. Open the displayed URL.");
        }
    });
    Ok(())
}

struct Response {
    status: &'static str,
    content_type: &'static str,
    body: Vec<u8>,
    nonce: Option<String>,
    headers: String,
    allow_form: bool,
}

impl Response {
    fn json(status: &'static str, value: Value) -> Self {
        Self {
            status,
            content_type: "application/json",
            body: value.to_string().into_bytes(),
            nonce: None,
            headers: String::new(),
            allow_form: false,
        }
    }

    fn html(body: String, nonce: Option<String>) -> Self {
        Self {
            status: "200 OK",
            content_type: "text/html; charset=utf-8",
            body: body.into_bytes(),
            nonce,
            headers: String::new(),
            allow_form: false,
        }
    }

    fn gif(body: &'static [u8]) -> Self {
        Self {
            status: "200 OK",
            content_type: "image/gif",
            body: body.to_vec(),
            nonce: None,
            headers: String::new(),
            allow_form: false,
        }
    }

    fn error(status: &'static str, message: &str) -> Self {
        Self::json(status, json!({ "error": message }))
    }

    fn write(self, stream: &mut TcpStream) -> io::Result<()> {
        let inline = self
            .nonce
            .map_or_else(|| "'none'".to_owned(), |nonce| format!("'nonce-{nonce}'"));
        let form = if self.allow_form { "'self'" } else { "'none'" };
        write!(
            stream,
            "HTTP/1.1 {}\r\nContent-Type: {}\r\nContent-Length: {}\r\n\
             Connection: close\r\nCache-Control: no-store\r\nX-Content-Type-Options: nosniff\r\n\
             Referrer-Policy: no-referrer\r\nCross-Origin-Resource-Policy: same-origin\r\n\
             Content-Security-Policy: default-src 'none'; script-src {inline}; style-src {inline}; img-src 'self' data: blob:; connect-src 'self' ws://{}; base-uri 'none'; frame-ancestors 'none'; form-action {form}\r\n{}\r\n",
            self.status,
            self.content_type,
            self.body.len(),
            stream.local_addr()?,
            self.headers,
        )?;
        stream.write_all(&self.body)
    }
}

fn handle(
    stream: &mut TcpStream,
    authority: &str,
    origin: &str,
    token: &str,
    settings: &Mutex<Settings>,
    hub: &WsHub,
    pty_hub: &pty_hub::PortablePtyHub,
    descriptor: &ServerDescriptor,
    ephemeral: bool,
) -> std::result::Result<Option<Response>, Response> {
    let bad = || Response::error("400 Bad Request", "Invalid HTTP request.");
    let forbidden = || Response::error("403 Forbidden", "Same-origin access required.");
    let deadline = Instant::now() + READ_TIMEOUT;
    let mut bytes = Vec::new();
    let mut chunk = [0; 4096];
    let header_end = loop {
        if let Some(end) = bytes.windows(4).position(|part| part == b"\r\n\r\n") {
            if end + 4 <= HEADER_LIMIT {
                break end;
            }
        }
        if bytes.len() >= HEADER_LIMIT {
            return Err(Response::error(
                "431 Request Header Fields Too Large",
                "HTTP headers are too large.",
            ));
        }
        let count = read_before(stream, &mut chunk, deadline).map_err(|_| bad())?;
        bytes.extend_from_slice(&chunk[..count]);
    };

    let headers = std::str::from_utf8(&bytes[..header_end]).map_err(|_| bad())?;
    let mut lines = headers.split("\r\n");
    let mut parts = lines.next().ok_or_else(bad)?.split(' ');
    let (Some(method), Some(path), Some("HTTP/1.1"), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return Err(bad());
    };
    let mut host = None;
    let mut request_origin = None;
    let mut length = None;
    let mut content_type = None;
    let mut upgrade = None;
    let mut connection_upgrade = false;
    let mut ws_key = None;
    let mut ws_version = None;
    let mut cookie = None;
    let mut header_token = None;
    for line in lines {
        let (name, value) = line.split_once(':').ok_or_else(bad)?;
        if name.is_empty()
            || !name
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
        {
            return Err(bad());
        }
        let value = value.trim_matches([' ', '\t']);
        if value
            .bytes()
            .any(|byte| byte.is_ascii_control() && byte != b'\t')
        {
            return Err(bad());
        }
        let name = name.to_ascii_lowercase();
        let slot = match name.as_str() {
            "host" => &mut host,
            "origin" => &mut request_origin,
            "content-length" => &mut length,
            "content-type" => &mut content_type,
            "upgrade" => &mut upgrade,
            "sec-websocket-key" => &mut ws_key,
            "sec-websocket-version" => &mut ws_version,
            "cookie" => &mut cookie,
            "x-gyumu-token" => &mut header_token,
            "transfer-encoding" => return Err(bad()),
            "connection" => {
                connection_upgrade |= value
                    .split(',')
                    .any(|token| token.trim().eq_ignore_ascii_case("upgrade"));
                continue;
            }
            _ => continue,
        };
        if slot.replace(value).is_some() {
            return Err(if matches!(name.as_str(), "host" | "origin") {
                forbidden()
            } else {
                bad()
            });
        }
    }
    let (path, query) = path
        .split_once('?')
        .map_or((path, None), |(path, query)| (path, Some(query)));
    let changes = matches!(method, "POST" | "PUT" | "DELETE");
    if !host.is_some_and(|host| host == authority || authority.strip_suffix(":80") == Some(host))
        || request_origin.is_some_and(|value| value != origin)
        || ((changes || path == "/ws") && request_origin.is_none())
    {
        return Err(forbidden());
    }
    if !matches!(method, "GET" | "POST" | "PUT" | "DELETE") {
        return Err(Response::error(
            "405 Method Not Allowed",
            "Unsupported method.",
        ));
    }
    let matches_token = |candidate: &str| {
        candidate.len() == token.len()
            && candidate
                .bytes()
                .zip(token.bytes())
                .fold(0, |diff, (left, right)| diff | (left ^ right))
                == 0
    };
    let authenticated = header_token.is_some_and(matches_token)
        || cookie.is_some_and(|value| {
            value.split(';').any(|pair| {
                pair.trim()
                    .strip_prefix("gyumu_session=")
                    .is_some_and(matches_token)
            })
        });
    if (path.starts_with("/api/") || path == "/ws") && !authenticated {
        return Err(Response::error(
            "401 Unauthorized",
            "GYUMU session required.",
        ));
    }
    let length = length.unwrap_or("0");
    if length.is_empty() || !length.bytes().all(|byte| byte.is_ascii_digit()) {
        return Err(bad());
    }
    let length = length.parse::<usize>().unwrap_or(usize::MAX);
    if length > BODY_LIMIT {
        return Err(Response::error(
            "413 Content Too Large",
            "Request body is too large.",
        ));
    }
    if matches!(method, "GET" | "DELETE") && length != 0 {
        return Err(bad());
    }
    if method == "GET" && path == "/api/update/check" {
        let failure = || Response::error("502 Bad Gateway", "GYUMU could not check for updates.");
        let result = crate::update::check_for_update(None, None).map_err(|_| failure())?;
        let value = serde_json::to_value(result).map_err(|_| failure())?;
        return Ok(Some(Response::json("200 OK", value)));
    }
    if path == "/ws" {
        if method != "GET"
            || !upgrade.is_some_and(|value| value.eq_ignore_ascii_case("websocket"))
            || !connection_upgrade
        {
            return Err(bad());
        }
        if ws_version != Some("13") {
            let mut response = bad();
            response.headers = "Sec-WebSocket-Version: 13\r\n".into();
            return Err(response);
        }
        let accept = ws_key.and_then(ws::accept_key).ok_or_else(bad)?;
        let _ = hub.serve(stream, &bytes[header_end + 4..], &accept);
        return Ok(None);
    }
    let has_json = matches!(method, "POST" | "PUT")
        && !(method == "POST"
            && length == 0
            && (path.starts_with("/api/machines/") && path.ends_with("/stop")
                || (path.starts_with("/api/bodies/")
                    && (path.ends_with("/stop") || path.ends_with("/rebirth")))
                || (path.starts_with("/api/teams/") && path.ends_with("/generation"))));
    if has_json
        && content_type
            .and_then(|value| value.split(';').next())
            .map(str::trim)
            .is_none_or(|value| !value.eq_ignore_ascii_case("application/json"))
    {
        return Err(Response::error(
            "415 Unsupported Media Type",
            "Use application/json for changes.",
        ));
    }
    if method == "GET"
        && let Some(bytes) = embedded_icon_gif(path)
    {
        return Ok(Some(Response::gif(bytes)));
    }
    if method == "GET" && path == "/" {
        if query
            .and_then(|value| value.strip_prefix("token="))
            .is_some_and(matches_token)
        {
            let mut response = Response::html(String::new(), None);
            response.status = "303 See Other";
            response.headers = format!(
                "Location: /\r\nSet-Cookie: gyumu_session={token}; HttpOnly; SameSite=Strict; Path=/\r\n"
            );
            return Ok(Some(response));
        }
        if !authenticated {
            let mut response = Response::html(LOGIN.into(), None);
            response.allow_form = true;
            return Ok(Some(response));
        }
        let nonce = Uuid::new_v4().simple().to_string();
        return Ok(Some(Response::html(
            INDEX.replace("GYUMU_NONCE", &nonce),
            Some(nonce),
        )));
    }
    let method = method.to_owned();
    let path = path.to_owned();
    let body_start = header_end + 4;
    let body_end = body_start + length;
    while bytes.len() < body_end {
        let remaining = (body_end - bytes.len()).min(chunk.len());
        let count = read_before(stream, &mut chunk[..remaining], deadline).map_err(|_| bad())?;
        bytes.extend_from_slice(&chunk[..count]);
    }
    let body = if has_json {
        serde_json::from_slice(&bytes[body_start..body_end])
            .map_err(|_| Response::error("400 Bad Request", "Invalid JSON body."))?
    } else {
        Value::Null
    };
    match (method.as_str(), path.as_str()) {
        ("GET", "/api/shells") => return Ok(Some(Response::json("200 OK", pty_hub.shells()))),
        ("GET", "/api/health") => {
            let (active, tmux) = pty_hub.counts();
            let ok = !shutdown::Shutdown.requested();
            return Ok(Some(Response::json(
                if ok {
                    "200 OK"
                } else {
                    "503 Service Unavailable"
                },
                json!({
                    "ok": ok, "pid": std::process::id(), "active_sessions": active,
                    "tmux_sessions": tmux, "version": GYUMU_VERSION,
                }),
            )));
        }
        ("POST", "/api/shutdown") => {
            #[derive(serde::Deserialize)]
            #[serde(deny_unknown_fields)]
            struct ShutdownRequest {
                stop_background: bool,
            }
            let request: ShutdownRequest = serde_json::from_value(body).map_err(|_| bad())?;
            if request.stop_background || ephemeral {
                let settings = settings.lock().unwrap();
                if request.stop_background {
                    pty_hub.stop_background().map_err(error_response)?;
                }
                shutdown::Shutdown.stop();
                drop(settings);
                hub.disconnect_all();
                pty_hub.shutdown_all();
                descriptor.remove();
            } else {
                hub.disconnect_all();
            }
            let result = if request.stop_background {
                json!({"ok": true, "stopped_background": true})
            } else {
                json!({"ok": true, "stopped_background": false, "kept_background": true})
            };
            return Ok(Some(Response::json("200 OK", result)));
        }
        _ => {}
    }
    let settings = settings.lock().unwrap();
    if changes && shutdown::Shutdown.requested() {
        return Err(Response::error(
            "503 Service Unavailable",
            "Server is stopping.",
        ));
    }
    let mut retired = Vec::new();
    let mut value = settings
        .route(&method, &path, body, |target, message| {
            if (target == crate::profile::SECRETARY_ID || pty_hub.has_tmux_target(target))
                && let Err(error) = pty_hub.ensure_running(&settings, target, &mut retired)
            {
                tracing::warn!("Could not start secretary PTY: {error}");
                return false;
            }
            pty_hub.send_workspace_chat(target, message)
        })
        .map_err(error_response)?;
    if changes && value["delivered"] != false {
        let secretary_edit = method == "PUT" && path == "/api/secretary";
        let persona_changed = secretary_edit && value["persona_changed"] == true;
        let workdir_changed = method == "PUT" && value["workdir_changed"] == true;
        let shell_changed = method == "PUT" && value["shell_changed"] == true;
        let mut live = settings.live_pty_targets().map_err(error_response)?;
        if secretary_edit && (persona_changed || workdir_changed || shell_changed) {
            live.remove(crate::profile::SECRETARY_ID);
        }
        if (workdir_changed || shell_changed) && path.starts_with("/api/teams/") {
            for key in ["bodies", "machines"] {
                for item in value[key].as_array().into_iter().flatten() {
                    if (workdir_changed || item["shell"].is_null())
                        && let Some(id) = item["id"].as_str()
                    {
                        live.remove(id);
                    }
                }
            }
        }
        if (path.ends_with("/generation") || path.ends_with("/rebirth") || shell_changed)
            && let Some(id) = value["id"].as_str()
        {
            live.remove(id);
        }
        retired.extend(pty_hub.remove_stopped(&live).map_err(error_response)?);
        if persona_changed && !workdir_changed && !shell_changed {
            let started =
                pty_hub.ensure_running(&settings, crate::profile::SECRETARY_ID, &mut retired);
            if let Err(error) = &started {
                tracing::warn!("Could not restart secretary PTY: {error}");
            } else {
                value["status"] = json!(settings::SessionStatus::Idle);
            }
            value["started"] = json!(started.is_ok());
        }
        if method == "PUT"
            && let Some(fields) = value.as_object_mut()
        {
            fields.remove("shell_changed");
            if path.starts_with("/api/teams/") {
                fields.remove("workdir_changed");
            }
        }
        hub.changed(&method, &path);
    }
    if method == "GET" && path == "/api/workspace" {
        value["tmux_targets"] = json!(pty_hub.persistent_targets());
        value["running_targets"] = json!(pty_hub.running_targets());
    }
    drop(settings);
    for session in retired {
        session.join();
    }
    Ok(Some(Response::json("200 OK", value)))
}

fn read_before(stream: &mut TcpStream, buffer: &mut [u8], deadline: Instant) -> io::Result<usize> {
    let timeout = deadline.saturating_duration_since(Instant::now());
    if timeout.is_zero() {
        return Err(io::ErrorKind::TimedOut.into());
    }
    stream.set_read_timeout(Some(timeout))?;
    match stream.read(buffer)? {
        0 => Err(io::ErrorKind::UnexpectedEof.into()),
        size => Ok(size),
    }
}

const INVALID_WORKDIR: &str = "The working directory must be an existing directory.";

fn error_response(error: GyumuError) -> Response {
    // Parser errors and tool diagnostics may contain raw configuration or credentials.
    let (status, message) = match error {
        GyumuError::InvalidArgument(message) if message == INVALID_WORKDIR => {
            ("400 Bad Request", INVALID_WORKDIR)
        }
        GyumuError::InvalidArgument(_) | GyumuError::Json(_) => (
            "400 Bad Request",
            "Check the submitted values and required fields.",
        ),
        GyumuError::NotFound(_) => ("404 Not Found", "The requested item was not found."),
        GyumuError::Conflict(_) => (
            "409 Conflict",
            "The item already exists or its state changed.",
        ),
        GyumuError::Unauthorized(_) => (
            "403 Forbidden",
            "The file or value cannot be accessed from the UI.",
        ),
        GyumuError::Unsupported(_) => (
            "503 Service Unavailable",
            "The configured runtime or operation is unavailable.",
        ),
        GyumuError::LimitExceeded(_) => {
            ("409 Conflict", "The operation exceeds a configured limit.")
        }
        GyumuError::TomlDe(_) => (
            "422 Unprocessable Content",
            "Check the saved TOML and the types of the edited fields.",
        ),
        _ => (
            "500 Internal Server Error",
            "GYUMU could not complete this request.",
        ),
    };
    Response::error(status, message)
}
