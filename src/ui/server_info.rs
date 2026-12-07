use std::fs;
use std::io::{self, Read, Write};
use std::net::{IpAddr, SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use serde_json::Value;

pub fn project_hash(project: &Path) -> String {
    let mut hash = 0xcbf29ce484222325_u64;
    for byte in project.as_os_str().as_encoded_bytes() {
        hash = (hash ^ u64::from(*byte)).wrapping_mul(0x100000001b3);
    }
    format!("{hash:016x}")
}

pub fn descriptor_path(data: &Path, project: &Path) -> PathBuf {
    data.join(format!("ui-server-{}.json", project_hash(project)))
}

pub struct ServerInfo {
    pub pid: u32,
    pub token: String,
    pub address: SocketAddr,
}

impl ServerInfo {
    pub fn read(data: &Path, project: &Path) -> io::Result<Self> {
        let invalid = || io::Error::new(io::ErrorKind::InvalidData, "Invalid UI server descriptor");
        let file = fs::File::open(descriptor_path(data, project))?;
        let value: Value = serde_json::from_reader(file.take(16 * 1024))?;
        if value["project_root"].as_str().map(Path::new) != Some(project) {
            return Err(invalid());
        }
        let token = value["token"].as_str().ok_or_else(invalid)?;
        let host = value["host"]
            .as_str()
            .and_then(|host| host.parse::<IpAddr>().ok())
            .filter(IpAddr::is_loopback)
            .ok_or_else(invalid)?;
        let port = value["port"]
            .as_u64()
            .and_then(|port| u16::try_from(port).ok())
            .filter(|port| *port != 0)
            .ok_or_else(invalid)?;
        let address = SocketAddr::new(host, port);
        let pid = value["pid"]
            .as_u64()
            .and_then(|pid| u32::try_from(pid).ok())
            .filter(|pid| *pid != 0)
            .ok_or_else(invalid)?;
        let url = server_url(address, token);
        if !valid_token(token) || value["url"] != url {
            return Err(invalid());
        }
        Ok(Self {
            pid,
            token: token.into(),
            address,
        })
    }

    pub fn healthy(&self) -> bool {
        request(self.address, &self.address.to_string(), &self.token, None)
            .is_ok_and(|value| value["ok"] == true && value["pid"] == self.pid)
    }
}

pub fn server_url(address: SocketAddr, token: &str) -> String {
    format!("http://{address}/?token={token}")
}

fn valid_token(token: &str) -> bool {
    !token.is_empty()
        && token
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
}

pub fn request(
    address: SocketAddr,
    authority: &str,
    token: &str,
    stop_background: Option<bool>,
) -> io::Result<Value> {
    if !address.ip().is_loopback()
        || !valid_token(token)
        || authority.is_empty()
        || authority
            .bytes()
            .any(|byte| byte.is_ascii_control() || byte == b' ')
    {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    let timeout = if stop_background == Some(true) {
        Duration::from_secs(10)
    } else {
        Duration::from_millis(500)
    };
    let deadline = Instant::now() + timeout;
    let mut stream = TcpStream::connect_timeout(&address, Duration::from_millis(500))?;
    stream.set_write_timeout(Some(timeout))?;
    if let Some(stop) = stop_background {
        let body = format!(r#"{{"stop_background":{stop}}}"#);
        write!(
            stream,
            "POST /api/shutdown HTTP/1.1\r\nHost: {authority}\r\n\
            Origin: http://{}\r\nX-GYUMU-Token: {token}\r\n\
            Content-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            authority.strip_suffix(":80").unwrap_or(authority),
            body.len()
        )?;
    } else {
        write!(
            stream,
            "GET /api/health HTTP/1.1\r\nHost: {authority}\r\n\
            X-GYUMU-Token: {token}\r\nConnection: close\r\n\r\n"
        )?;
    }
    let mut response = Vec::new();
    let mut chunk = [0; 1024];
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(io::ErrorKind::TimedOut.into());
        }
        stream.set_read_timeout(Some(remaining))?;
        let count = stream.read(&mut chunk)?;
        if count == 0 {
            break;
        }
        response.extend_from_slice(&chunk[..count]);
        if response.len() > 16 * 1024 {
            return Err(io::ErrorKind::InvalidData.into());
        }
    }
    let response = std::str::from_utf8(&response).map_err(io::Error::other)?;
    let (headers, body) = response
        .split_once("\r\n\r\n")
        .ok_or(io::ErrorKind::InvalidData)?;
    if !headers.starts_with("HTTP/1.1 200 ") {
        return Err(io::Error::other(
            headers.lines().next().unwrap_or("UI request failed"),
        ));
    }
    Ok(serde_json::from_str(body)?)
}
