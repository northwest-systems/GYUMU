use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::Duration;

use gyumu::memory::{MemoryStatus, MemoryStore, ProposeMemoryRequest};
use serde_json::{Value, json};
use tempfile::TempDir;
use tungstenite::{Message, WebSocket, protocol::Role};

const LEASE: &str = "fixture-lease-7be342f0";
const CONNECTION_TOKEN: &str = "fixture-connection-a97aa0";
const UI_VERSION: &str = env!("CARGO_PKG_VERSION");

#[test]
fn provider_model_catalog_requires_authentication_and_reads_local_cli_files() {
    let fixture = tempfile::tempdir().unwrap();
    let codex = fixture.path().join("codex");
    let gemini = fixture.path().join("gemini");
    let claude = fixture.path().join("claude");
    fs::create_dir(&codex).unwrap();
    fs::create_dir_all(gemini.join("antigravity-cli")).unwrap();
    fs::create_dir(&claude).unwrap();
    fs::write(codex.join("config.toml"), "model = 'gpt-6.2-sol'").unwrap();
    fs::write(
        codex.join("models_cache.json"),
        r#"{"models":[{"slug":"gpt-6.2-sol","display_name":"GPT-6.2-Sol","visibility":"list","priority":1}]}"#,
    )
    .unwrap();
    let gemini_settings = gemini.join("antigravity-cli/settings.json");
    fs::write(&gemini_settings, r#"{"model":"Gemini 4 Neon (High)"}"#).unwrap();
    fs::write(claude.join("settings.json"), r#"{"model":"custom-claude"}"#).unwrap();
    let server = Server::start_with_env(
        false,
        None,
        &[
            ("GYUMU_CODEX_HOME", codex.to_str().unwrap()),
            ("CODEX_HOME", fixture.path().to_str().unwrap()),
            ("GYUMU_GEMINI_HOME", gemini.to_str().unwrap()),
            ("GYUMU_CLAUDE_HOME", claude.to_str().unwrap()),
        ],
    );
    let path = "/api/providers/models";
    let (status, _, _) = server.raw_exchange(&format!(
        "GET {path} HTTP/1.1\r\nHost: {}\r\n\r\n",
        server.authority
    ));
    assert_eq!(status, 401);
    assert_eq!(
        server.ok("GET", path, None),
        json!({
            "providers": {
                "codex": {
                    "default_model":"gpt-6.2-sol",
                    "models":[{"id":"gpt-6.2-sol","label":"GPT-6.2-Sol"}]
                },
                "agy": {
                    "default_model":"Gemini 4 Neon (High)",
                    "models":[{"id":"Gemini 4 Neon (High)","label":"Gemini 4 Neon (High)"}]
                },
                "claude": {
                    "default_model":"custom-claude",
                    "models":[
                        {"id":"custom-claude","label":"custom-claude"},
                        {"id":"sonnet","label":"sonnet"},
                        {"id":"opus","label":"opus"},
                        {"id":"haiku","label":"haiku"}
                    ]
                }
            }
        })
    );
    fs::write(&gemini_settings, r#"{"model":{"name":"updated-gemini"}}"#).unwrap();
    assert_eq!(
        server.ok("GET", path, None)["providers"]["agy"]["default_model"],
        "updated-gemini"
    );
}

#[test]
fn workbench_files_use_the_team_root_and_require_authentication() {
    let telemetry = tempfile::tempdir().unwrap();
    fs::write(
        telemetry.path().join("session.jsonl"),
        json!({
            "type":"event_msg", "payload":{"type":"token_count",
                "rate_limits":{"primary":{"used_percent":31},"secondary":{"used_percent":55}}}
        })
        .to_string(),
    )
    .unwrap();
    let server = Server::start_with_env(
        false,
        None,
        &[(
            "GYUMU_CODEX_SESSIONS_DIR",
            telemetry.path().to_str().unwrap(),
        )],
    );
    let root = server.project.join("workbench");
    fs::create_dir_all(root.join("assets")).unwrap();
    fs::create_dir_all(root.join("target")).unwrap();
    fs::write(root.join("AGENTS.md"), "workspace instructions").unwrap();
    fs::write(server.project.join("CLAUDE.md"), "project instructions").unwrap();
    fs::write(
        root.join("index.html"),
        "<script src='assets/main.js'></script>",
    )
    .unwrap();
    fs::write(
        root.join("assets/main.js"),
        "globalThis.previewLoaded = true;",
    )
    .unwrap();
    fs::write(root.join("target/cache.txt"), "cache").unwrap();
    fs::write(root.join("binary.txt"), [0, 255]).unwrap();
    let team = server.ok(
        "POST",
        "/api/teams",
        Some(json!({
            "name": "Workbench", "workdir": "workbench",
        })),
    );
    let id = team["id"].as_str().unwrap();
    let list_path = format!("/api/files?team_id={id}");
    let read_path = format!("/api/files/read?team_id={id}&path=");
    let preview_path = format!("/api/preview/{id}/index.html");
    for (method, path) in [
        ("GET", list_path.as_str()),
        ("GET", read_path.as_str()),
        ("GET", preview_path.as_str()),
        ("GET", "/api/instructions"),
        ("GET", "/api/usage"),
        ("GET", "/api/lsp/status"),
        ("PUT", "/api/files/write"),
    ] {
        assert_eq!(
            server
                .raw_exchange(&format!(
                    "{method} {path} HTTP/1.1\r\nHost: {}\r\nOrigin: {}\r\n\r\n",
                    server.authority, server.origin,
                ))
                .0,
            401,
            "{path}"
        );
    }
    let list = server.ok("GET", &list_path, None);
    let entries = list["entries"].as_array().unwrap();
    assert_eq!(entries[0]["name"], "assets");
    assert_eq!(entries[1]["name"], "AGENTS.md");
    assert!(!entries.iter().any(|entry| entry["name"] == "target"));
    assert_eq!(
        server.ok("GET", &format!("{list_path}&dir=target"), None)["entries"][0]["name"],
        "cache.txt"
    );
    assert_eq!(
        server.ok("GET", &format!("{read_path}binary.txt"), None)["binary"],
        true
    );
    let content = "日本語\n";
    let write = |path: &str, content: &str| {
        server.call(
            "PUT",
            "/api/files/write",
            Some(json!({"team_id":id,"path":path,"content":content})),
        )
    };
    assert_eq!(write("notes.md", content).1["size"], content.len());
    let read = server.ok("GET", &format!("{read_path}notes.md"), None);
    assert_eq!(read["language"], "markdown");
    assert_eq!(read["content"], content);
    assert_eq!(write("notes.md", "replacement").0, 200);
    assert_eq!(
        fs::read_to_string(root.join("notes.md")).unwrap(),
        "replacement"
    );
    let max = "x".repeat(1024 * 1024);
    assert_eq!(write("max.txt", &max).0, 200);
    assert_eq!(write("too-big.txt", &(max + "x")).0, 409);
    for path in [
        "%2e%2e%2fCLAUDE.md",
        "assets%5c..%5cindex.html",
        "%2findex.html",
        "C%3aindex.html",
        "x%00",
    ] {
        assert_eq!(
            server.call("GET", &format!("{read_path}{path}"), None).0,
            400
        );
    }
    assert_eq!(write("../CLAUDE.md", "changed").0, 400);
    assert_eq!(
        server.call("GET", "/api/files?team_id=missing", None).0,
        404
    );
    let instructions = server.ok("GET", &format!("/api/instructions?team_id={id}"), None);
    let files = instructions["external_instructions"].as_array().unwrap();
    assert!(
        files
            .iter()
            .any(|file| file["filename"] == "AGENTS.md" && file["scope"] == "workspace")
    );
    assert!(
        files
            .iter()
            .any(|file| file["filename"] == "CLAUDE.md" && file["scope"] == "ancestor")
    );
    let usage = server.ok("GET", "/api/usage", None);
    assert!(
        usage["provider_limits"]
            .as_array()
            .unwrap()
            .iter()
            .any(|limit| limit["provider"] == "codex"
                && limit["window"] == "weekly"
                && limit["remaining_percent"] == 45.0
                && limit["source"] == "session")
    );
    assert!(usage["context_budgets"].as_array().is_some());

    let doctor = |json: bool| {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_gyumu"));
        cmd.arg("doctor")
            .arg("--project")
            .arg(&server.project)
            .arg("--data-dir")
            .arg(&server.data);
        if json {
            cmd.arg("--json");
        }
        let output = cmd.output().unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout).unwrap()
    };
    assert!(doctor(false).contains("CLAUDE.md"));
    let report: Value = serde_json::from_str(&doctor(true)).unwrap();
    assert!(
        report["external_instructions"]
            .as_array()
            .unwrap()
            .iter()
            .any(|file| file["filename"] == "CLAUDE.md" && file["scope"] == "workspace")
    );

    let auth_get = |path| {
        server.raw_exchange(&format!(
            "GET {path} HTTP/1.1\r\nHost: {}\r\nX-Gyumu-Token: {}\r\n\r\n",
            server.authority, server.token
        ))
    };
    let (_, page_headers, _) = auth_get("/");
    assert!(page_headers.contains("frame-src 'self' http://127.0.0.1:* http://localhost:*"));
    assert!(page_headers.contains("frame-ancestors 'none'"));
    let (status, headers, body) = auth_get(&preview_path);
    assert_eq!(status, 200);
    assert!(headers.contains("Content-Type: text/html; charset=utf-8"));
    assert!(headers.contains("X-Content-Type-Options: nosniff"));
    assert!(headers.contains("Cache-Control: no-store"));
    assert!(headers.contains("sandbox allow-scripts allow-forms;"));
    assert!(body.contains("assets/main.js"));
    let base = list["preview_base"].as_str().unwrap();
    let sandbox_get = |path: &str| {
        server.raw_exchange(&format!(
            "GET {path} HTTP/1.1\r\nHost: {}\r\nOrigin: null\r\n\r\n",
            server.authority
        ))
    };
    let (status, headers, body) = sandbox_get(&format!("{base}assets/main.js"));
    assert_eq!(status, 200);
    assert!(headers.contains("Content-Type: text/javascript; charset=utf-8"));
    assert!(headers.contains("Access-Control-Allow-Origin: null"));
    assert_eq!(body, "globalThis.previewLoaded = true;");
    assert_eq!(sandbox_get(&format!("{base}%2e%2e%2foutside.html")).0, 400);
    assert_eq!(
        sandbox_get(&format!("/api/preview/{id}~{}/index.html", "0".repeat(64))).0,
        401
    );
    assert_eq!(sandbox_get("/api/workspace").0, 403);
}

#[cfg(unix)]
#[test]
fn workbench_routes_reject_symlinks_to_outside_the_root() {
    let server = Server::start();
    let outside = tempfile::tempdir().unwrap();
    fs::write(outside.path().join("page.html"), "outside").unwrap();
    std::os::unix::fs::symlink(outside.path(), server.project.join("escape")).unwrap();
    assert_eq!(
        server
            .call("GET", "/api/files/read?path=escape/page.html", None)
            .0,
        403
    );
    assert_eq!(
        server
            .call(
                "PUT",
                "/api/files/write",
                Some(json!({
                    "path":"escape/page.html", "content":"changed",
                }))
            )
            .0,
        403
    );
    assert_eq!(
        server
            .call("GET", "/api/preview/project/escape/page.html", None)
            .0,
        403
    );
    assert_eq!(
        fs::read_to_string(outside.path().join("page.html")).unwrap(),
        "outside"
    );
}

#[test]
fn workbench_stdio_lsp_handshake_diagnostics_navigation_and_shutdown() {
    let fixture = tempfile::tempdir().unwrap();
    let script = fixture.path().join("mock-lsp.cjs");
    let log = fixture.path().join("lsp.log");
    fs::write(&script, r#"
const fs = require("node:fs");
let pending = Buffer.alloc(0), uri;
function send(message) {
  const body = JSON.stringify({ jsonrpc: "2.0", ...message });
  process.stdout.write("Content-Length: " + Buffer.byteLength(body) + "\r\n\r\n" + body);
}
function handle(message) {
  fs.appendFileSync(process.env.GYUMU_TEST_LSP_LOG, JSON.stringify(message) + "\n");
  const reply = result => send({ id: message.id, result });
  const start = { line: 0, character: 1 }, end = { line: 0, character: 3 };
  switch (message.method) {
    case "initialize": reply({ capabilities: { textDocumentSync: 2 } }); break;
    case "textDocument/didOpen":
    case "textDocument/didChange":
      uri = message.params.textDocument.uri;
      send({ method: "textDocument/publishDiagnostics", params: {
        uri, version: message.params.textDocument.version,
        diagnostics: [{ range: { start, end }, severity: 2, message: "Fixture warning", source: "fixture" }]
      } });
      break;
    case "textDocument/hover": reply({ contents: { kind: "markdown", value: "**Fixture hover**" } }); break;
    case "textDocument/completion": reply({ items: Array.from({ length: 60 }, (_, i) =>
      ({ label: "entry" + i, kind: 3, insertText: "insert" + i })) }); break;
    case "textDocument/definition":
      reply([{ uri, range: { start, end } }, { uri: "file:///outside.rs", range: { start, end } }]); break;
    case "shutdown": reply(null); break;
    case "exit": process.exit(0);
  }
}
process.stdin.on("data", chunk => {
  pending = Buffer.concat([pending, chunk]);
  for (;;) {
    const split = pending.indexOf("\r\n\r\n");
    if (split === -1) return;
    const length = Number(pending.subarray(0, split).toString().split(":")[1]);
    if (pending.length < split + 4 + length) return;
    const message = JSON.parse(pending.subarray(split + 4, split + 4 + length));
    pending = pending.subarray(split + 4 + length);
    handle(message);
  }
});
"#).unwrap();
    let path = std::env::var_os("PATH").unwrap_or_default();
    let command = format!("node \"{}\"", script.display());
    let mut server = Server::start_with_env(
        false,
        Some(&path),
        &[
            ("GYUMU_LSP_OVERRIDE_RUST", &command),
            ("GYUMU_TEST_LSP_LOG", log.to_str().unwrap()),
        ],
    );
    fs::write(server.project.join("日本語 file.rs"), "fn first() {}\n").unwrap();
    let path = "日本語 file.rs";
    let sync = |version, text| {
        server.ok(
            "POST",
            "/api/lsp/sync",
            Some(json!({
                "path":path,"language":"rust","version":version,"text":text,
            })),
        )
    };
    let status = server.ok("GET", "/api/lsp/status", None);
    assert!(
        status["servers"]
            .as_array()
            .unwrap()
            .iter()
            .any(|server| server["language"] == "rust" && server["server_name"] == "node")
    );
    let opened = sync(1, "fn first() {}\n");
    assert_eq!(opened["server_running"], true);
    assert_eq!(opened["diagnostics"][0]["message"], "Fixture warning");
    assert_eq!(sync(2, "fn second() {}\n")["diagnostics"][0]["severity"], 2);
    let diagnostics = server.ok(
        "GET",
        "/api/lsp/diagnostics?path=%E6%97%A5%E6%9C%AC%E8%AA%9E%20file.rs",
        None,
    );
    assert_eq!(diagnostics["diagnostics"][0]["end_character"], 3);
    let position = |route| {
        server.ok(
            "POST",
            route,
            Some(json!({"path":path,"line":0,"character":1})),
        )
    };
    assert_eq!(position("/api/lsp/hover")["contents"], "**Fixture hover**");
    let complete = position("/api/lsp/complete");
    assert_eq!(complete["items"].as_array().unwrap().len(), 50);
    assert_eq!(complete["items"][0]["insert_text"], "insert0");
    assert_eq!(
        position("/api/lsp/definition")["locations"],
        json!([{"path":path,"line":0,"character":1}])
    );
    server.ok(
        "POST",
        "/api/shutdown",
        Some(json!({"stop_background":true})),
    );
    assert!(server.child.wait().unwrap().success());
    let requests: Vec<Value> = fs::read_to_string(log)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    let methods: Vec<_> = requests
        .iter()
        .map(|request| request["method"].as_str().unwrap())
        .collect();
    assert_eq!(
        methods,
        [
            "initialize",
            "initialized",
            "textDocument/didOpen",
            "textDocument/didChange",
            "textDocument/hover",
            "textDocument/completion",
            "textDocument/definition",
            "shutdown",
            "exit"
        ]
    );
    assert!(
        requests[0]["params"]["rootUri"]
            .as_str()
            .unwrap()
            .starts_with("file:///")
    );
    assert_eq!(
        requests[3]["params"]["contentChanges"][0]["range"]["end"]["line"],
        1
    );
}

#[cfg(all(
    target_arch = "x86_64",
    any(target_os = "linux", target_os = "windows")
))]
#[test]
fn update_check_requires_authentication_and_leaves_workspace_responsive() {
    use std::net::TcpListener;
    use std::time::Instant;

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let suffix = if cfg!(windows) {
        "windows-x86_64.zip"
    } else {
        "linux-x86_64.tar.gz"
    };
    let asset = format!("gyumu-v99.0.0-{suffix}");
    let release_url = "https://github.com/northwest-systems/GYUMU/releases/tag/v99.0.0";
    let release = json!({
        "tag_name": "v99.0.0",
        "html_url": release_url,
        "published_at": "2026-12-07T00:00:00Z",
        "assets": [{"name": asset, "browser_download_url": format!("{base}/archive")}],
    })
    .to_string();
    let path = std::env::var_os("PATH").unwrap();
    let server = Server::start_with_env(
        false,
        Some(&path),
        &[
            ("GYUMU_UPDATE_API_BASE", &base),
            ("GYUMU_UPDATE_REPO", "northwest-systems/GYUMU"),
            ("GITHUB_TOKEN", ""),
            ("GH_TOKEN", ""),
        ],
    );
    let (status, _, _) = server.raw_exchange(&format!(
        "GET /api/update/check HTTP/1.1\r\nHost: {}\r\n\r\n",
        server.authority
    ));
    assert_eq!(status, 401);
    assert_eq!(
        listener.accept().unwrap_err().kind(),
        std::io::ErrorKind::WouldBlock
    );

    let (requested, received) = mpsc::channel();
    let (release_ready, resume) = mpsc::channel();
    let mock = thread::spawn(move || {
        let deadline = Instant::now() + Duration::from_secs(12);
        for (index, (status, body)) in [
            ("200 OK", release.as_str()),
            ("200 OK", release.as_str()),
            ("404 Not Found", "fixture private diagnostic"),
        ]
        .into_iter()
        .enumerate()
        {
            let mut stream = loop {
                match listener.accept() {
                    Ok((stream, _)) => break stream,
                    Err(error)
                        if error.kind() == std::io::ErrorKind::WouldBlock
                            && Instant::now() < deadline =>
                    {
                        thread::sleep(Duration::from_millis(10));
                    }
                    Err(error) => panic!("waiting for release request: {error}"),
                }
            };
            stream.set_nonblocking(false).unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let mut request = BufReader::new(&mut stream);
            let mut line = String::new();
            request.read_line(&mut line).unwrap();
            assert_eq!(
                line,
                "GET /repos/northwest-systems/GYUMU/releases/latest HTTP/1.1\r\n"
            );
            loop {
                line.clear();
                assert_ne!(request.read_line(&mut line).unwrap(), 0);
                if line == "\r\n" {
                    break;
                }
            }
            if index == 0 {
                requested.send(()).unwrap();
                resume.recv_timeout(Duration::from_secs(5)).unwrap();
            }
            write!(
                stream,
                "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            )
            .unwrap();
        }
    });

    let result = thread::scope(|scope| {
        let check = scope.spawn(|| server.ok("GET", "/api/update/check", None));
        received.recv_timeout(Duration::from_secs(5)).unwrap();
        server.ok("GET", "/api/workspace", None);
        release_ready.send(()).unwrap();
        check.join().unwrap()
    });
    assert_eq!(
        result,
        json!({
            "current_version": env!("CARGO_PKG_VERSION"),
            "latest_version": "99.0.0",
            "latest_tag": "v99.0.0",
            "repo": "northwest-systems/GYUMU",
            "update_available": true,
            "release_url": release_url,
            "published_at": "2026-12-07T00:00:00Z",
            "asset_name": asset,
            "asset_available": true,
        })
    );

    let output = Command::new(env!("CARGO_BIN_EXE_gyumu"))
        .current_dir(tempfile::tempdir().unwrap().path())
        .args([
            "update",
            "--check",
            "--json",
            "--repo",
            "northwest-systems/GYUMU",
        ])
        .env("GYUMU_UPDATE_API_BASE", base)
        .env_remove("GITHUB_TOKEN")
        .env_remove("GH_TOKEN")
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        serde_json::from_slice::<Value>(&output.stdout).unwrap(),
        result
    );

    let (status, failure) = server.call("GET", "/api/update/check", None);
    assert_eq!(status, 502);
    assert_eq!(
        failure,
        json!({"error": "GYUMU could not check for updates."})
    );
    mock.join().unwrap();
}

#[test]
fn workspace_library_equipment_composes_saved_persona_documents() {
    let server = Server::start();
    let root = server.ok("GET", "/api/workspace", None);
    assert_eq!(
        root["versions"],
        json!({"gyumu": env!("CARGO_PKG_VERSION"), "ui": UI_VERSION})
    );
    assert_eq!(root["teams"], json!([]));
    assert_eq!(
        root["library"],
        json!({"skills": [], "tools": [], "machines": []})
    );
    assert_eq!(
        root["secretary"],
        json!({
            "persona_id": "secretary", "status": "idle", "notes": [], "chat": [],
            "workdir": null, "effective_workdir": server.project,
        })
    );
    assert_eq!(root["personas"].as_array().unwrap().len(), 2);
    let saved = fs::read_to_string(server.data.join("ui-workspace.json")).unwrap();
    for sample in [
        "team-default",
        "body-default",
        "diff-default",
        "サンプルチーム",
        "テスト機",
    ] {
        assert!(!saved.contains(sample), "{saved}");
    }
    let secretary = server.ok("GET", "/api/personas/secretary", None);
    let config = &secretary["config"];
    assert_eq!(config["name"], "秘書LLM");
    assert_eq!(config["provider"], "codex");
    assert_eq!(config["avatar"], "manager");
    assert_eq!(config["policy"]["allow_workspace_read"], true);
    for permission in [
        "allow_inline_shell",
        "allow_subagents",
        "allow_shell_launch",
        "allow_auto_split",
    ] {
        assert_eq!(config["policy"][permission], false);
    }
    assert!(
        server.ok("GET", "/api/personas/secretary/composed", None)["text"]
            .as_str()
            .unwrap()
            .contains("gyumu status --workspace --json")
    );
    assert!(
        !server.ok("GET", "/api/personas/default/composed", None)["text"]
            .as_str()
            .unwrap()
            .contains("gyumu status --workspace --json")
    );

    server.ok("POST", "/api/personas", Some(json!({"id": "reviewer"})));
    let docs = server.data.join("profiles/reviewer");
    fs::write(
        docs.join("AGENTS.md"),
        "# Review policy\nRead surrounding code.",
    )
    .unwrap();
    let persona = "/api/personas/reviewer";
    server.ok(
        "PUT",
        persona,
        Some(json!({
            "soul": "Explain the evidence.",
            "memory": "Review Windows separately.",
            "equipped_skill_ids": ["review-local", "skill-deleted"],
            "equipped_tool_ids": ["diff-local"]
        })),
    );
    server.ok("POST", "/api/library/skills", Some(json!({
        "id": "review-local", "name": "Local review", "when_to_use": "Before approving a patch.",
        "body": "Read changed files.\nCheck edge cases."
    })));
    server.ok(
        "POST",
        "/api/library/tools",
        Some(json!({
            "id": "diff-local", "name": "Diff", "when_to_use": "When reviewing staged files.",
            "command": "git diff --cached"
        })),
    );
    let template = server.ok(
        "POST",
        "/api/library/machines",
        Some(json!({
            "name": "Checks", "when_to_use": "After code changes.", "command": "cargo test --lib"
        })),
    );
    let template_path = format!("/api/library/machines/{}", template["id"].as_str().unwrap());
    assert_eq!(
        server.ok("PUT", &template_path, Some(json!({"name": "Unit checks"})))["command"],
        "cargo test --lib"
    );
    server.ok("DELETE", &template_path, None);
    server.ok(
        "PUT",
        "/api/library/skills/review-local",
        Some(json!({
            "when_to_use": "When someone requests a review."
        })),
    );

    let composed = server.ok("GET", &format!("{persona}/composed"), None);
    let text = composed["text"].as_str().unwrap();
    for expected in [
        "Read surrounding code.",
        "Explain the evidence.",
        "Review Windows separately.",
        "When someone requests a review.",
        "Read changed files.\nCheck edge cases.",
        "When reviewing staged files.",
        "git diff --cached",
    ] {
        assert!(text.contains(expected), "{text}");
    }
    for absent in ["Before approving a patch.", "差分点検", "skill-deleted"] {
        assert!(!text.contains(absent), "{text}");
    }
    assert_eq!(
        fs::read_to_string(docs.join("AGENTS.md")).unwrap(),
        "# Review policy\nRead surrounding code."
    );
    assert_eq!(
        fs::read_to_string(docs.join("SOUL.md")).unwrap(),
        "Explain the evidence."
    );
    assert_eq!(
        fs::read_to_string(docs.join("MEMORY.md")).unwrap(),
        "Review Windows separately."
    );
    let root = server.ok("GET", "/api/workspace", None);
    let reviewer = root["personas"]
        .as_array()
        .unwrap()
        .iter()
        .find(|entry| entry["id"] == "reviewer")
        .unwrap();
    assert_eq!(reviewer["equipped_tool_ids"], json!(["diff-local"]));
    server.ok("DELETE", "/api/library/tools/diff-local", None);
    assert!(
        !server.ok("GET", &format!("{persona}/composed"), None)["text"]
            .as_str()
            .unwrap()
            .contains("git diff --cached")
    );
}

#[test]
fn workspace_persists_team_operations_and_authorizes_workspace_status() {
    let server = Server::start();
    let team = server.ok("POST", "/api/teams", Some(json!({"name": "Operations"})));
    let team_id = team["id"].as_str().unwrap();
    let team_path = format!("/api/teams/{team_id}");
    server.ok("PUT", &team_path, Some(json!({"name": "Release"})));
    let other_team = server.ok("POST", "/api/teams", Some(json!({"name": "Review"})));
    let other_path = format!("/api/teams/{}", other_team["id"].as_str().unwrap());
    server.ok(
        "POST",
        "/api/personas",
        Some(json!({"id": "worker", "name": "作業格"})),
    );
    let first = server.ok(
        "POST",
        &format!("{team_path}/bodies"),
        Some(json!({"persona_id": "worker"})),
    );
    let second = server.ok(
        "POST",
        &format!("{other_path}/bodies"),
        Some(json!({"persona_id": "worker"})),
    );
    let third = server.ok(
        "POST",
        &format!("{team_path}/bodies"),
        Some(json!({"persona_id": "worker"})),
    );
    assert_eq!(first["name"], "作業格-A");
    assert_eq!(first["subagentRunning"], false);
    assert_eq!(first["inlineShellRunning"], false);
    assert_eq!(second["name"], "作業格-B");
    assert_eq!(third["name"], "作業格-C");
    let body_id = first["id"].as_str().unwrap();
    let body_path = format!("{team_path}/bodies/{body_id}");
    let waiting = server.ok(
        "PUT",
        &body_path,
        Some(json!({"status": "waiting", "subagentRunning": true, "inlineShellRunning": true})),
    );
    assert_eq!(waiting["status"], "waiting");
    assert_eq!(waiting["subagentRunning"], true);
    assert_eq!(waiting["inlineShellRunning"], true);
    assert_eq!(
        server
            .call("PUT", &body_path, Some(json!({"status": "paused"})))
            .0,
        400
    );
    server.ok(
        "PUT",
        &body_path,
        Some(json!({"name": "Release-A", "status": "blocked"})),
    );
    assert_eq!(
        server.ok("POST", &format!("{body_path}/generation"), None)["generation"],
        2
    );
    assert_eq!(
        server.ok(
            "POST",
            &format!("{body_path}/chat"),
            Some(json!({"message": "Check the release."})),
        ),
        json!({"delivered": false})
    );

    let machine = server.ok(
        "POST",
        &format!("{team_path}/machines"),
        Some(json!({"name": "CI"})),
    );
    let machine_path = format!("{team_path}/machines/{}", machine["id"].as_str().unwrap());
    assert_eq!(
        server
            .call(
                "PUT",
                &machine_path,
                Some(json!({"permissions": {"worker": "admin"}}))
            )
            .0,
        400
    );
    server.ok("PUT", &machine_path, Some(json!({
        "name": "Release CI", "status": "running", "permissions": {"worker": "operate", "default": "read"}, "unread": 2
    })));
    let artifact = server.ok("POST", &format!("{team_path}/artifacts"), Some(json!({
        "kind": "diff", "title": "Patch", "body_id": body_id, "content": "@@ -1 +1 @@\n-old\n+new"
    })));
    let comments = format!(
        "{team_path}/artifacts/{}/comments",
        artifact["id"].as_str().unwrap()
    );
    assert_eq!(
        server
            .call(
                "POST",
                &comments,
                Some(json!({"line": 4, "text": "Too far."}))
            )
            .0,
        400
    );
    let comment = server.ok(
        "POST",
        &comments,
        Some(json!({"line": 3, "text": "Confirm the result."})),
    );

    let briefing = server.ok(
        "POST",
        &format!("{team_path}/briefings"),
        Some(json!({
            "title": "Release choice", "body_id": body_id,
            "visuals": [{"title": "Flow", "nodes": [["Review", "Check the patch"]]}],
            "options": [["Wait", "Check CI first"], ["Proceed", "Continue the release"]]
        })),
    );
    let select = format!(
        "{team_path}/briefings/{}/select",
        briefing["id"].as_str().unwrap()
    );
    assert_eq!(
        server.call("POST", &select, Some(json!({"option": 2}))).0,
        400
    );
    for _ in 0..2 {
        assert_eq!(
            server.ok("POST", &select, Some(json!({"option": 0})))["selected"],
            0
        );
    }
    let summary = server.workspace_status(&[("GYUMU_PERSONA_ID", "secretary")]);
    assert!(summary.status.success(), "{:?}", summary);
    let summary: Value = serde_json::from_slice(&summary.stdout).unwrap();
    assert_eq!(summary["teams"][0]["running"], true);
    assert_eq!(summary["blocked_bodies"][0]["id"], body_id);
    assert_eq!(summary["unread_notifications"], 2);
    assert_eq!(summary["unread_notification_list"][0]["name"], "Release CI");
    assert_eq!(
        summary["stalled_teams"],
        json!([{"id": other_team["id"], "name": "Review"}])
    );
    assert!(server.workspace_status(&[]).status.success());
    assert!(
        server
            .workspace_status(&[("GYUMU_INDIVIDUAL_ID", "secretary")])
            .status
            .success()
    );
    for env in [
        vec![("GYUMU_PERSONA_ID", "default")],
        vec![("GYUMU_INDIVIDUAL_ID", body_id)],
        vec![
            ("GYUMU_INDIVIDUAL_ID", body_id),
            ("GYUMU_PERSONA_ID", "secretary"),
        ],
        vec![
            ("GYUMU_LEASE_TOKEN", LEASE),
            ("GYUMU_PERSONA_ID", "secretary"),
        ],
    ] {
        let denied = server.workspace_status(&env);
        assert!(!denied.status.success());
        assert!(
            String::from_utf8_lossy(&denied.stderr)
                .to_lowercase()
                .contains("unauthorized"),
            "{:?}",
            denied
        );
        assert!(denied.stdout.is_empty());
    }

    let root = server.ok("GET", "/api/workspace", None);
    let release = &root["teams"][0];
    assert_eq!(release["machines"][0]["permissions"]["worker"], "operate");
    assert_eq!(
        release["artifacts"][0]["comments"][0]["text"],
        "Confirm the result."
    );
    assert_eq!(release["briefings"][0]["selected"], 0);
    let chat = release["bodies"][0]["chat"].as_array().unwrap();
    assert_eq!(chat.len(), 1);
    assert!(chat[0]["message"].as_str().unwrap().contains("Wait"));
    assert_eq!(root["unread_notifications"], 2);
    let saved: Value =
        serde_json::from_slice(&fs::read(server.data.join("ui-workspace.json")).unwrap()).unwrap();
    let mut teams = root["teams"].clone();
    for team in teams.as_array_mut().unwrap() {
        let fields = team.as_object_mut().unwrap();
        assert_eq!(fields.remove("workdir"), Some(Value::Null));
        assert_eq!(
            fields.remove("effective_workdir"),
            Some(json!(server.project))
        );
    }
    assert_eq!(saved["teams"], teams);
    assert_eq!(saved["secretary"]["chat"], json!([]));
    server.ok(
        "DELETE",
        &format!("{comments}/{}", comment["id"].as_str().unwrap()),
        None,
    );
    assert!(
        server.ok("GET", "/api/workspace", None)["teams"][0]["artifacts"][0]["comments"]
            .as_array()
            .unwrap()
            .is_empty()
    );
    server.ok("DELETE", &machine_path, None);
    server.ok("DELETE", &body_path, None);
    server.ok("DELETE", &team_path, None);
    assert_eq!(server.call("DELETE", &other_path, None).0, 400);
}

#[test]
fn websocket_enforces_origin_and_streams_workspace_changes_and_attachment_switches() {
    let server = Server::start();
    for (host, origin) in [
        (server.authority.as_str(), Some("https://example.com")),
        (server.authority.as_str(), None),
        ("example.com", Some(server.origin.as_str())),
    ] {
        let (_, head) = websocket_upgrade(&server, "/ws", host, origin);
        assert!(head.starts_with("HTTP/1.1 403 Forbidden\r\n"), "{head}");
    }
    let (_, wrong_path) =
        websocket_upgrade(&server, "/other", &server.authority, Some(&server.origin));
    assert!(wrong_path.starts_with("HTTP/1.1 404 Not Found\r\n"));
    let (_, unauthenticated) = websocket_upgrade_with(
        &server,
        "/ws",
        &server.authority,
        Some(&server.origin),
        "13",
        false,
    );
    assert!(unauthenticated.starts_with("HTTP/1.1 401 Unauthorized\r\n"));
    let (_, unsupported_version) = websocket_upgrade_with(
        &server,
        "/ws",
        &server.authority,
        Some(&server.origin),
        "12",
        true,
    );
    assert!(unsupported_version.starts_with("HTTP/1.1 400 Bad Request\r\n"));
    assert!(unsupported_version.contains("\r\nSec-WebSocket-Version: 13\r\n"));
    let mut first = websocket_client(&server);
    let mut second = websocket_client(&server);
    let team = server.ok(
        "POST",
        "/api/teams",
        Some(json!({"name": "WebSocket check"})),
    );
    for client in [&mut first, &mut second] {
        assert_eq!(
            ws_read(client),
            json!({"type": "state.changed", "reason": "POST /api/teams"})
        );
    }
    assert_eq!(server.call("DELETE", "/api/teams/missing", None).0, 404);
    let team_path = format!("/api/teams/{}", team["id"].as_str().unwrap());
    let body = server.mock_body(&team_path);
    let body_id = body["id"].as_str().unwrap();
    let machine = server.ok(
        "POST",
        &format!("{team_path}/machines"),
        Some(json!({"name": "Terminal"})),
    );
    let machine_id = machine["id"].as_str().unwrap();
    let mut unknown = websocket_client(&server);
    ws_send(
        &mut unknown,
        json!({"type": "pty.attach", "target": "missing"}),
    );
    assert_eq!(ws_read(&mut unknown)["type"], "pty.error");
    ws_send(&mut first, json!({"type": "pty.attach", "target": body_id}));
    let ws_read_control = |socket: &mut WebSocket<TcpStream>| -> Value {
        loop {
            let msg = ws_read(socket);
            if msg["type"] != "pty.out" && msg["type"] != "state.changed" {
                return msg;
            }
        }
    };
    assert_eq!(
        ws_read_control(&mut first),
        json!({"type": "pty.attached", "target": body_id})
    );
    ws_send(
        &mut second,
        json!({"type": "pty.attach", "target": body_id}),
    );
    assert_eq!(
        ws_read_control(&mut second),
        json!({"type": "pty.attached", "target": body_id})
    );
    ws_send(
        &mut first,
        json!({"type": "pty.resize", "cols": 80, "rows": 24}),
    );
    ws_send(
        &mut first,
        json!({"type": "pty.input", "data": "echo hi\r\n"}),
    );
    // the machine starts stopped, so attaching must refuse until running
    ws_send(
        &mut first,
        json!({"type": "pty.attach", "target": machine_id}),
    );
    assert_eq!(
        ws_read_control(&mut first),
        json!({"type": "pty.detached", "target": body_id})
    );
    assert_eq!(ws_read_control(&mut first)["type"], "pty.error");
    // Now start the machine and verify live PTY attach + auto-detach
    server.ok(
        "PUT",
        &format!("{team_path}/machines/{machine_id}"),
        Some(json!({"status": "running", "command": ""})),
    );
    ws_send(
        &mut first,
        json!({"type": "pty.attach", "target": machine_id}),
    );
    assert_eq!(
        ws_read_control(&mut first),
        json!({"type": "pty.attached", "target": machine_id})
    );
    ws_send(&mut first, json!({"type": "pty.detach"}));
    assert_eq!(
        ws_read_control(&mut first),
        json!({"type": "pty.detached", "target": machine_id})
    );
    ws_send(&mut first, json!({"type": "pty.input", "data": "detached"}));
    assert_eq!(ws_read_control(&mut first)["type"], "pty.error");
    server.ok(
        "PUT",
        &format!("{team_path}/bodies/{body_id}"),
        Some(json!({"status": "blocked"})),
    );
    assert_eq!(
        ws_read_control(&mut second),
        json!({"type": "pty.detached", "target": body_id, "reason": "session_stopped"})
    );
    ws_send(&mut first, json!({"type": "pty.attach", "target": body_id}));
    assert_eq!(ws_read_control(&mut first)["type"], "pty.error");
    drop(second);
    assert_eq!(
        server.ok("GET", "/api/workspace", None)["teams"][0]["id"],
        team["id"]
    );
}

#[test]
fn workdir_validation_and_changes_apply_to_all_workspace_ptys() {
    let server = Server::start();
    let first = server.project.join("first workdir");
    let second = server.project.join("second workdir");
    for (directory, marker) in [(&first, "first-cwd-marker"), (&second, "second-cwd-marker")] {
        fs::create_dir(directory).unwrap();
        fs::write(directory.join("workdir-marker.txt"), format!("{marker}\n")).unwrap();
    }
    let assert_path = |value: &Value, expected: &std::path::Path| {
        let actual = PathBuf::from(value["effective_workdir"].as_str().unwrap());
        assert_eq!(
            actual.canonicalize().unwrap(),
            expected.canonicalize().unwrap()
        );
    };
    let assert_invalid = |method: &str, path: &str, value: Value| {
        let (status, response) = server.call(method, path, Some(value));
        assert_eq!(status, 400, "{response}");
        assert!(
            response.to_string().contains("existing directory"),
            "{response}"
        );
    };
    assert_invalid(
        "POST",
        "/api/teams",
        json!({"name": "Invalid", "workdir": "missing"}),
    );
    assert_path(&server.ok("GET", "/api/secretary", None), &server.project);
    let team = server.ok(
        "POST",
        "/api/teams",
        Some(json!({"name": "Workdirs", "workdir": "first workdir"})),
    );
    let team_path = format!("/api/teams/{}", team["id"].as_str().unwrap());
    let body = server.mock_body(&team_path);
    let body_id = body["id"].as_str().unwrap();
    let command = if cfg!(windows) {
        "type workdir-marker.txt"
    } else {
        r#"IFS= read -r marker < workdir-marker.txt; printf '%s\n' "$marker"; exec /bin/sh -i"#
    };
    let machine = server.ok(
        "POST",
        &format!("{team_path}/machines"),
        Some(json!({"name": "Shell", "status": "running", "command": command})),
    );
    let machine_id = machine["id"].as_str().unwrap();
    server.ok(
        "PUT",
        "/api/personas/secretary",
        Some(json!({"provider": "mock"})),
    );
    server.ok(
        "PUT",
        "/api/secretary",
        Some(json!({"workdir": "first workdir"})),
    );

    let root = server.ok("GET", "/api/workspace", None);
    for value in [&root["teams"][0], &root["secretary"]] {
        assert_eq!(value["workdir"], "first workdir");
        assert_path(value, &first);
    }
    assert_path(&server.ok("GET", "/api/secretary", None), &first);
    let attach = |ws: &mut WebSocket<TcpStream>, target: &str, marker: &str| {
        ws_send(ws, json!({"type": "pty.attach", "target": target}));
        let mut attached = false;
        let mut output = String::new();
        while !attached || !output.contains(marker) {
            let event = ws_read(ws);
            assert_ne!(event["type"], "pty.error", "{event}");
            assert_ne!(event["type"], "pty.exit", "{event}");
            if event["target"] == target {
                attached |= event["type"] == "pty.attached";
                if let Some(data) = event["data"].as_str() {
                    output.push_str(data);
                }
            }
        }
    };
    let workdir_line = |target: &str, expected: &std::path::Path| {
        let context =
            fs::read_to_string(server.data.join(format!("ui-pty/{target}/1/context.md"))).unwrap();
        let path = context
            .lines()
            .find_map(|line| line.strip_prefix("- Workdir: `")?.strip_suffix('`'))
            .unwrap();
        assert_eq!(
            PathBuf::from(path).canonicalize().unwrap(),
            expected.canonicalize().unwrap()
        );
    };
    let mut body_ws = websocket_client(&server);
    let mut machine_ws = websocket_client(&server);
    let mut secretary_ws = websocket_client(&server);
    attach(&mut body_ws, body_id, "profile=mock-worker");
    attach(&mut machine_ws, machine_id, "first-cwd-marker");
    attach(&mut secretary_ws, "secretary", "profile=secretary");
    workdir_line(body_id, &first);
    workdir_line("secretary", &first);

    assert_invalid(
        "PUT",
        &team_path,
        json!({"workdir": "first workdir/workdir-marker.txt"}),
    );
    assert_invalid("PUT", "/api/secretary", json!({"workdir": "missing"}));
    assert_path(
        &server.ok("GET", "/api/workspace", None)["teams"][0],
        &first,
    );
    assert_path(&server.ok("GET", "/api/secretary", None), &first);
    server.ok("PUT", &team_path, Some(json!({"workdir": second})));
    server.ok(
        "PUT",
        "/api/secretary",
        Some(json!({"workdir": "second workdir"})),
    );
    for (ws, target) in [
        (&mut body_ws, body_id),
        (&mut machine_ws, machine_id),
        (&mut secretary_ws, "secretary"),
    ] {
        loop {
            let event = ws_read(ws);
            if event["type"] == "pty.detached" {
                assert_eq!(
                    event,
                    json!({"type": "pty.detached", "target": target, "reason": "session_stopped"})
                );
                break;
            }
        }
    }

    attach(&mut body_ws, body_id, "profile=mock-worker");
    attach(&mut machine_ws, machine_id, "second-cwd-marker");
    attach(&mut secretary_ws, "secretary", "profile=secretary");
    workdir_line(body_id, &second);
    workdir_line("secretary", &second);

    let team = server.ok("PUT", &team_path, Some(json!({"workdir": ""})));
    let secretary = server.ok("PUT", "/api/secretary", Some(json!({"workdir": null})));
    for value in [&team, &secretary] {
        assert!(value["workdir"].is_null());
        assert_path(value, &server.project);
    }
}

#[test]
fn osc7501_query_returns_capabilities_to_the_child_without_notifying_clients() {
    let server = Server::start();
    let expected =
        b"\x1b]7501;?:states=idle,working,done,blocked,error:kinds=permission,question,auth\x07";
    #[cfg(unix)]
    let command = format!(
        "PATH=/usr/bin:/bin:$PATH; stty raw -echo && printf '\\033]7501;?\\007' && dd bs=1 count={} of=capabilities.bin 2>/dev/null && printf 'capabilities received\\r\\n'",
        expected.len()
    );
    #[cfg(windows)]
    let command = {
        fs::write(
            server.project.join("query.ps1"),
            format!(
                r#"
Add-Type @'
using System;
using System.Runtime.InteropServices;
public static class PtyInputMode {{
    [DllImport("kernel32.dll")] public static extern IntPtr GetStdHandle(int handle);
    [DllImport("kernel32.dll")] public static extern bool SetConsoleMode(IntPtr handle, uint mode);
}}
'@
if (-not [PtyInputMode]::SetConsoleMode([PtyInputMode]::GetStdHandle(-10), 0x200)) {{ exit 1 }}
if (-not [PtyInputMode]::SetConsoleMode([PtyInputMode]::GetStdHandle(-11), 5)) {{ exit 1 }}
[Console]::Write([string][char]27 + ']7501;?' + [char]7)
$inputStream = [Console]::OpenStandardInput()
$bytes = New-Object byte[] {length}
for ($offset = 0; $offset -lt $bytes.Length; $offset += $count) {{
    $count = $inputStream.Read($bytes, $offset, $bytes.Length - $offset)
    if ($count -eq 0) {{ exit 1 }}
}}
[IO.File]::WriteAllBytes((Join-Path (Get-Location) 'capabilities.bin'), $bytes)
[Console]::WriteLine('capabilities received')
"#,
                length = expected.len(),
            ),
        )
        .unwrap();
        "powershell.exe -NoProfile -ExecutionPolicy Bypass -File query.ps1".to_owned()
    };
    let team = server.ok(
        "POST",
        "/api/teams",
        Some(json!({"name": "Protocol query"})),
    );
    let machine = server.ok(
        "POST",
        &format!("/api/teams/{}/machines", team["id"].as_str().unwrap()),
        Some(json!({"name": "Capability probe", "status": "working", "command": command})),
    );
    let mut ws = websocket_client(&server);
    ws_send(
        &mut ws,
        json!({"type": "pty.attach", "target": machine["id"]}),
    );
    let mut output = String::new();
    while !output.contains("capabilities received") {
        let frame = ws
            .read()
            .unwrap_or_else(|error| panic!("{error}: {output}"));
        let event: Value = serde_json::from_str(frame.to_text().unwrap()).unwrap();
        assert_ne!(event["type"], "osc", "{event}");
        assert_ne!(event["type"], "chat.reply", "{event}");
        assert_ne!(event["type"], "pty.error", "{event}");
        assert_ne!(event["type"], "pty.exit", "{output}");
        if event["type"] == "pty.out" {
            output.push_str(event["data"].as_str().unwrap());
        }
    }
    assert_eq!(
        fs::read(server.project.join("capabilities.bin")).unwrap(),
        expected
    );
    assert_eq!(
        server.ok("GET", "/api/workspace", None)["notification_details"],
        json!([])
    );
}

#[test]
fn osc7501_updates_workspace_body_status_and_notifies_observers() {
    let server = Server::start();
    let team = server.ok(
        "POST",
        "/api/teams",
        Some(json!({"name": "Protocol states"})),
    );
    let team_path = format!("/api/teams/{}", team["id"].as_str().unwrap());
    let body = server.mock_body(&team_path);
    let target = body["id"].as_str().unwrap();
    let mut attached = websocket_client(&server);
    let mut observer = websocket_client(&server);
    ws_send(
        &mut attached,
        json!({"type": "pty.attach", "target": target}),
    );
    while ws_read(&mut attached)["type"] != "pty.attached" {}

    let workspace = || server.ok("GET", "/api/workspace", None);
    for (payload, status, detail) in [
        ("state=working:app=codex", "working", None),
        (
            "state=blocked:kind=question:msg=T2s/",
            "ask",
            Some("question: Ok?"),
        ),
        ("state=idle:app=codex", "idle", None),
        ("state=error:app=codex", "stopped", Some("state=error")),
        ("state=done:app=codex", "idle", None),
    ] {
        ws_send(
            &mut attached,
            json!({
                "type": "pty.input", "data": format!("osc7501 {payload}{}", pty_enter())
            }),
        );
        assert_eq!(
            ws_read(&mut observer),
            json!({
                "type": "status.changed", "target": target, "status": status, "source": "osc7501"
            })
        );
        let osc = ws_read(&mut observer);
        assert_eq!(osc["type"], "osc");
        assert_eq!(osc["protocol"], "osc7501");
        assert_eq!(osc["payload"], payload);
        assert_eq!(osc["detail"], json!(detail));
        let view = workspace();
        assert_eq!(view["teams"][0]["bodies"][0]["status"], status);
        if let Some(detail) = detail {
            assert_eq!(
                view["notification_details"]
                    .as_array()
                    .unwrap()
                    .last()
                    .unwrap()["detail"],
                detail
            );
        }
        if status == "stopped" {
            server.ok("PUT", &team_path, Some(json!({"name": "Recovering"})));
            assert_eq!(ws_read(&mut observer)["type"], "state.changed");
        }
    }

    ws_send(
        &mut attached,
        json!({
            "type": "pty.input", "data": format!("crash{}", pty_enter())
        }),
    );
    assert_eq!(
        ws_read(&mut observer),
        json!({
            "type": "status.changed", "target": target, "status": "stopped", "source": "exit"
        })
    );
    assert_eq!(workspace()["teams"][0]["bodies"][0]["status"], "stopped");
}

#[test]
fn workspace_chat_sends_to_pty_and_only_osc7577_creates_assistant_replies() {
    let server = Server::start();
    let team = server.ok("POST", "/api/teams", Some(json!({"name": "Chat"})));
    let team_path = format!("/api/teams/{}", team["id"].as_str().unwrap());
    let body = server.mock_body(&team_path);
    let target = body["id"].as_str().unwrap();
    let chat_path = format!("/api/bodies/{target}/chat");
    server.ok(
        "POST",
        "/api/library/skills",
        Some(json!({
        "id": "review-skill", "name": "Review", "when_to_use": "During a review.",
        "body": "Read the changed files."
        })),
    );
    server.ok(
        "POST",
        "/api/library/tools",
        Some(json!({
        "id": "diff-tool", "name": "Diff", "when_to_use": "Before committing.",
        "command": "git diff --cached"
        })),
    );
    server.ok(
        "PUT",
        "/api/personas/mock-worker",
        Some(json!({
            "equipped_skill_ids": ["review-skill"], "equipped_tool_ids": ["diff-tool"]
        })),
    );
    let mut ws = websocket_client(&server);
    let workspace_chat =
        || server.ok("GET", "/api/workspace", None)["teams"][0]["bodies"][0]["chat"].clone();
    assert_eq!(
        server.ok("POST", &chat_path, Some(json!({"message": "unsent"}))),
        json!({"delivered": false}),
    );
    assert_eq!(workspace_chat(), json!([]));
    ws_send(&mut ws, json!({"type": "pty.attach", "target": target}));
    while ws_read(&mut ws)["type"] != "pty.attached" {}
    let context =
        fs::read_to_string(server.data.join(format!("ui-pty/{target}/1/context.md"))).unwrap();
    assert!(context.contains("Read the changed files."));
    assert!(context.contains("git diff --cached"));
    assert!(!context.contains("gyumu status --workspace --json"));

    let command = "raw-terminal-output";
    let marker = "[mock-ai echo] raw-terminal-output";
    let mut user_entry = server.ok("POST", &chat_path, Some(json!({"message": command})));
    assert_eq!(user_entry["human"], true);
    assert_eq!(
        user_entry.as_object_mut().unwrap().remove("delivered"),
        Some(json!(true))
    );
    let mut output = String::new();
    while !output.contains(marker) {
        let message = ws_read(&mut ws);
        assert_ne!(message["type"], "chat.reply");
        if message["type"] == "pty.out" {
            output.push_str(message["data"].as_str().unwrap());
        }
    }
    assert_eq!(workspace_chat(), json!([user_entry]));

    let payload = "msg=5LiA6KGM55uuCuS6jOihjOebrg==";
    let command = format!("osc7577 {payload}{}", pty_enter());
    ws_send(&mut ws, json!({"type": "pty.input", "data": command}));
    let reply = loop {
        let message = ws_read(&mut ws);
        if message["type"] == "osc" && message["protocol"] == "osc7577" {
            assert_eq!(message["payload"], "一行目\n二行目");
        }
        if message["type"] == "chat.reply" {
            break message;
        }
    };
    assert_eq!(reply["type"], "chat.reply");
    assert_eq!(reply["target"], target);
    let entry = &reply["entry"];
    assert_eq!(entry["human"], false);
    assert_eq!(entry["message"], "一行目\n二行目");
    assert!(entry["id"].as_str().unwrap().starts_with("chat-"));
    assert_eq!(workspace_chat(), json!([user_entry, entry]));
    let saved: Value =
        serde_json::from_slice(&fs::read(server.data.join("ui-workspace.json")).unwrap()).unwrap();
    assert_eq!(
        saved["teams"][0]["bodies"][0]["chat"],
        json!([user_entry, entry])
    );
    let mut observer = websocket_client(&server);
    let secret_command = command.replace(payload, "msg=Z2hwX29zY19maXh0dXJl");
    ws_send(
        &mut ws,
        json!({"type": "pty.input", "data": secret_command}),
    );
    let masked = "[hidden credential-like value]";
    let broadcast = ws_read(&mut observer);
    assert_eq!(broadcast["type"], "chat.reply");
    assert_eq!(broadcast["entry"]["message"], masked);
    loop {
        let message = ws_read(&mut ws);
        if message["type"] == "osc" && message["protocol"] == "osc7577" {
            assert_eq!(message["payload"], masked);
        }
        if message["type"] == "chat.reply" {
            assert_eq!(message, broadcast);
            break;
        }
    }
    assert_eq!(workspace_chat()[2]["message"], masked);
    let exit = if cfg!(windows) { "exit\r" } else { "exit\n" };
    ws_send(&mut ws, json!({"type": "pty.input", "data": exit}));
    loop {
        let message = ws_read(&mut ws);
        if message["type"] == "pty.exit" {
            assert_eq!(message["target"], target);
            break;
        }
    }
    assert_eq!(
        server.ok("GET", "/api/workspace", None)["teams"][0]["bodies"][0]["status"],
        "stopped"
    );
    assert_eq!(
        server.ok("POST", &chat_path, Some(json!({"message": "unsent"}))),
        json!({"delivered": false}),
    );
}

#[test]
fn secretary_chat_starts_the_provider_and_switches_persona() {
    let server = Server::start();
    let initial = server.ok("GET", "/api/secretary", None);
    assert_eq!(initial["persona_id"], "secretary");
    assert_eq!(
        server
            .call(
                "POST",
                "/api/secretary/chat",
                Some(json!({"message": "x", "query": "blocked"}))
            )
            .0,
        400
    );
    server.ok(
        "PUT",
        "/api/personas/secretary",
        Some(json!({"provider": "mock"})),
    );
    assert_eq!(server.ok("GET", "/api/secretary", None)["chat"], json!([]));
    let message = "  Which teams are waiting?  ";
    let response = server.ok(
        "POST",
        "/api/secretary/chat",
        Some(json!({"message": message})),
    );
    assert_eq!(response["delivered"], true);
    assert_eq!(response["chat"].as_array().unwrap().len(), 1);
    assert_eq!(response["chat"][0]["message"], message);
    assert_eq!(response["chat"][0]["human"], true);
    let mut ws = websocket_client(&server);
    ws_send(
        &mut ws,
        json!({"type": "pty.attach", "target": "secretary"}),
    );
    let mut output = String::new();
    let mut attached = false;
    while !attached || !output.contains("[mock-ai echo]   Which teams are waiting?  ") {
        let event = ws_read(&mut ws);
        assert_ne!(event["type"], "pty.error", "{event}");
        assert_ne!(event["type"], "chat.reply", "{event}");
        if event["type"] == "pty.out" {
            output.push_str(event["data"].as_str().unwrap());
        }
        attached |= event["type"] == "pty.attached";
    }
    assert!(output.contains("profile=secretary"), "{output}");
    let context = fs::read_to_string(server.data.join("ui-pty/secretary/1/context.md")).unwrap();
    assert!(context.contains("gyumu status --workspace --json"));
    assert!(!context.contains(message.trim()));
    ws_send(
        &mut ws,
        json!({"type": "pty.input", "data": format!("osc7501 Waiting for review{}", pty_enter())}),
    );
    loop {
        let event = ws_read(&mut ws);
        if event["type"] == "osc" && event["protocol"] == "osc7501" {
            assert_eq!(event["payload"], "Waiting for review");
            break;
        }
    }
    let summary = server.workspace_status(&[("GYUMU_PERSONA_ID", "secretary")]);
    let summary: Value = serde_json::from_slice(&summary.stdout).unwrap();
    assert_eq!(summary["unread_notifications"], 1);
    assert_eq!(
        summary["notification_details"][0]["payload"],
        "Waiting for review"
    );
    assert_eq!(
        server.ok("GET", "/api/secretary", None)["chat"],
        response["chat"]
    );
    ws_send(
        &mut ws,
        json!({"type": "pty.input", "data": format!("osc7501 state=working:app=codex{}", pty_enter())}),
    );
    loop {
        let event = ws_read(&mut ws);
        if event["type"] == "status.changed" {
            assert_eq!(event["target"], "secretary");
            assert_eq!(event["status"], "working");
            break;
        }
    }
    assert_eq!(
        server.ok("GET", "/api/secretary", None)["status"],
        "working"
    );

    let response = server.ok(
        "POST",
        "/api/secretary/chat",
        Some(json!({"message": "osc7577 msg=5LiA6KGM55uuCuS6jOihjOebrg=="})),
    );
    assert_eq!(response["chat"].as_array().unwrap().len(), 2);
    let reply = loop {
        let event = ws_read(&mut ws);
        if event["type"] == "chat.reply" {
            break event;
        }
    };
    assert_eq!(reply["target"], "secretary");
    assert_eq!(reply["entry"]["message"], "一行目\n二行目");
    assert_eq!(reply["entry"]["human"], false);
    assert_eq!(
        server.ok("GET", "/api/secretary", None)["chat"][2],
        reply["entry"]
    );

    server.ok(
        "POST",
        "/api/personas",
        Some(json!({"id": "alternate", "provider": "mock"})),
    );
    let updated = server.ok(
        "PUT",
        "/api/secretary",
        Some(json!({"persona_id": "alternate"})),
    );
    assert_eq!(updated["persona_id"], "alternate");
    assert_eq!(updated["started"], true);
    loop {
        let event = ws_read(&mut ws);
        if event["type"] == "pty.detached" {
            assert_eq!(event["target"], "secretary");
            break;
        }
    }
    ws_send(
        &mut ws,
        json!({"type": "pty.attach", "target": "secretary"}),
    );
    let mut output = String::new();
    while !output.contains("profile=alternate") {
        let event = ws_read(&mut ws);
        assert_ne!(event["type"], "pty.error", "{event}");
        if event["type"] == "pty.out" {
            output.push_str(event["data"].as_str().unwrap());
        }
    }
    assert!(!output.contains("profile=secretary"));
    assert_eq!(
        server.ok("GET", "/api/secretary", None)["persona_id"],
        "alternate"
    );
    assert_eq!(
        server.ok("GET", "/api/secretary", None)["chat"]
            .as_array()
            .unwrap()
            .len(),
        3
    );
    assert!(
        !server
            .workspace_status(&[("GYUMU_INDIVIDUAL_ID", "secretary")])
            .status
            .success()
    );
    server.ok(
        "POST",
        "/api/workspace/notifications/read",
        Some(json!({"target": "secretary"})),
    );
    assert_eq!(
        server.ok("GET", "/api/workspace", None)["notification_details"],
        json!([])
    );
    server.ok(
        "PUT",
        "/api/personas/secretary",
        Some(json!({
            "limits": { "context_pack_tokens_estimated": 1 }
        })),
    );
    let failed = server.ok(
        "PUT",
        "/api/secretary",
        Some(json!({"persona_id": "secretary"})),
    );
    assert_eq!(failed["started"], false);
    assert_eq!(
        server.ok(
            "POST",
            "/api/secretary/chat",
            Some(json!({"message": "Undelivered"}))
        ),
        json!({"delivered": false})
    );
    assert_eq!(
        server.ok("GET", "/api/secretary", None)["chat"],
        failed["chat"]
    );
}

fn pty_enter() -> char {
    if cfg!(windows) { '\r' } else { '\n' }
}

#[cfg(windows)]
#[test]
fn windows_provider_wrapper_receives_model_and_context_as_arguments() {
    let fixture = tempfile::tempdir().unwrap();
    fs::write(
        fixture.path().join("codex.cmd"),
        concat!(
            "@echo off\r\n",
            "setlocal\r\n",
            "\"%SystemRoot%\\System32\\WindowsPowerShell\\v1.0\\powershell.exe\" -NoProfile -File \"%~dp0inspect.ps1\" %*\r\n",
            "gyumu status --workspace --json > workspace-status.json\r\n",
            "gyumu reply --message workspace-wrapper-reply >nul\r\n",
            "pause >nul\r\n",
        ),
    )
    .unwrap();
    fs::write(
        fixture.path().join("inspect.ps1"),
        r#"
[Console]::WriteLine("model=" + $args[1])
if ($args.Length -eq 6 -and $args[5].Contains("wrapper & echo ! %") -and
    $args[5].Contains("gyumu status --workspace --json")) {
    [Console]::WriteLine("context-argument-ok")
}
"#,
    )
    .unwrap();
    let server = Server::start_inner(false, Some(fixture.path().as_os_str()));
    server.ok(
        "PUT",
        "/api/personas/secretary",
        Some(json!({
            "model": "model wrapper & literal", "soul": "wrapper & echo ! %"
        })),
    );
    let mut ws = websocket_client(&server);
    ws_send(
        &mut ws,
        json!({"type": "pty.attach", "target": "secretary"}),
    );
    let mut output = String::new();
    let mut reply_received = false;
    while !reply_received || !output.contains("context-argument-ok") {
        let event = ws_read(&mut ws);
        assert_ne!(event["type"], "pty.error", "{event}");
        if event["type"] == "pty.out" {
            output.push_str(event["data"].as_str().unwrap());
        }
        if event["type"] == "chat.reply" {
            assert_eq!(event["entry"]["message"], "workspace-wrapper-reply");
            reply_received = true;
        }
    }
    assert!(output.contains("model=model wrapper & literal"), "{output}");
    let status: Value =
        serde_json::from_slice(&fs::read(server.project.join("workspace-status.json")).unwrap())
            .unwrap();
    assert_eq!(status["teams"], json!([]));
}

fn websocket_upgrade(
    server: &Server,
    path: &str,
    host: &str,
    origin: Option<&str>,
) -> (TcpStream, String) {
    websocket_upgrade_with(server, path, host, origin, "13", true)
}

fn websocket_upgrade_with(
    server: &Server,
    path: &str,
    host: &str,
    origin: Option<&str>,
    version: &str,
    authenticated: bool,
) -> (TcpStream, String) {
    let mut socket = TcpStream::connect(&server.authority).unwrap();
    socket
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let origin = origin.map_or_else(String::new, |origin| format!("Origin: {origin}\r\n"));
    let cookie = if authenticated {
        format!("Cookie: gyumu_session={}\r\n", server.token)
    } else {
        String::new()
    };
    write!(
        socket,
        "GET {path} HTTP/1.1\r\nHost: {host}\r\n{origin}{cookie}\
        Connection: keep-alive, Upgrade\r\nUpgrade: websocket\r\nSec-WebSocket-Version: {version}\r\n\
        Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\r\n"
    )
    .unwrap();
    let mut header = Vec::new();
    while !header.ends_with(b"\r\n\r\n") {
        let mut byte = [0];
        socket.read_exact(&mut byte).unwrap();
        header.push(byte[0]);
    }
    (socket, String::from_utf8(header).unwrap())
}

fn websocket_client(server: &Server) -> WebSocket<TcpStream> {
    let (socket, head) = websocket_upgrade(server, "/ws", &server.authority, Some(&server.origin));
    assert!(
        head.starts_with("HTTP/1.1 101 Switching Protocols\r\n"),
        "{head}"
    );
    assert!(
        head.contains("Sec-WebSocket-Accept: s3pPLMBiTxaQ9kYGzzhZRbK+xOo="),
        "{head}"
    );
    let mut ws = WebSocket::from_raw_socket(socket, Role::Client, None);
    assert_eq!(
        ws_read(&mut ws),
        json!({"type": "hello", "gyumu_version": env!("CARGO_PKG_VERSION"), "ui_version": UI_VERSION})
    );
    ws
}

fn ws_read(ws: &mut WebSocket<TcpStream>) -> Value {
    serde_json::from_str(ws.read().unwrap().to_text().unwrap()).unwrap()
}

fn ws_send(ws: &mut WebSocket<TcpStream>, message: Value) {
    ws.send(Message::Text(message.to_string())).unwrap();
}

struct Server {
    _temp: TempDir,
    child: Child,
    authority: String,
    origin: String,
    token: String,
    project: PathBuf,
    data: PathBuf,
    tmux_socket: Option<String>,
}

impl Server {
    fn start() -> Self {
        Self::start_with_tmux(false)
    }

    fn start_with_tmux(enable_tmux: bool) -> Self {
        Self::start_inner(enable_tmux, None)
    }

    fn start_inner(enable_tmux: bool, provider_path: Option<&std::ffi::OsStr>) -> Self {
        Self::start_with_env(enable_tmux, provider_path, &[])
    }

    fn start_with_env(
        enable_tmux: bool,
        provider_path: Option<&std::ffi::OsStr>,
        env: &[(&str, &str)],
    ) -> Self {
        let project_id = if enable_tmux {
            uuid::Uuid::new_v4().simple().to_string()[..16].to_owned()
        } else {
            "fixture-id".into()
        };
        let temp = tempfile::tempdir().unwrap();
        let project = temp.path().join("project");
        let data = temp.path().join("data");
        fs::create_dir_all(project.join(".gyumu")).unwrap();
        fs::create_dir(&data).unwrap();
        fs::write(
            project.join(".gyumu/project.toml"),
            format!(
                "schema_version = 1\n[project]\nname = \"Original\"\nid = \"{project_id}\"\n\
                 [context_manager]\nbackend = \"local\"\n\
                 [private]\ntoken = \"{CONNECTION_TOKEN}\"\n"
            ),
        )
        .unwrap();
        fs::write(
            data.join("config.toml"),
            "[work]\nbackend = \"local\"\nprofile = \"prior-profile\"\n",
        )
        .unwrap();
        fs::write(
            data.join("connection.json"),
            json!({ "token": CONNECTION_TOKEN }).to_string(),
        )
        .unwrap();
        let mut command = Command::new(env!("CARGO_BIN_EXE_gyumu"));
        command
            .args(["ui", "--port", "0", "--project"])
            .arg(&project)
            .arg("--data-dir")
            .arg(&data)
            .env("GYUMU_LEASE_TOKEN", LEASE)
            .envs(env.iter().copied())
            .stdout(Stdio::piped());
        if !enable_tmux {
            command
                .env("GYUMU_UI_NO_TMUX", "1")
                .env("PATH", provider_path.unwrap_or_default());
        }
        let child = command.spawn().unwrap();
        let mut server = Self {
            _temp: temp,
            child,
            authority: String::new(),
            origin: String::new(),
            token: String::new(),
            project,
            data,
            tmux_socket: enable_tmux.then(|| format!("gyumu-{project_id}")),
        };
        server.read_startup();
        server
    }

    fn read_startup(&mut self) {
        let stdout = self.child.stdout.take().unwrap();
        let (send, receive) = mpsc::channel();
        thread::spawn(move || {
            let mut line = String::new();
            let mut stdout = BufReader::new(stdout);
            let result = stdout.read_line(&mut line).map(|_| line);
            let _ = send.send(result);
            let _ = std::io::copy(&mut stdout, &mut std::io::sink());
        });
        let line = receive
            .recv_timeout(Duration::from_secs(10))
            .unwrap()
            .unwrap();
        let (origin, token) = line.trim().split_once("/?token=").unwrap();
        assert_eq!(hex::decode(token).unwrap().len(), 32);
        self.origin = origin.to_owned();
        self.token = token.to_owned();
        self.authority = self.origin.strip_prefix("http://").unwrap().to_owned();
        let address: std::net::SocketAddr = self.authority.parse().unwrap();
        assert_eq!(address.ip().to_string(), "127.0.0.1");
        assert_ne!(address.port(), 0);
    }

    fn mock_body(&self, team_path: &str) -> Value {
        self.ok(
            "POST",
            "/api/personas",
            Some(json!({"id": "mock-worker", "provider": "mock"})),
        );
        self.ok(
            "POST",
            &format!("{team_path}/bodies"),
            Some(json!({"persona_id": "mock-worker"})),
        )
    }

    fn workspace_status(&self, env: &[(&str, &str)]) -> std::process::Output {
        Command::new(env!("CARGO_BIN_EXE_gyumu"))
            .args(["status", "--workspace", "--json"])
            .env("GYUMU_PROJECT_ROOT", &self.project)
            .env("GYUMU_DATA_DIR", &self.data)
            .env_remove("GYUMU_PERSONA_ID")
            .env_remove("GYUMU_INDIVIDUAL_ID")
            .env_remove("GYUMU_LEASE_TOKEN")
            .envs(env.iter().copied())
            .output()
            .unwrap()
    }

    fn exchange(
        &self,
        method: &str,
        path: &str,
        host: &str,
        origin: Option<&str>,
        body: Option<Value>,
    ) -> (u16, String) {
        let mut request = format!(
            "{method} {path} HTTP/1.1\r\nHost: {host}\r\nX-Gyumu-Token: {}\r\n",
            self.token
        );
        if let Some(origin) = origin {
            request.push_str(&format!("Origin: {origin}\r\n"));
        }
        if let Some(body) = body {
            let body = body.to_string();
            request.push_str(&format!(
                "Content-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
                body.len()
            ));
        } else {
            request.push_str("\r\n");
        }
        let (status, _, body) = self.raw_exchange(&request);
        (status, body)
    }

    fn raw_exchange(&self, request: &str) -> (u16, String, String) {
        let mut stream = TcpStream::connect(&self.authority).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(15)))
            .unwrap();
        stream
            .set_write_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        stream.write_all(request.as_bytes()).unwrap();
        let mut response = String::new();
        stream.read_to_string(&mut response).unwrap();
        assert!(!response.contains(LEASE));
        assert!(!response.contains(CONNECTION_TOKEN));
        let (headers, body) = response.split_once("\r\n\r\n").unwrap();
        let status = headers.split_whitespace().nth(1).unwrap().parse().unwrap();
        (status, headers.to_owned(), body.to_owned())
    }

    fn call(&self, method: &str, path: &str, body: Option<Value>) -> (u16, Value) {
        let origin = (method != "GET").then_some(self.origin.as_str());
        let (status, response) = self.exchange(method, path, &self.authority, origin, body);
        (status, serde_json::from_str(&response).unwrap())
    }

    fn ok(&self, method: &str, path: &str, body: Option<Value>) -> Value {
        let (status, value) = self.call(method, path, body);
        assert_eq!(status, 200, "{method} {path}: {value}");
        value
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        if let Some(socket) = &self.tmux_socket {
            let _ = Command::new("tmux")
                .args(["-L", socket, "kill-server"])
                .output();
        }
    }
}

#[test]
fn shell_selection_validates_and_round_trips_every_target() {
    let server = Server::start();
    let catalog = server.ok("GET", "/api/shells", None);
    let shells = catalog["shells"].as_array().unwrap();
    assert!(shells.iter().any(|shell| shell["id"] == catalog["default"]));
    let selected = catalog["default"].as_str().unwrap();
    assert!(shells.iter().all(|shell| shell["persistent_tmux"] == false));
    let team = server.ok(
        "POST",
        "/api/teams",
        Some(json!({"name": "Shells", "shell": selected})),
    );
    let team_path = format!("/api/teams/{}", team["id"].as_str().unwrap());
    assert_eq!(team["shell"], selected);
    let body = server.mock_body(&team_path);
    assert!(body["shell"].is_null());
    let body_path = format!("{team_path}/bodies/{}", body["id"].as_str().unwrap());
    let machine = server.ok(
        "POST",
        &format!("{team_path}/machines"),
        Some(json!({"name": "Shell test", "shell": selected})),
    );
    assert_eq!(machine["shell"], selected);
    let machine_path = format!("{team_path}/machines/{}", machine["id"].as_str().unwrap());

    for path in [&*team_path, &*body_path, &*machine_path, "/api/secretary"] {
        assert_eq!(
            server
                .call("PUT", path, Some(json!({"shell": "sh; exit"})))
                .0,
            400
        );
        assert_eq!(
            server.ok("PUT", path, Some(json!({"shell": selected})))["shell"],
            selected
        );
        assert!(server.ok("PUT", path, Some(json!({"shell": null})))["shell"].is_null());
    }
    for (path, body) in [
        (
            "/api/teams".to_owned(),
            json!({"name": "Invalid", "shell": "/bin/sh"}),
        ),
        (
            format!("{team_path}/bodies"),
            json!({"persona_id": "mock-worker", "shell": " pwsh"}),
        ),
        (
            format!("{team_path}/machines"),
            json!({"name": "Invalid", "shell": "cmd.exe"}),
        ),
    ] {
        assert_eq!(server.call("POST", &path, Some(body)).0, 400);
    }
    let body = server.ok(
        "POST",
        &format!("{team_path}/bodies"),
        Some(json!({"persona_id": "mock-worker", "shell": selected})),
    );
    assert_eq!(body["shell"], selected);
}

#[test]
fn server_descriptor_and_shutdown_require_auth_and_keep_or_stop_sessions() {
    let mut server = Server::start();
    let descriptor = fs::read_dir(&server.data)
        .unwrap()
        .flatten()
        .map(|entry| entry.path())
        .find(|path| {
            path.extension().is_some_and(|ext| ext == "json")
                && path
                    .file_name()
                    .unwrap()
                    .to_string_lossy()
                    .starts_with("ui-server-")
        })
        .expect("saved UI server descriptor");
    let saved: Value = serde_json::from_slice(&fs::read(&descriptor).unwrap()).unwrap();
    assert_eq!(saved["pid"], server.child.id());
    assert_eq!(
        saved["project_root"],
        server.project.canonicalize().unwrap().to_str().unwrap()
    );
    assert_eq!(
        saved["url"],
        format!("{}/?token={}", server.origin, server.token)
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            fs::metadata(&descriptor).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }
    for path in ["/api/health", "/api/shells"] {
        assert_eq!(
            server
                .raw_exchange(&format!(
                    "GET {path} HTTP/1.1\r\nHost: {}\r\n\r\n",
                    server.authority
                ))
                .0,
            401
        );
    }
    assert_eq!(
        server
            .raw_exchange(&format!(
                "POST /api/shutdown HTTP/1.1\r\nHost: {}\r\nOrigin: {}\r\n\r\n",
                server.authority, server.origin
            ))
            .0,
        401
    );
    assert_eq!(
        server
            .exchange(
                "POST",
                "/api/shutdown",
                &server.authority,
                Some("http://localhost:1"),
                Some(json!({"stop_background": true}))
            )
            .0,
        403
    );
    assert_eq!(server.call("POST", "/api/shutdown", Some(json!({}))).0, 400);
    assert_eq!(
        server.ok("GET", "/api/health", None)["pid"],
        server.child.id()
    );

    let team = server.ok("POST", "/api/teams", Some(json!({"name": "Shutdown"})));
    let team = team["id"].as_str().unwrap();
    let body = server.mock_body(&format!("/api/teams/{team}"));
    let target = body["id"].as_str().unwrap();
    let mut ws = websocket_client(&server);
    ws_send(&mut ws, json!({"type": "pty.attach", "target": target}));
    while ws_read(&mut ws)["type"] != "pty.attached" {}
    assert_eq!(server.ok("GET", "/api/health", None)["active_sessions"], 1);

    let keep = server.ok(
        "POST",
        "/api/shutdown",
        Some(json!({"stop_background": false})),
    );
    assert_eq!(keep["kept_background"], true);
    assert_eq!(keep["stopped_background"], false);
    while let Ok(message) = ws.read() {
        if matches!(message, Message::Close(_)) {
            break;
        }
    }
    assert!(descriptor.exists());
    assert_eq!(server.ok("GET", "/api/health", None)["active_sessions"], 1);

    let stop = server.ok(
        "POST",
        "/api/shutdown",
        Some(json!({"stop_background": true})),
    );
    assert_eq!(stop["stopped_background"], true);
    assert!(server.child.wait().unwrap().success());
    assert!(!descriptor.exists());
}

#[cfg(unix)]
#[test]
fn ui_tmux_session_persists_across_detach_and_server_restart_until_stopped() {
    if !Command::new("tmux")
        .arg("-V")
        .output()
        .is_ok_and(|output| output.status.success())
    {
        eprintln!("tmux unavailable: skipping persistent PTY test");
        return;
    }
    let mut server = Server::start_with_env(true, None, &[("GYUMU_UI_NO_TMUX", "0")]);
    let mut hash = 0xcbf29ce484222325_u64;
    for byte in server
        .project
        .canonicalize()
        .unwrap()
        .as_os_str()
        .as_encoded_bytes()
    {
        hash = (hash ^ u64::from(*byte)).wrapping_mul(0x100000001b3);
    }
    let socket = format!("gyumu-ui-{hash:016x}");
    server.tmux_socket = Some(socket.clone());
    let team = server.ok(
        "POST",
        "/api/teams",
        Some(json!({"name": "Persistent", "shell": "sh"})),
    );
    let team_path = format!("/api/teams/{}", team["id"].as_str().unwrap());
    let body = server.mock_body(&team_path);
    let target = body["id"].as_str().unwrap();
    let session = format!("t-{target}");
    let tmux = |args: &[&str]| {
        Command::new("tmux")
            .args(["-L", &socket])
            .args(args)
            .output()
            .unwrap()
    };
    let pane_pid = || {
        let output = tmux(&["display-message", "-p", "-t", &session, "#{pane_pid}"]);
        assert!(output.status.success(), "{:?}", output.stderr);
        output.stdout
    };
    let attach = |server: &Server, target: &str| {
        let mut ws = websocket_client(server);
        ws_send(&mut ws, json!({"type": "pty.attach", "target": target}));
        loop {
            let event = ws_read(&mut ws);
            assert_ne!(event["type"], "pty.error", "{event}");
            if event["type"] == "pty.attached" {
                break;
            }
        }
        ws
    };
    let mut ws = attach(&server, target);
    let original = pane_pid();
    ws_send(
        &mut ws,
        json!({"type": "pty.input", "data": "osc7501 state=working:app=mock\r"}),
    );
    loop {
        let event = ws_read(&mut ws);
        if event["type"] == "status.changed" && event["source"] == "osc7501" {
            assert_eq!(event["status"], "working");
            break;
        }
    }
    ws_send(
        &mut ws,
        json!({"type": "pty.input", "data": "osc7577 persisted-reply\r"}),
    );
    while ws_read(&mut ws)["type"] != "chat.reply" {}
    ws.close(None).unwrap();
    drop(ws);
    assert_eq!(pane_pid(), original);
    assert_eq!(server.ok("GET", "/api/health", None)["tmux_sessions"], 1);

    let mut ephemeral = Command::new(env!("CARGO_BIN_EXE_gyumu"));
    let start = |command: &mut Command, project: &std::path::Path, data: &std::path::Path| {
        command
            .args(["ui", "--port", "0", "--project"])
            .arg(project)
            .arg("--data-dir")
            .arg(data)
            .env("GYUMU_UI_NO_TMUX", "0")
            .stdout(Stdio::piped());
    };
    // SIGTERM exercises ordinary server exit. The spawned replacement exercises ephemeral detach.
    assert_eq!(
        unsafe { libc::kill(server.child.id() as i32, libc::SIGTERM) },
        0
    );
    assert!(server.child.wait().unwrap().success());
    assert_eq!(pane_pid(), original);
    start(&mut ephemeral, &server.project, &server.data);
    server.child = ephemeral.arg("--ephemeral").spawn().unwrap();
    server.read_startup();
    assert_eq!(
        server.ok("GET", "/api/workspace", None)["tmux_targets"],
        json!([target])
    );
    drop(attach(&server, target));
    assert_eq!(pane_pid(), original);
    assert_eq!(
        server.ok(
            "POST",
            "/api/shutdown",
            Some(json!({"stop_background": false}))
        )["kept_background"],
        true
    );
    assert!(server.child.wait().unwrap().success());
    assert_eq!(pane_pid(), original);

    let mut persistent = Command::new(env!("CARGO_BIN_EXE_gyumu"));
    start(&mut persistent, &server.project, &server.data);
    server.child = persistent.spawn().unwrap();
    server.read_startup();
    server.ok("POST", &format!("/api/bodies/{target}/stop"), None);
    assert!(
        !tmux(&["has-session", "-t", &format!("={session}")])
            .status
            .success()
    );

    let capability =
        "\x1b]7501;?:states=idle,working,done,blocked,error:kinds=permission,question,auth\x07";
    let command = format!(
        "IFS= read -r request; stty -icanon -echo; printf '\\033]7501;?\\007'; \
         reply=$(dd bs=1 count={} 2>/dev/null); \
         case \"$reply\" in *':kinds=permission,question,auth'*) printf 'query-reply-ok\\n';; esac; \
         IFS= read -r stop",
        capability.len()
    );
    let machine = server.ok(
        "POST",
        &format!("{team_path}/machines"),
        Some(json!({"name": "Background", "status": "idle", "command": command})),
    );
    let machine = machine["id"].as_str().unwrap();
    let mut ws = attach(&server, machine);
    ws_send(&mut ws, json!({"type": "pty.input", "data": "query\r"}));
    let mut terminal = String::new();
    while !terminal.contains("query-reply-ok") {
        let event = ws_read(&mut ws);
        assert_ne!(event["type"], "pty.error", "{event}");
        if event["type"] == "pty.out" {
            terminal.push_str(event["data"].as_str().unwrap());
        }
    }
    drop(ws);
    let stop = Command::new(env!("CARGO_BIN_EXE_gyumu"))
        .args(["ui", "--stop", "--project"])
        .arg(&server.project)
        .arg("--data-dir")
        .arg(&server.data)
        .output()
        .unwrap();
    assert!(
        stop.status.success(),
        "{}",
        String::from_utf8_lossy(&stop.stderr)
    );
    assert!(server.child.wait().unwrap().success());
    assert!(!tmux(&["list-sessions"]).status.success());
}

#[test]
fn authenticates_loopback_browser_sessions_and_requires_credentials() {
    let server = Server::start();
    let request = |method: &str, path: &str, headers: &str| {
        server.raw_exchange(&format!(
            "{method} {path} HTTP/1.1\r\nHost: {}\r\nOrigin: {}\r\n{headers}\r\n",
            server.authority, server.origin,
        ))
    };
    let (status, headers, page) = request("GET", "/", "");
    assert_eq!(status, 200);
    assert!(page.contains(r#"name="token""#));
    assert!(headers.contains("form-action 'self'"));
    assert!(!page.contains(r#"id="screen""#));
    assert!(
        !request("GET", "/?token=invalid", "")
            .1
            .contains("Set-Cookie:")
    );
    assert_eq!(request("GET", "/api/workspace", "").0, 401);
    assert_eq!(
        request("GET", "/api/workspace", "Cookie: gyumu_session=invalid\r\n").0,
        401
    );
    assert_eq!(
        request("GET", &format!("/api/workspace?token={}", server.token), "").0,
        401
    );
    let (status, headers, _) = request("GET", &format!("/?token={}", server.token), "");
    assert_eq!(status, 303);
    assert!(headers.contains("\r\nLocation: /\r\n"));
    let cookie = format!("gyumu_session={}", server.token);
    assert!(headers.contains(&format!(
        "Set-Cookie: {cookie}; HttpOnly; SameSite=Strict; Path=/"
    )));
    let header = format!("Cookie: {cookie}\r\n");
    assert_eq!(request("GET", "/", &header).0, 200);
    assert_eq!(request("GET", "/api/workspace", &header).0, 200);
    server.ok(
        "POST",
        "/api/personas",
        Some(json!({"id": "browser-delete"})),
    );
    assert_eq!(
        request("DELETE", "/api/personas/browser-delete", &header).0,
        200
    );
    assert_eq!(
        request("GET", "/api/personas/browser-delete", &header).0,
        404
    );
}

#[test]
fn serves_embedded_ui_and_saves_allowed_project_and_user_settings() {
    let server = Server::start();
    let (status, page) = server.exchange("GET", "/", &server.authority, None, None);
    assert_eq!(status, 200);
    assert!(page.contains("GYUMU 設定"));
    assert!(page.contains("nonce="));
    assert!(!page.contains("GYUMU_NONCE"));
    let project = server.ok("GET", "/api/project", None);
    assert_eq!(project["project"], json!({ "name": "Original" }));
    assert!(project.get("private").is_none());
    assert_eq!(
        server.ok("GET", "/api/user", None)["context_manager"]["profile"],
        "prior-profile"
    );
    let project = server.ok(
        "PUT",
        "/api/project",
        Some(json!({
            "project": { "name": "更新した Project" },
            "context_manager": { "project": "selected-project", "home": "data-path" },
            "terminal": { "backend": "tmux" },
            "provider": { "default": "mock" },
        })),
    );
    assert_eq!(project["context_manager"]["backend"], "local");
    assert_eq!(project["context_manager"]["home"], "data-path");
    assert_eq!(project["provider"]["default"], "mock");
    let persisted: toml::Value =
        toml::from_str(&fs::read_to_string(server.project.join(".gyumu/project.toml")).unwrap())
            .unwrap();
    assert_eq!(persisted["project"]["id"].as_str(), Some("fixture-id"));
    assert_eq!(
        persisted["project"]["name"].as_str(),
        Some("更新した Project")
    );
    assert_eq!(
        persisted["private"]["token"].as_str(),
        Some(CONNECTION_TOKEN)
    );
    assert_eq!(
        server
            .call(
                "PUT",
                "/api/project",
                Some(json!({ "project": { "id": "changed" } }))
            )
            .0,
        400
    );
    assert_eq!(server.call("GET", "/connection.json", None).0, 404);

    let user = server.ok(
        "PUT",
        "/api/user",
        Some(json!({
            "context_manager": { "home": "other-data-path" },
            "terminal": { "backend": "tmux" },
            "provider": { "default": "claude" },
        })),
    );
    assert_eq!(user["context_manager"]["profile"], "prior-profile");
    assert_eq!(user["context_manager"]["backend"], "local");
    assert_eq!(user["provider"]["default"], "claude");
    server.ok(
        "PUT",
        "/api/user",
        Some(json!({"context_manager": {"profile": null}})),
    );
    assert!(server.ok("GET", "/api/user", None)["context_manager"]["profile"].is_null());
    let status = server.ok("GET", "/api/status", None);
    assert_eq!(status["doctor"]["context_backend"], "local");
    assert_eq!(status["slots_doctor"]["backend"], "local");
    assert_eq!(status["sessions"], json!([]));
}

#[test]
fn refuses_cross_origin_and_untrusted_hosts_before_writing() {
    let server = Server::start();
    let body = json!({ "project": { "name": "changed" } });
    for origin in [Some("https://untrusted.example"), Some("null"), None] {
        let (status, _) = server.exchange(
            "PUT",
            "/api/project",
            &server.authority,
            origin,
            Some(body.clone()),
        );
        assert_eq!(status, 403);
    }
    let (status, _) = server.exchange(
        "PUT",
        "/api/project",
        "untrusted.example",
        Some("http://untrusted.example"),
        Some(body),
    );
    assert_eq!(status, 403);
    let (status, _) = server.exchange("GET", "/api/project", "untrusted.example", None, None);
    assert_eq!(status, 403);
    let (status, _) = server.exchange(
        "POST",
        "/api/profiles",
        &server.authority,
        Some("https://untrusted.example"),
        Some(json!({"name":"blocked"})),
    );
    assert_eq!(status, 403);
    assert_eq!(
        server.ok("GET", "/api/project", None)["project"]["name"],
        "Original"
    );
    assert_eq!(
        server.ok("GET", "/api/profiles", None),
        json!(["default", "secretary"])
    );
}

#[test]
fn edits_profiles_and_soul_and_applies_memory_review_actions() {
    let server = Server::start();
    server.ok("POST", "/api/profiles", Some(json!({ "name": "review" })));
    assert_eq!(
        server.ok("GET", "/api/profiles", None),
        json!(["default", "review", "secretary"])
    );
    assert_eq!(
        server
            .call("POST", "/api/profiles", Some(json!({ "name": "review" })))
            .0,
        409
    );
    let profile = "/api/profiles/review";
    let edit = json!({
        "provider": "mock",
        "slots": { "active_skills": 4, "active_memory_records": 7, "external_tools": 2 },
        "limits": {
            "max_active_individuals": 6, "max_generations_per_work_scope": 14,
            "max_auto_launches_per_work_scope": 17, "max_auto_launches_per_project_per_hour": 32,
            "max_retries_per_operation": 3, "context_pack_tokens_estimated": 7000,
            "context_rebirth_ratio": 0.75,
        },
        "policy": {
            "allow_split": false, "allow_rebirth": false, "allow_memory_candidates": false,
            "allow_automatic_memory_promotion": false, "allow_background_unattended": true,
        },
        "external_tools": ["search", "formatter"],
    });
    let mut expected = edit.clone();
    for permission in [
        "allow_shell_launch",
        "allow_inline_shell",
        "allow_subagents",
        "allow_auto_split",
        "allow_workspace_read",
    ] {
        expected["policy"][permission] = json!(false);
    }
    assert_eq!(server.ok("PUT", profile, Some(edit)), expected);
    assert_eq!(server.ok("GET", profile, None), expected);
    let soul = format!("{profile}/soul");
    let original = server.ok("GET", &soul, None);
    assert_eq!(
        server.call("PUT", &soul, Some(json!({ "text": LEASE }))).0,
        403
    );
    assert_eq!(server.ok("GET", &soul, None), original);
    let text = "# SOUL\n\n人間による編集。\n";
    server.ok("PUT", &soul, Some(json!({ "text": text })));
    assert_eq!(server.ok("GET", &soul, None)["text"], text);
    assert_eq!(
        fs::read_to_string(server.data.join("profiles/review/SOUL.md")).unwrap(),
        text
    );

    let store = MemoryStore::open(
        &server.data.join("memory.sqlite3"),
        &server.data.join("profiles"),
    )
    .unwrap();
    for (id, evidence) in [("mem-approve", true), ("mem-reject", false)] {
        store
            .propose(ProposeMemoryRequest {
                id: Some(id.into()),
                scope: "profile:review".into(),
                kind: "fact".into(),
                content: format!("A candidate for {id}."),
                basis: if evidence {
                    vec!["evidence-record".into()]
                } else {
                    vec![]
                },
                verification: None,
                tags: vec![],
                supersedes: None,
                target_version: None,
            })
            .unwrap();
    }
    let memory = format!("{profile}/memory");
    assert_eq!(
        server.ok("GET", &memory, None)["records"]
            .as_array()
            .unwrap()
            .len(),
        2
    );
    let approve = json!({ "id": "mem-approve", "action": "approve", "approver": "reviewer" });
    assert_eq!(
        server
            .call(
                "POST",
                "/api/profiles/default/memory",
                Some(approve.clone())
            )
            .0,
        404
    );
    assert_eq!(
        server
            .call(
                "POST",
                &memory,
                Some(json!({
                    "id": "mem-reject", "action": "approve", "approver": "reviewer",
                }))
            )
            .0,
        400
    );
    assert_eq!(
        server.ok("POST", &memory, Some(approve))["status"],
        "approved"
    );
    assert_eq!(
        store
            .get("mem-approve")
            .unwrap()
            .unwrap()
            .approved_by
            .as_deref(),
        Some("reviewer")
    );
    assert!(
        server.ok("GET", &memory, None)["index"]
            .as_str()
            .unwrap()
            .contains("mem-approve")
    );
    assert_eq!(
        server.ok(
            "POST",
            &memory,
            Some(json!({
                "id": "mem-reject", "action": "reject", "reason": "Needs evidence",
            }))
        )["status"],
        "rejected"
    );
    assert_eq!(
        server.ok(
            "POST",
            &memory,
            Some(json!({
                "id": "mem-approve", "action": "revoke", "reason": "Superseded guidance",
            }))
        )["status"],
        "revoked"
    );
    assert_eq!(
        store.get("mem-approve").unwrap().unwrap().status,
        MemoryStatus::Revoked
    );
    assert!(
        !server.ok("GET", &memory, None)["index"]
            .as_str()
            .unwrap()
            .contains("mem-approve")
    );
}

#[test]
fn personas_round_trip_configuration_documents_and_skills() {
    let server = Server::start();
    let collection = "/api/personas";
    let persona = "/api/personas/ember";
    let created = server.ok(
        "POST",
        collection,
        Some(json!({
            "id": "ember", "name": "Ember", "provider": "codex",
            "model": "gpt-5.3-codex", "avatar": "ember-fox", "tagline": "Reviewer",
        })),
    );
    for permission in [
        "allow_shell_launch",
        "allow_inline_shell",
        "allow_subagents",
        "allow_auto_split",
        "allow_workspace_read",
    ] {
        assert_eq!(created["config"]["policy"][permission], false);
    }
    assert_eq!(created["config"]["model"], "gpt-5.3-codex");
    assert_eq!(created["cli_preview"], "codex --model gpt-5.3-codex");
    assert!(server.data.join("profiles/ember/COMMON.md").is_file());
    assert_eq!(
        server
            .call("POST", collection, Some(json!({"id": "ember"})))
            .0,
        409
    );

    let updated = server.ok(
        "PUT",
        persona,
        Some(json!({
            "config": {
                "name": "Ember II", "avatar": "volt-owl", "tagline": null,
                "model": "  ", "slots": { "active_skills": 2 },
                "external_tools": ["git"],
                "policy": { "allow_shell_launch": true, "allow_subagents": true, "allow_workspace_read": true },
            },
            "soul": "Review the change.", "memory": "Verified details.",
        })),
    );
    assert_eq!(updated["config"]["model"], Value::Null);
    assert_eq!(updated["cli_preview"], "codex");
    assert_eq!(updated["config"]["slots"]["active_skills"], 2);
    assert_eq!(updated["config"]["slots"]["external_tools"], 5);
    assert_eq!(updated["config"]["external_tools"], json!(["git"]));
    let policy = &updated["config"]["policy"];
    assert_eq!(policy["allow_shell_launch"], true);
    assert_eq!(policy["allow_subagents"], true);
    assert_eq!(policy["allow_inline_shell"], false);
    assert_eq!(policy["allow_auto_split"], false);
    assert_eq!(policy["allow_workspace_read"], true);
    assert_eq!(server.ok("GET", persona, None)["config"]["policy"], *policy);
    let profile: toml::Value = toml::from_str(
        &fs::read_to_string(server.data.join("profiles/ember/profile.toml")).unwrap(),
    )
    .unwrap();
    assert_eq!(
        profile["policy"]["allow_shell_launch"].as_bool(),
        Some(true)
    );
    assert_eq!(profile["policy"]["allow_subagents"].as_bool(), Some(true));
    let preview = server.ok("GET", "/api/personas/ember/composed", None);
    let preview = preview["text"].as_str().unwrap();
    assert!(preview.contains("インラインシェルは原則禁止です"));
    assert!(preview.contains("サブエージェントは許可されています"));
    assert!(preview.contains("(`gyumu shell start`)は許可されています"));
    assert_eq!(
        server.ok("GET", "/api/personas/ember/memory", None)["text"],
        "Verified details."
    );
    assert_eq!(
        server.ok("GET", "/api/personas/ember/soul", None)["text"],
        "Review the change."
    );
    assert_eq!(
        server
            .call(
                "PUT",
                persona,
                Some(json!({
                    "config": {"provider": "missing"}, "common": "This edit must fail."
                }))
            )
            .0,
        400
    );
    let common = "共有ルール";
    server.ok(
        "PUT",
        "/api/personas/ember/common",
        Some(json!({"text": common})),
    );
    assert_eq!(
        server.ok("GET", "/api/profiles/ember/common", None)["text"],
        common
    );
    assert_eq!(
        server
            .call(
                "PUT",
                "/api/personas/ember/common",
                Some(json!({"text": LEASE}))
            )
            .0,
        403
    );

    let skills = "/api/personas/ember/skills";
    server.ok(
        "POST",
        skills,
        Some(json!({"id": "review", "text": "# Review"})),
    );
    assert_eq!(
        server
            .call(
                "POST",
                skills,
                Some(json!({"id": "review", "text": "Overwrite"}))
            )
            .0,
        409
    );
    assert_eq!(
        server
            .call(
                "POST",
                skills,
                Some(json!({"id": "../escape", "text": "invalid"}))
            )
            .0,
        400
    );
    server.ok(
        "PUT",
        "/api/personas/ember/skills/review",
        Some(json!({"text": "Updated review"})),
    );
    fs::write(
        server.data.join("profiles/ember/skills/review/example.md"),
        "example",
    )
    .unwrap();
    let listed = server.ok("GET", collection, None);
    let summary = listed
        .as_array()
        .unwrap()
        .iter()
        .find(|entry| entry["id"] == "ember")
        .unwrap();
    assert_eq!(summary["avatar"], "volt-owl");
    assert_eq!(summary["common_chars"], common.chars().count());
    assert_eq!(summary["skills"], json!(["review"]));
    assert_eq!(summary["active_bodies"], 0);

    let duplicate = "/api/personas/ember/duplicate";
    let copied = server.ok(
        "POST",
        duplicate,
        Some(json!({"new_id": "copied", "name": "Copy"})),
    );
    assert_eq!(copied["config"]["name"], "Copy");
    assert_eq!(copied["common"], common);
    assert_eq!(copied["soul"], updated["soul"]);
    assert_eq!(copied["memory"], updated["memory"]);
    assert_eq!(
        copied["skills"],
        json!([{"id": "review", "text": "Updated review"}])
    );
    assert_eq!(
        fs::read_to_string(server.data.join("profiles/copied/skills/review/example.md")).unwrap(),
        "example"
    );
    assert_eq!(
        server
            .call("POST", duplicate, Some(json!({"new_id": "copied"})))
            .0,
        409
    );
    server.ok("DELETE", "/api/personas/ember/skills/review", None);
    assert_eq!(server.ok("GET", skills, None), json!([]));
    assert_eq!(
        server
            .call(
                "PUT",
                "/api/personas/ember/skills/review",
                Some(json!({"text": "missing"}))
            )
            .0,
        404
    );

    let (status, _) = server.exchange(
        "DELETE",
        "/api/personas/copied",
        &server.authority,
        None,
        None,
    );
    assert_eq!(status, 403);
    assert_eq!(server.call("DELETE", "/api/personas/default", None).0, 400);
    server.ok("DELETE", "/api/personas/copied", None);
    assert_eq!(server.call("GET", "/api/personas/copied", None).0, 404);
    assert!(!server.data.join("profiles/copied").exists());
    assert_eq!(server.call("GET", "/api/personas/../common", None).0, 400);
}

#[test]
fn catalog_and_bodies_work_without_tmux_and_peek_keeps_chat_history() {
    use chrono::Utc;
    use gyumu::core::config::DataPaths;
    use gyumu::core::model::{Generation, Individual, SessionKind};
    use gyumu::core::{IndividualId, ProfileId, ProviderKind, RuntimeState, WorkScopeId};
    use gyumu::store::RuntimeStore;

    let server = Server::start();
    let catalog = server.ok("GET", "/api/tools/catalog", None);
    let tools = catalog
        .as_array()
        .unwrap()
        .iter()
        .map(|tool| {
            for field in ["label", "category", "description"] {
                assert!(!tool[field].as_str().unwrap().is_empty());
            }
            tool["id"].as_str().unwrap()
        })
        .collect::<Vec<_>>();
    assert_eq!(
        tools,
        [
            "shell",
            "filesystem",
            "git",
            "web-search",
            "ttjcore",
            "github",
            "browser",
            "test-runner",
            "docker",
            "database"
        ]
    );

    let bodies = server.ok("GET", "/api/bodies", None);
    assert_eq!(bodies["bodies"], json!([]));
    assert_eq!(bodies["runtime_available"], false);
    assert!(bodies["reason"].as_str().unwrap().contains("tmux"));
    assert_eq!(server.call("POST", "/api/bodies/spawn", Some(json!({
        "persona_id": "default", "initial_prompt": "Review the patch.", "provider": "mock"
    }))).0, 503);
    assert_eq!(server.call("GET", "/api/bodies/../peek", None).0, 400);
    assert_eq!(server.call("GET", "/api/bodies/missing/peek", None).0, 404);

    let paths = DataPaths::resolve(&server.project, Some(&server.data)).unwrap();
    let store = RuntimeStore::open(&paths.runtime_db_path).unwrap();
    let id = IndividualId::parse("gym-fixture").unwrap();
    let now = Utc::now();
    store
        .insert_individual(&Individual {
            id: id.clone(),
            kind: SessionKind::Llm,
            profile_id: ProfileId::default_profile(),
            current_generation: 1,
            work_scope: WorkScopeId::generate(),
            label: None,
            workdir: server.project.to_string_lossy().into_owned(),
            created_at: now,
            updated_at: now,
        })
        .unwrap();
    store
        .insert_generation(&Generation {
            individual_id: id,
            number: 1,
            provider: ProviderKind::Mock,
            provider_session_id: None,
            work_ref: None,
            runtime_state: RuntimeState::Exited,
            context_manifest_hash: "fixture".into(),
            process_identity: None,
            created_at: now,
            updated_at: now,
        })
        .unwrap();
    let log_dir = paths.project_data_dir.join("chat");
    fs::create_dir(&log_dir).unwrap();
    let log = log_dir.join("gym-fixture.jsonl");
    let previous = json!({
        "role": "user", "message": "Earlier message", "generation": 1, "sent_at": now,
    });
    let mut secret = previous.clone();
    secret["message"] = json!(format!("lease-{}-{}", "a".repeat(32), "b".repeat(32)));
    let content = format!("{previous}\n{secret}\n");
    fs::write(&log, &content).unwrap();
    let peek = server.ok("GET", "/api/bodies/gym-fixture/peek", None);
    assert_eq!(peek["runtime_state"], "exited");
    assert_eq!(peek["chat"][0], previous);
    assert_eq!(peek["chat"][1]["message"], "[hidden credential-like value]");
    assert_eq!(
        server
            .call(
                "POST",
                "/api/bodies/gym-fixture/chat",
                Some(json!({"message": LEASE}))
            )
            .0,
        403
    );
    assert_eq!(
        server
            .call(
                "POST",
                "/api/bodies/gym-fixture/chat",
                Some(json!({"message": "New message"}))
            )
            .0,
        503
    );
    assert_eq!(fs::read_to_string(log).unwrap(), content);
}

#[cfg(target_os = "linux")]
#[test]
fn tmux_body_lifecycle_and_chat_use_the_mock_provider() {
    use std::time::Instant;

    if !Command::new("tmux")
        .arg("-V")
        .output()
        .is_ok_and(|output| output.status.success())
    {
        return;
    }
    let server = Server::start_with_tmux(true);
    server.ok(
        "POST",
        "/api/personas",
        Some(json!({
            "id": "ember", "provider": "mock", "model": "test-model"
        })),
    );
    server.ok(
        "PUT",
        "/api/personas/ember/common",
        Some(json!({"text": "Shared review rules."})),
    );
    let body = server.ok(
        "POST",
        "/api/bodies/spawn",
        Some(json!({
            "persona_id": "ember", "work_scope": "scope-review", "workdir": ".",
            "initial_prompt": "Inspect the example."
        })),
    );
    assert_eq!(body["provider"], "mock");
    assert!(body.get("lease_token").is_none());
    let id = body["id"].as_str().unwrap();
    let peek = format!("/api/bodies/{id}/peek");
    let chat = format!("/api/bodies/{id}/chat");
    assert_eq!(server.ok("GET", "/api/bodies", None)["bodies"][0]["id"], id);

    server.ok("POST", &chat, Some(json!({"message": "show-context"})));
    server.ok("POST", &chat, Some(json!({"message": "From the UI chat"})));
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let view = server.ok("GET", &peek, None);
        assert_eq!(view["chat"][1]["message"], "From the UI chat");
        let output = view["output"].as_str().unwrap();
        if output.contains("[mock-ai echo] From the UI chat") {
            assert!(output.contains("Shared review rules."));
            assert!(output.contains("Inspect the example."));
            break;
        }
        assert!(Instant::now() < deadline, "{output}");
        thread::sleep(Duration::from_millis(40));
    }

    let rebirth = server.ok("POST", &format!("/api/bodies/{id}/rebirth"), None);
    assert_eq!(rebirth["new_generation"], 2);
    assert_eq!(
        server.ok("GET", &peek, None)["chat"]
            .as_array()
            .unwrap()
            .len(),
        2
    );
    server.ok("POST", &format!("/api/bodies/{id}/stop"), None);
    assert_eq!(server.ok("GET", &peek, None)["runtime_state"], "exited");
}

#[cfg(unix)]
#[test]
fn persona_routes_refuse_profile_and_skill_symlinks() {
    use std::os::unix::fs::symlink;

    let server = Server::start();
    let outside = server.project.join("outside");
    fs::create_dir(&outside).unwrap();
    fs::write(outside.join("SKILL.md"), "outside").unwrap();
    server.ok("POST", "/api/personas", Some(json!({"id": "ember"})));
    symlink(&outside, server.data.join("profiles/linked")).unwrap();
    symlink(&outside, server.data.join("profiles/ember/skills/linked")).unwrap();

    assert_eq!(server.call("DELETE", "/api/personas/linked", None).0, 403);
    assert_eq!(
        server
            .call("DELETE", "/api/personas/ember/skills/linked", None)
            .0,
        403
    );
    assert_eq!(
        server
            .call(
                "POST",
                "/api/personas/ember/duplicate",
                Some(json!({"new_id": "copy"}))
            )
            .0,
        403
    );
    assert!(!server.data.join("profiles/copy").exists());
    assert_eq!(
        fs::read_to_string(outside.join("SKILL.md")).unwrap(),
        "outside"
    );
}

#[test]
fn serves_three_default_four_state_animated_gifs() {
    let server = Server::start();
    for preset in ["base", "universal", "manager"] {
        for state in ["idle", "ask", "running", "stop"] {
            let path = format!("/assets/icons/{preset}-{state}.gif");
            let mut stream = TcpStream::connect(&server.authority).unwrap();
            let req = format!("GET {path} HTTP/1.1\r\nHost: {}\r\n\r\n", server.authority);
            stream.write_all(req.as_bytes()).unwrap();
            let mut raw = Vec::new();
            stream.read_to_end(&mut raw).unwrap();
            let split = raw
                .windows(4)
                .position(|window| window == b"\r\n\r\n")
                .expect("HTTP response boundary");
            let headers = std::str::from_utf8(&raw[..split]).unwrap();
            let body = &raw[split + 4..];
            assert!(headers.starts_with("HTTP/1.1 200 OK"), "{path}: {headers}");
            assert!(
                headers.contains("Content-Type: image/gif"),
                "{path}: {headers}"
            );
            assert!(body.starts_with(b"GIF89a"), "{path}: not GIF89a");
        }
    }
}
