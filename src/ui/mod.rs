mod pty_hub;
mod settings;
mod shutdown;
mod ws;

use std::io::{self, Read, Write};
use std::net::{IpAddr, Ipv4Addr, TcpListener, TcpStream};
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use uuid::Uuid;

use crate::core::error::{GyumuError, Result};

use settings::Settings;
use ws::WsHub;

const GYUMU_VERSION: &str = env!("CARGO_PKG_VERSION");
const UI_VERSION: &str = "0.1.0";
const INDEX: &str = include_str!("index.html");
const HEADER_LIMIT: usize = 16 * 1024;
const BODY_LIMIT: usize = 1024 * 1024;
const READ_TIMEOUT: Duration = Duration::from_secs(5);
const BASE64: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

pub(crate) fn serve(
    project_root: &Path,
    data_dir: Option<&Path>,
    host: &str,
    port: u16,
    open: bool,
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
    let authority = listener.local_addr()?.to_string();
    let origin = format!(
        "http://{}",
        authority.strip_suffix(":80").unwrap_or(&authority)
    );
    let shutdown = shutdown::install()?;
    let settings = Arc::new(Mutex::new(Settings::new(project_root, data_dir)?));
    let pty_hub = Arc::new(pty_hub::PortablePtyHub::new(Arc::clone(&settings)));
    let hub = Arc::new(WsHub::new(pty_hub.clone()));
    pty_hub.bind_hub(Arc::clone(&hub));
    if shutdown.requested() {
        return Ok(());
    }
    let url = format!("http://{authority}/");
    println!("{url}");
    io::stdout().flush()?;
    if open && open_browser(&url).is_err() {
        eprintln!("Could not open a browser. Open the displayed URL.");
    }
    thread::scope(|scope| {
        while !shutdown.requested() {
            match listener.accept() {
                Ok((mut stream, _)) => {
                    let (authority, origin, settings, hub, pty_hub) = (
                        &authority,
                        &origin,
                        settings.as_ref(),
                        hub.as_ref(),
                        pty_hub.as_ref(),
                    );
                    scope.spawn(move || {
                        if stream.set_nonblocking(false).is_ok()
                            && stream.set_write_timeout(Some(READ_TIMEOUT)).is_ok()
                        {
                            match handle(&mut stream, authority, origin, settings, hub, pty_hub) {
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
                    return Err(err.into());
                }
            }
        }
        Ok(())
    })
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
}

impl Response {
    fn json(status: &'static str, value: Value) -> Self {
        Self {
            status,
            content_type: "application/json",
            body: value.to_string().into_bytes(),
            nonce: None,
        }
    }

    fn error(status: &'static str, message: &str) -> Self {
        Self::json(status, json!({ "error": message }))
    }

    fn write(self, stream: &mut TcpStream) -> io::Result<()> {
        let inline = self
            .nonce
            .map_or_else(|| "'none'".to_owned(), |nonce| format!("'nonce-{nonce}'"));
        write!(
            stream,
            "HTTP/1.1 {}\r\nContent-Type: {}\r\nContent-Length: {}\r\n\
             Connection: close\r\nCache-Control: no-store\r\nX-Content-Type-Options: nosniff\r\n\
             Referrer-Policy: no-referrer\r\nCross-Origin-Resource-Policy: same-origin\r\n\
             Content-Security-Policy: default-src 'none'; script-src {inline}; style-src {inline} 'unsafe-inline'; img-src 'self' data: blob:; connect-src 'self' ws://127.0.0.1:* ws://localhost:*; base-uri 'none'; frame-ancestors 'none'; form-action 'none'\r\n\r\n",
            self.status,
            self.content_type,
            self.body.len(),
        )?;
        stream.write_all(&self.body)
    }
}

fn handle(
    stream: &mut TcpStream,
    authority: &str,
    origin: &str,
    settings: &Mutex<Settings>,
    hub: &WsHub,
    pty_hub: &pty_hub::PortablePtyHub,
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
    if path == "/ws" {
        if method != "GET"
            || !upgrade.is_some_and(|value| value.eq_ignore_ascii_case("websocket"))
            || !connection_upgrade
            || ws_version != Some("13")
        {
            return Err(bad());
        }
        let accept = ws_key.and_then(ws::accept_key).ok_or_else(bad)?;
        let _ = hub.serve(stream, &bytes[header_end + 4..], &accept);
        return Ok(None);
    }
    let has_json = matches!(method, "POST" | "PUT")
        && !(method == "POST"
            && length == 0
            && ((path.starts_with("/api/bodies/")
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
    if method == "GET" && path == "/" {
        let nonce = Uuid::new_v4().simple().to_string();
        return Ok(Some(Response {
            status: "200 OK",
            content_type: "text/html; charset=utf-8",
            body: INDEX.replace("GYUMU_NONCE", &nonce).into_bytes(),
            nonce: Some(nonce),
        }));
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
    let settings = settings.lock().unwrap();
    let value = settings
        .route(&method, &path, body)
        .map_err(error_response)?;
    if changes {
        if let Ok(live) = settings.live_pty_targets() {
            hub.reconcile_pty(&live);
        }
        hub.changed(&method, &path);
    }
    drop(settings);
    if method == "POST"
        && value["human"] == true
        && let Some(message) = value["message"].as_str()
    {
        let parts: Vec<_> = path.split('/').collect();
        if let ["", "api", "bodies", target, "chat"]
        | ["", "api", "teams", _, "bodies", target, "chat"] = parts.as_slice()
        {
            pty_hub.send_workspace_chat(target, message);
        }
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

fn error_response(error: GyumuError) -> Response {
    // Parser errors and tool diagnostics may contain raw configuration or credentials.
    let (status, message) = match error {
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
