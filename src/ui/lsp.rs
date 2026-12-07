use std::collections::HashMap;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::{files, pty_hub::strip_windows_verbatim, shells};
use crate::core::error::{GyumuError, Result};

const TIMEOUT: Duration = Duration::from_secs(5);
const DIAGNOSTICS_WAIT: Duration = Duration::from_millis(350);
const MAX_MESSAGE: usize = 16 * 1024 * 1024;

const LANGUAGES: &[(&str, &[(&str, &[&str])])] = &[
    ("rust", &[("rust-analyzer", &[])]),
    (
        "typescript",
        &[("typescript-language-server", &["--stdio"])],
    ),
    (
        "javascript",
        &[("typescript-language-server", &["--stdio"])],
    ),
    (
        "python",
        &[("pyright-langserver", &["--stdio"]), ("pylsp", &[])],
    ),
    ("go", &[("gopls", &[])]),
    ("c", &[("clangd", &[])]),
    ("cpp", &[("clangd", &[])]),
    ("html", &[("vscode-html-language-server", &["--stdio"])]),
    ("css", &[("vscode-css-language-server", &["--stdio"])]),
    ("json", &[("vscode-json-language-server", &["--stdio"])]),
];

struct ServerCommand {
    name: String,
    program: PathBuf,
    args: Vec<String>,
}

fn executable(name: &str) -> Option<PathBuf> {
    let path = Path::new(name);
    if path.is_absolute() {
        return path.is_file().then(|| path.to_path_buf());
    }
    if path.components().count() != 1 {
        return None;
    }
    shells::executable(name).or_else(|| {
        #[cfg(windows)]
        for ext in ["exe", "cmd", "bat", "com"] {
            if let Some(path) = shells::executable(&format!("{name}.{ext}")) {
                return Some(path);
            }
        }
        None
    })
}

pub(super) fn micro() -> Option<PathBuf> {
    executable("micro")
}

fn command_words(command: &str) -> Option<Vec<String>> {
    let mut parts = Vec::new();
    let (mut part, mut quote, mut started) = (String::new(), None, false);
    for ch in command.chars() {
        match quote {
            Some(end) if ch == end => quote = None,
            Some(_) => part.push(ch),
            None if matches!(ch, '\'' | '"') => {
                quote = Some(ch);
                started = true;
            }
            None if ch.is_whitespace() => {
                if started {
                    parts.push(std::mem::take(&mut part));
                }
                started = false;
            }
            None => {
                part.push(ch);
                started = true;
            }
        }
    }
    if started {
        parts.push(part);
    }
    (quote.is_none() && !parts.is_empty()).then_some(parts)
}

fn resolve_command(language: &str) -> Option<ServerCommand> {
    let (_, choices) = LANGUAGES.iter().find(|(lang, _)| *lang == language)?;
    if let Ok(value) = std::env::var(format!(
        "GYUMU_LSP_OVERRIDE_{}",
        language.to_ascii_uppercase()
    )) {
        let parts = if Path::new(&value).is_absolute() && Path::new(&value).is_file() {
            vec![value]
        } else {
            command_words(&value)?
        };
        let (name, args) = parts.split_first()?;
        let program = executable(name)?;
        return Some(ServerCommand {
            name: program.file_stem()?.to_string_lossy().into_owned(),
            program,
            args: args.to_vec(),
        });
    }
    choices.iter().find_map(|(name, args)| {
        Some(ServerCommand {
            name: (*name).into(),
            program: executable(name)?,
            args: args.iter().map(|arg| (*arg).into()).collect(),
        })
    })
}

pub(super) fn status() -> Value {
    let servers: Vec<_> = LANGUAGES
        .iter()
        .map(|(language, _)| {
            let command = resolve_command(language);
            json!({"language": language, "available": command.is_some(),
            "server_name": command.map(|command| command.name)})
        })
        .collect();
    json!({"servers": servers, "micro_available": micro().is_some()})
}

fn file_uri(path: &Path) -> String {
    let path = strip_windows_verbatim(path);
    let text = path.to_string_lossy();
    let text = if cfg!(windows) {
        text.replace('\\', "/")
    } else {
        text.into_owned()
    };
    let mut uri = if cfg!(windows) && text.starts_with("//") {
        "file:".to_owned()
    } else if text.starts_with('/') {
        "file://".to_owned()
    } else {
        "file:///".to_owned()
    };
    for (index, byte) in text.bytes().enumerate() {
        if byte.is_ascii_alphanumeric()
            || b"-._~/".contains(&byte)
            || cfg!(windows) && index == 1 && byte == b':'
        {
            uri.push(char::from(byte));
        } else {
            use std::fmt::Write;
            let _ = write!(uri, "%{byte:02X}");
        }
    }
    uri
}

fn workspace_path(root: &Path, uri: &str) -> Option<String> {
    let uri = uri.strip_prefix("file://")?;
    if uri.contains(['#', '?']) {
        return None;
    }
    let mut value = files::decode(uri, false).ok()?;
    if value.as_bytes().contains(&0) {
        return None;
    }
    if cfg!(windows) {
        if value.as_bytes().get(2) == Some(&b':') && value.starts_with('/') {
            value.remove(0);
        } else if !value.starts_with('/') {
            value = format!("//{value}");
        }
    }
    let path = Path::new(&value);
    if !path.is_absolute() {
        return None;
    }
    let path = path.canonicalize().ok()?;
    let relative = path.strip_prefix(root).ok()?;
    if !path.is_file() {
        return None;
    }
    Some(
        relative
            .iter()
            .map(|part| part.to_string_lossy())
            .collect::<Vec<_>>()
            .join("/"),
    )
}

#[derive(Serialize, Clone)]
struct Diagnostic {
    severity: u64,
    line: u64,
    character: u64,
    end_line: u64,
    end_character: u64,
    message: String,
    source: Option<String>,
}

fn position(value: &Value) -> (u64, u64) {
    (
        value["line"].as_u64().unwrap_or(0),
        value["character"].as_u64().unwrap_or(0),
    )
}

fn diagnostics(items: &Value) -> Vec<Diagnostic> {
    items
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|item| {
            let (line, character) = position(&item["range"]["start"]);
            let (end_line, end_character) = position(&item["range"]["end"]);
            Some(Diagnostic {
                severity: item["severity"].as_u64().unwrap_or(3),
                line,
                character,
                end_line,
                end_character,
                message: item["message"].as_str()?.into(),
                source: item["source"].as_str().map(str::to_owned),
            })
        })
        .collect()
}

#[derive(Default)]
struct Published {
    revision: u64,
    items: HashMap<String, (u64, Option<i64>, Vec<Diagnostic>)>,
}

#[derive(Default)]
struct Inbox {
    pending: Mutex<HashMap<u64, mpsc::Sender<Value>>>,
    published: Mutex<Published>,
    changed: Condvar,
    closed: AtomicBool,
}

fn read_message(reader: &mut impl BufRead) -> io::Result<Value> {
    let invalid = || io::Error::new(io::ErrorKind::InvalidData, "Invalid LSP message");
    let mut length = None;
    let mut header = String::new();
    let mut remaining = 8192;
    loop {
        header.clear();
        let read = reader.take(remaining as u64).read_line(&mut header)?;
        if read == 0 || read >= remaining {
            return Err(invalid());
        }
        remaining -= read;
        if matches!(header.as_str(), "\r\n" | "\n") {
            break;
        }
        let (name, value) = header.split_once(':').ok_or_else(invalid)?;
        if name.eq_ignore_ascii_case("content-length") {
            if length.is_some() {
                return Err(invalid());
            }
            length = value.trim().parse::<usize>().ok();
        }
    }
    let mut body = vec![
        0;
        length
            .filter(|size| *size <= MAX_MESSAGE)
            .ok_or_else(invalid)?
    ];
    reader.read_exact(&mut body)?;
    serde_json::from_slice(&body).map_err(io::Error::other)
}

fn write_message(writer: &mut impl Write, message: &Value) -> io::Result<()> {
    let bytes = serde_json::to_vec(message).map_err(io::Error::other)?;
    write!(writer, "Content-Length: {}\r\n\r\n", bytes.len())?;
    writer.write_all(&bytes)?;
    writer.flush()
}

fn receive(inbox: &Inbox, outgoing: &mpsc::SyncSender<Value>, message: Value) {
    let method = message["method"].as_str();
    if let Some(method) = method {
        if let Some(id) = message.get("id") {
            let response = match method {
                "workspace/configuration" => json!({"result": vec![Value::Null;
                    message["params"]["items"].as_array().map_or(0, Vec::len)]}),
                "workspace/workspaceFolders" | "window/workDoneProgress/create" => {
                    json!({"result": null})
                }
                _ => json!({"error": {"code": -32601, "message": "Method not supported by GYUMU"}}),
            };
            let mut response = response;
            response["jsonrpc"] = json!("2.0");
            response["id"] = id.clone();
            let _ = outgoing.try_send(response);
        } else if method == "textDocument/publishDiagnostics"
            && let Some(uri) = message["params"]["uri"].as_str()
        {
            let params = &message["params"];
            let version = params["version"].as_i64();
            let mut published = inbox.published.lock().unwrap();
            if published.items.get(uri).is_some_and(|(_, previous, _)| {
                previous
                    .zip(version)
                    .is_some_and(|(previous, version)| previous > version)
            }) {
                return;
            }
            published.revision += 1;
            let revision = published.revision;
            published.items.insert(
                uri.to_owned(),
                (revision, version, diagnostics(&params["diagnostics"])),
            );
            inbox.changed.notify_all();
        }
    } else if let Some(id) = message["id"].as_u64()
        && let Some(waiter) = inbox.pending.lock().unwrap().remove(&id)
    {
        let _ = waiter.send(message);
    }
}

#[derive(Default)]
struct Document {
    version: i64,
    text: String,
}

struct Server {
    name: String,
    child: Mutex<Child>,
    outgoing: mpsc::SyncSender<Value>,
    inbox: Arc<Inbox>,
    next_id: AtomicU64,
    documents: Mutex<HashMap<String, Document>>,
    incremental: bool,
}

fn unavailable() -> GyumuError {
    GyumuError::Unsupported("Language server did not respond".into())
}

impl Server {
    fn start(config: ServerCommand, root: &Path) -> Result<Self> {
        #[cfg(windows)]
        let mut command =
            if let Some((node, script)) = super::pty_hub::npm_shim_entry(&config.program) {
                let mut command = Command::new(node);
                command.arg(script);
                command
            } else {
                Command::new(&config.program)
            };
        #[cfg(not(windows))]
        let mut command = Command::new(&config.program);
        let mut child = command
            .args(config.args)
            .current_dir(strip_windows_verbatim(root))
            .env_remove("GYUMU_LEASE_TOKEN")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()?;
        let mut stdin = child.stdin.take().unwrap();
        let mut stdout = BufReader::new(child.stdout.take().unwrap());
        let (outgoing, incoming) = mpsc::sync_channel(64);
        let inbox = Arc::new(Inbox::default());
        thread::spawn(move || {
            while let Ok(message) = incoming.recv() {
                if write_message(&mut stdin, &message).is_err() {
                    break;
                }
            }
        });
        let reader_inbox = Arc::clone(&inbox);
        let replies = outgoing.clone();
        thread::spawn(move || {
            while let Ok(message) = read_message(&mut stdout) {
                receive(&reader_inbox, &replies, message);
            }
            reader_inbox.closed.store(true, Ordering::Release);
            reader_inbox.pending.lock().unwrap().clear();
            reader_inbox.changed.notify_all();
        });
        let mut server = Self {
            name: config.name,
            child: Mutex::new(child),
            outgoing,
            inbox,
            next_id: AtomicU64::new(1),
            documents: Mutex::default(),
            incremental: false,
        };
        let uri = file_uri(root);
        let capabilities = server.request("initialize", json!({
            "processId": std::process::id(), "rootUri": uri,
            "workspaceFolders": [{"uri":uri,"name": root.file_name().unwrap_or_default().to_string_lossy()}],
            "capabilities":{"general":{"positionEncodings":["utf-16"]},
                "workspace":{"configuration":true},
                "textDocument":{"publishDiagnostics":{"versionSupport":true},"hover":{"contentFormat":["markdown","plaintext"]}}}
        }))?;
        let sync = &capabilities["capabilities"]["textDocumentSync"];
        server.incremental = sync.as_u64() == Some(2) || sync["change"].as_u64() == Some(2);
        server.notify("initialized", json!({}))?;
        Ok(server)
    }

    fn notify(&self, method: &str, params: Value) -> Result<()> {
        self.outgoing
            .try_send(json!({"jsonrpc":"2.0", "method":method, "params":params}))
            .map_err(|_| unavailable())
    }

    fn request(&self, method: &str, params: Value) -> Result<Value> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let (sender, receiver) = mpsc::channel();
        {
            let mut pending = self.inbox.pending.lock().unwrap();
            if self.inbox.closed.load(Ordering::Acquire) {
                return Err(unavailable());
            }
            pending.insert(id, sender);
        }
        let sent = self
            .outgoing
            .try_send(json!({"jsonrpc":"2.0","id":id,"method":method,"params":params}));
        let result = sent.ok().and_then(|()| receiver.recv_timeout(TIMEOUT).ok());
        self.inbox.pending.lock().unwrap().remove(&id);
        let mut response = result.ok_or_else(unavailable)?;
        if response["error"].is_object() {
            return Err(GyumuError::Unsupported(
                "Language server declined the request".into(),
            ));
        }
        Ok(response["result"].take())
    }

    fn sync(&self, uri: &str, input: SyncDocument) -> Result<Value> {
        let mut documents = self.documents.lock().unwrap();
        let baseline = self.inbox.published.lock().unwrap().revision;
        let mut wait_for = None;
        if let Some(document) = documents.get_mut(uri) {
            if document.text != input.text {
                let version = document.version.saturating_add(1).max(input.version);
                let mut change = json!({"text":input.text});
                if self.incremental {
                    let line = document.text.bytes().filter(|byte| *byte == b'\n').count();
                    let last = document.text.rsplit('\n').next().unwrap_or("");
                    change["range"] = json!({"start":{"line":0,"character":0},
                        "end":{"line":line,"character":last.encode_utf16().count()}});
                }
                self.notify(
                    "textDocument/didChange",
                    json!({
                        "textDocument":{"uri":uri,"version":version}, "contentChanges":[change],
                    }),
                )?;
                *document = Document {
                    version,
                    text: input.text,
                };
                wait_for = Some(version);
            }
        } else {
            self.notify(
                "textDocument/didOpen",
                json!({"textDocument": {
                    "uri":uri,"languageId":input.language,"version":input.version,"text":input.text,
                }}),
            )?;
            documents.insert(
                uri.into(),
                Document {
                    version: input.version,
                    text: input.text,
                },
            );
            wait_for = Some(input.version);
        }
        drop(documents);
        let mut published = self.inbox.published.lock().unwrap();
        if let Some(version) = wait_for {
            (published, _) =
                self.inbox
                    .changed
                    .wait_timeout_while(published, DIAGNOSTICS_WAIT, |state| {
                        !self.inbox.closed.load(Ordering::Acquire)
                            && state.items.get(uri).is_none_or(
                                |(revision, published_version, _)| {
                                    *revision <= baseline
                                        || published_version.is_some_and(|value| value < version)
                                },
                            )
                    })
                    .unwrap();
        }
        let diagnostics = published
            .items
            .get(uri)
            .map(|(_, _, items)| items.as_slice())
            .unwrap_or_default();
        Ok(
            json!({"server_running": !self.inbox.closed.load(Ordering::Acquire), "server_name": self.name,
            "diagnostics":diagnostics}),
        )
    }

    fn shutdown(&self) {
        if self.inbox.closed.load(Ordering::Acquire) {
            return;
        }
        let _ = self.request("shutdown", Value::Null);
        let _ = self.notify("exit", Value::Null);
        let deadline = Instant::now() + Duration::from_millis(500);
        let mut child = self.child.lock().unwrap();
        while matches!(child.try_wait(), Ok(None)) && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(10));
        }
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        let child = self.child.get_mut().unwrap();
        if matches!(child.try_wait(), Ok(None)) {
            let _ = child.kill();
        }
        let _ = child.wait();
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct SyncDocument {
    pub team_id: Option<String>,
    pub path: String,
    language: String,
    version: i64,
    text: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct TextPosition {
    pub team_id: Option<String>,
    pub path: String,
    line: u32,
    character: u32,
}

type ServerSlot = Arc<Mutex<Option<Arc<Server>>>>;

#[derive(Default)]
pub(super) struct LspHub {
    servers: Mutex<HashMap<(PathBuf, String), ServerSlot>>,
}

impl LspHub {
    pub(super) fn sync(&self, root: &Path, input: SyncDocument) -> Result<Value> {
        if input.text.len() > files::TEXT_LIMIT
            || input.version < 0
            || input.version > i32::MAX.into()
        {
            return Err(GyumuError::InvalidArgument(
                "Invalid document version or size".into(),
            ));
        }
        let path = files::regular_file(root, &input.path)?;
        let Some(command) = resolve_command(&input.language) else {
            return Ok(json!({"server_running":false,"server_name":null,"diagnostics":[]}));
        };
        let slot = self
            .servers
            .lock()
            .unwrap()
            .entry((root.into(), input.language.clone()))
            .or_default()
            .clone();
        let server = {
            let mut slot = slot.lock().unwrap();
            if slot
                .as_ref()
                .is_none_or(|server| server.inbox.closed.load(Ordering::Acquire))
            {
                *slot = Some(Arc::new(Server::start(command, root)?));
            }
            Arc::clone(slot.as_ref().unwrap())
        };
        server.sync(&file_uri(&path), input)
    }

    fn opened(&self, root: &Path, uri: &str) -> Option<Arc<Server>> {
        let slots: Vec<_> = self
            .servers
            .lock()
            .unwrap()
            .iter()
            .filter(|((path, _), _)| path == root)
            .map(|(_, slot)| Arc::clone(slot))
            .collect();
        slots
            .into_iter()
            .filter_map(|slot| slot.lock().unwrap().clone())
            .find(|server| server.documents.lock().unwrap().contains_key(uri))
    }

    pub(super) fn diagnostics(&self, root: &Path, path: &str) -> Result<Value> {
        let uri = file_uri(&files::regular_file(root, path)?);
        let server = self.opened(root, &uri);
        let items = server
            .as_ref()
            .and_then(|server| {
                server
                    .inbox
                    .published
                    .lock()
                    .unwrap()
                    .items
                    .get(&uri)
                    .map(|(_, _, items)| items.clone())
            })
            .unwrap_or_default();
        Ok(json!({"diagnostics":items}))
    }

    pub(super) fn position(&self, root: &Path, input: TextPosition, method: &str) -> Result<Value> {
        let uri = file_uri(&files::regular_file(root, &input.path)?);
        let result = if let Some(server) = self.opened(root, &uri) {
            server.request(
                method,
                json!({"textDocument":{"uri":uri},
                "position":{"line":input.line,"character":input.character}}),
            )?
        } else {
            Value::Null
        };
        match method {
            "textDocument/hover" => Ok(json!({"contents": hover_text(&result["contents"])})),
            "textDocument/completion" => {
                let items: Vec<_> = result
                    .as_array()
                    .or_else(|| result["items"].as_array())
                    .into_iter()
                    .flatten()
                    .filter_map(|item| {
                        let label = item["label"].as_str()?;
                        Some(
                            json!({"label":label,"detail":item["detail"],"kind":item["kind"],
                            "insert_text":item["textEdit"]["newText"].as_str()
                                .or_else(|| item["insertText"].as_str()).unwrap_or(label)}),
                        )
                    })
                    .take(50)
                    .collect();
                Ok(json!({"items":items}))
            }
            _ => {
                let single = [result.clone()];
                let locations: Vec<_> = result
                    .as_array()
                    .map_or(single.as_slice(), |items| items.as_slice())
                    .iter()
                    .filter_map(|item| {
                        let uri = item["uri"]
                            .as_str()
                            .or_else(|| item["targetUri"].as_str())?;
                        let path = workspace_path(root, uri)?;
                        let range = item
                            .get("targetSelectionRange")
                            .or_else(|| item.get("range"))?;
                        let (line, character) = position(&range["start"]);
                        Some(json!({"path":path,"line":line,"character":character}))
                    })
                    .collect();
                Ok(json!({"locations":locations}))
            }
        }
    }

    pub(super) fn shutdown_all(&self) {
        let servers = std::mem::take(&mut *self.servers.lock().unwrap());
        thread::scope(|scope| {
            for slot in servers.into_values() {
                scope.spawn(move || {
                    if let Some(server) = slot.lock().unwrap().take() {
                        server.shutdown();
                    }
                });
            }
        });
    }
}

fn hover_text(value: &Value) -> String {
    if let Some(items) = value.as_array() {
        return items
            .iter()
            .map(hover_text)
            .collect::<Vec<_>>()
            .join("\n\n");
    }
    let text = value
        .as_str()
        .or_else(|| value["value"].as_str())
        .unwrap_or("");
    if let Some(language) = value["language"].as_str() {
        format!("```{language}\n{text}\n```")
    } else {
        text.into()
    }
}
