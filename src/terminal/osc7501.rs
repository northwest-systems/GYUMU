use std::collections::BTreeSet;
use std::fs::OpenOptions;
use std::io::{self, Read, Write};
use std::path::Path;
use std::process::Command;

use crate::core::error::Result;

const MAX_OSC_LEN: usize = 65536;
const SUPPORTED_OSC_CODES: &[&[u8]] = &[b"7501", b"7577"];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum State {
    Normal,
    /// Saw ESC (`\x1b`), checking next byte (`]` for OSC, `P` for DCS passthrough).
    Esc,
    /// Inside a DCS passthrough (`\x1bP...\x1b\\`), skip so already-wrapped OSC is not duplicated.
    InDcs,
    InDcsEsc,
    /// Reading numeric OSC code between `\x1b]` and `;`.
    ReadingCode,
    /// Collecting supported OSC (7501 / 7577) payload until BEL (`\x07`) or ST (`\x1b\\`).
    InOsc,
    /// Saw ESC inside OSC payload; expecting `\` for ST.
    InOscEsc,
}

/// Streaming deterministic extractor for raw OSC 7501 and OSC 7577 sequences
/// (`\x1b]7501;...\x1b\\`, `\x1b]7577;...\x1b\\`, or BEL `\x07` terminated).
/// Handles arbitrary chunk boundaries and ignores sequences already wrapped inside DCS (`\x1bP...\x1b\\`).
#[derive(Debug)]
pub struct OscBypassExtractor {
    state: State,
    code_buf: Vec<u8>,
    buf: Vec<u8>,
}

/// Backwards-compatible alias.
pub type Osc7501Extractor = OscBypassExtractor;

impl Default for OscBypassExtractor {
    fn default() -> Self {
        Self::new()
    }
}

impl OscBypassExtractor {
    pub fn new() -> Self {
        Self {
            state: State::Normal,
            code_buf: Vec::with_capacity(8),
            buf: Vec::new(),
        }
    }

    pub fn feed(&mut self, chunk: &[u8]) -> Vec<Vec<u8>> {
        let mut found = Vec::new();
        for &b in chunk {
            match self.state {
                State::Normal => {
                    if b == 0x1b {
                        self.state = State::Esc;
                    }
                }
                State::Esc => match b {
                    b']' => {
                        self.code_buf.clear();
                        self.state = State::ReadingCode;
                    }
                    b'P' => {
                        self.state = State::InDcs;
                    }
                    0x1b => {
                        self.state = State::Esc;
                    }
                    _ => {
                        self.state = State::Normal;
                    }
                },
                State::InDcs => {
                    if b == 0x1b {
                        self.state = State::InDcsEsc;
                    }
                }
                State::InDcsEsc => {
                    if b == b'\\' {
                        self.state = State::Normal;
                    } else if b == 0x1b {
                        self.state = State::InDcsEsc;
                    } else {
                        self.state = State::InDcs;
                    }
                }
                State::ReadingCode => {
                    if b.is_ascii_digit() && self.code_buf.len() < 8 {
                        self.code_buf.push(b);
                    } else if b == b';'
                        && SUPPORTED_OSC_CODES
                            .iter()
                            .any(|code| *code == self.code_buf.as_slice())
                    {
                        self.buf.clear();
                        self.buf.extend_from_slice(b"\x1b]");
                        self.buf.extend_from_slice(&self.code_buf);
                        self.buf.push(b';');
                        self.state = State::InOsc;
                    } else if b == 0x1b {
                        self.code_buf.clear();
                        self.state = State::Esc;
                    } else {
                        self.code_buf.clear();
                        self.state = State::Normal;
                    }
                }
                State::InOsc => {
                    if b == 0x07 {
                        // BEL terminator
                        self.buf.push(b);
                        found.push(std::mem::take(&mut self.buf));
                        self.state = State::Normal;
                    } else if b == 0x1b {
                        self.state = State::InOscEsc;
                    } else if self.buf.len() < MAX_OSC_LEN {
                        self.buf.push(b);
                    } else {
                        // Safety cap exceeded; abort malformed sequence.
                        self.buf.clear();
                        self.state = State::Normal;
                    }
                }
                State::InOscEsc => {
                    if b == b'\\' {
                        // ST terminator (`\x1b\\`)
                        self.buf.push(0x1b);
                        self.buf.push(b'\\');
                        found.push(std::mem::take(&mut self.buf));
                        self.state = State::Normal;
                    } else if b == b']' {
                        // Aborted previous OSC, new OSC started.
                        self.buf.clear();
                        self.code_buf.clear();
                        self.state = State::ReadingCode;
                    } else {
                        self.buf.clear();
                        self.state = State::Normal;
                    }
                }
            }
        }
        found
    }
}

/// Wrap a raw escape sequence in tmux DCS passthrough (`\x1bPtmux;...\x1b\\`), doubling every ESC byte.
pub fn wrap_tmux_passthrough(raw: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(raw.len() + 16);
    out.extend_from_slice(b"\x1bPtmux;");
    for &b in raw {
        if b == 0x1b {
            out.push(0x1b);
        }
        out.push(b);
    }
    out.extend_from_slice(b"\x1b\\");
    out
}

/// Discover attached outer client TTYs for the target tmux session (falling back to all clients on the socket).
fn discover_client_ttys(socket: &str, session: &str, exact: bool) -> Vec<String> {
    let mut ttys = BTreeSet::new();
    for args in [
        vec![
            "-L",
            socket,
            "list-clients",
            "-t",
            session,
            "-F",
            "#{client_tty}",
        ],
        vec!["-L", socket, "list-clients", "-F", "#{client_tty}"],
    ] {
        let mut command = Command::new(if cfg!(windows) { "wsl.exe" } else { "tmux" });
        if cfg!(windows) {
            command.args(["--", "tmux"]);
        }
        if let Ok(out) = command.args(&args).output() {
            if out.status.success() {
                for line in String::from_utf8_lossy(&out.stdout).lines() {
                    let trimmed = line.trim();
                    if !trimmed.is_empty() {
                        ttys.insert(trimmed.to_string());
                    }
                }
            }
        }
        if exact || !ttys.is_empty() {
            break;
        }
    }
    ttys.into_iter().collect()
}

/// Run the lightweight per-pane OSC 7501 / OSC 7577 bypass relay (attached via `tmux pipe-pane -O`).
/// Exits automatically on stdin EOF when the pane closes.
pub fn run_relay(
    socket: &str,
    session: &str,
    wrap_dcs: bool,
    sink_override: Option<&Path>,
    reply_pane: Option<&str>,
) -> Result<()> {
    let mut stdin = io::stdin().lock();
    let mut extractor = OscBypassExtractor::new();
    let mut chunk = [0u8; 4096];

    loop {
        let n = stdin.read(&mut chunk)?;
        if n == 0 {
            break;
        }
        let seqs = extractor.feed(&chunk[..n]);
        if seqs.is_empty() {
            continue;
        }

        for seq in seqs {
            if let Some(pane) = reply_pane
                && let Ok(sequence) = std::str::from_utf8(&seq)
                && let Some(reply) = crate::ui::osc7501_capabilities(sequence)
            {
                let program = Path::new(if cfg!(windows) { "wsl.exe" } else { "tmux" });
                let _ = crate::ui::send_osc_reply(program, socket, pane, reply.as_bytes());
                continue;
            }
            let payload = if wrap_dcs {
                wrap_tmux_passthrough(&seq)
            } else {
                seq
            };

            if let Some(sink_path) = sink_override {
                if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(sink_path) {
                    let _ = f.write_all(&payload);
                    let _ = f.flush();
                }
            }

            for tty in discover_client_ttys(socket, session, reply_pane.is_some()) {
                if cfg!(windows) && reply_pane.is_some() {
                    let quoted = crate::terminal::tmux::shell_quote(&tty);
                    let bytes: String =
                        payload.iter().map(|byte| format!("\\{byte:03o}")).collect();
                    let _ = Command::new("wsl.exe")
                        .args([
                            "--",
                            "sh",
                            "-c",
                            &format!("printf '%b' '{bytes}' > {quoted}"),
                        ])
                        .output();
                } else if let Ok(mut f) = OpenOptions::new().write(true).open(&tty) {
                    let _ = f.write_all(&payload);
                    let _ = f.flush();
                }
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_osc7501_and_osc7577_st_and_bel_across_chunks_and_skips_dcs_wrapped() {
        let mut ex = OscBypassExtractor::new();
        let raw_7501_st = b"\x1b]7501;state=working:app=ttjcore:title=YQ==:msg=Yg==\x1b\\";
        let raw_7577_st = b"\x1b]7577;event=status:payload=dGVzdA==\x1b\\";
        let raw_7577_bel = b"\x1b]7577;event=done\x07";
        let raw_7501_bel = b"\x1b]7501;state=done:app=ttjcore:title=YQ==:msg=Yw==\x07";
        let already_dcs_7501 = wrap_tmux_passthrough(raw_7501_st);
        let already_dcs_7577 = wrap_tmux_passthrough(raw_7577_st);

        let mut stream = Vec::new();
        stream.extend_from_slice(b"normal log line\r\n");
        stream.extend_from_slice(raw_7501_st);
        stream.extend_from_slice(b"\x1b]0;window title ignored\x07");
        stream.extend_from_slice(raw_7577_st);
        stream.extend_from_slice(&already_dcs_7501);
        stream.extend_from_slice(&already_dcs_7577);
        stream.extend_from_slice(raw_7577_bel);
        stream.extend_from_slice(raw_7501_bel);

        // Feed 3 bytes at a time to stress-test chunk boundary handling.
        let mut out = Vec::new();
        for c in stream.chunks(3) {
            out.extend(ex.feed(c));
        }
        assert_eq!(out.len(), 4);
        assert_eq!(out[0], raw_7501_st);
        assert_eq!(out[1], raw_7577_st);
        assert_eq!(out[2], raw_7577_bel);
        assert_eq!(out[3], raw_7501_bel);
    }

    #[test]
    fn extracts_osc7501_capability_queries() {
        for query in [b"\x1b]7501;?\x07".as_slice(), b"\x1b]7501;?\x1b\\"] {
            let mut extractor = OscBypassExtractor::new();
            assert!(extractor.feed(&query[..query.len() - 1]).is_empty());
            assert_eq!(extractor.feed(&query[query.len() - 1..]), [query]);
        }
    }

    #[test]
    fn wraps_tmux_dcs_passthrough_correctly() {
        let raw = b"\x1b]7577;state=idle\x1b\\";
        let wrapped = wrap_tmux_passthrough(raw);
        assert_eq!(
            wrapped,
            b"\x1bPtmux;\x1b\x1b]7577;state=idle\x1b\x1b\\\x1b\\"
        );
    }
}
