const assert = require("node:assert/strict");
const { readFileSync } = require("node:fs");
const { join } = require("node:path");
const { test } = require("node:test");
const { Script, runInNewContext } = require("node:vm");

const page = readFileSync(join(__dirname, "../src/ui/index.html"), "utf8");
const script = page.match(/<script nonce="GYUMU_NONCE">([\s\S]*?)<\/script>/)[1];
const model = script.slice(script.indexOf("const terminalColors"), script.indexOf("function terminalBuffer"));
const keys = script.slice(script.indexOf("const terminalKeys"), script.indexOf("function terminalCanWrite"));
const { TerminalScreen, terminalKey } = runInNewContext(model + keys + "\n({ TerminalScreen, terminalKey });");
const row = (terminal, y) => terminal.buffer.lines[y].cells.map(cell => cell.text).join("");
const cell = (terminal, x, y = 0) => terminal.buffer.lines[y].cells[x];

test("embedded JavaScript parses under the page's nonce", () => {
  assert.doesNotThrow(() => new Script(script, { filename: "src/ui/index.html" }));
  assert.match(page, /<style nonce="GYUMU_NONCE">/);
  assert.doesNotMatch(page, /<[a-z][^>]*\sstyle\s*=\s*["']/i);
});

test("Persona model combobox escapes discovered defaults, model IDs, labels, and manual input", () => {
  assert.doesNotMatch(script, /gpt-5\.3-codex|gpt-5\.2-codex|gemini-3-pro|gemini-3-flash/);
  assert.match(script, /request\("\/api\/providers\/models"\)/);
  const escapeSource = script.slice(script.indexOf("const escape ="), script.indexOf("let socket;"));
  const comboSource = script.slice(script.indexOf("function modelCombobox("), script.indexOf("function agentsScreen("));
  const combobox = runInNewContext(escapeSource + comboSource + "\nmodelCombobox;", {
    action: () => "",
    utilityIcon: () => "",
    providerModels: {
      codex: {
        default_model: "gpt-6.2-sol",
        models: [
          { id: "gpt-6.2-sol", label: "GPT-6.2-Sol" },
          { id: 'model"<&', label: "<img src=x>" },
          { id: "id-only" }
        ]
      },
      agy: { default_model: 'Gemini 4 Neon (High) "<&', models: [] }
    }
  });
  const defaults = combobox("codex", "");
  assert.match(defaults, /placeholder="既定モデル \(gpt-6\.2-sol\)"/);
  assert.match(defaults, /data-value="" aria-selected="true">既定モデル \(gpt-6\.2-sol\)<\/button>/);
  assert.match(defaults, /data-value="gpt-6\.2-sol" aria-selected="false">gpt-6\.2-sol · GPT-6\.2-Sol<\/button>/);
  assert.match(defaults, /data-value="id-only" aria-selected="false">id-only<\/button>/);

  const selected = combobox("codex", 'model"<&');
  assert.match(selected, /data-value="model&quot;&lt;&amp;" aria-selected="true">model&quot;&lt;&amp; · &lt;img src=x&gt;<\/button>/);
  assert.doesNotMatch(selected, /<img/);
  const manual = combobox("agy", 'custom"<&');
  assert.match(manual, /id="model" autocomplete="off" value="custom&quot;&lt;&amp;"/);
  assert.match(manual, /placeholder="既定モデル \(Gemini 4 Neon \(High\) &quot;&lt;&amp;\)"/);
  assert.match(manual, /data-value="" aria-selected="false">既定モデル \(Gemini 4 Neon \(High\) &quot;&lt;&amp;\)<\/button>/);
  assert.match(combobox("claude", ""), /placeholder="既定モデル"/);
});

const markdownSource = script.slice(script.indexOf("function markdownEscape"), script.indexOf("const workbench ="));
const { renderMarkdown, renderMermaidSvg } = runInNewContext(
  markdownSource + "\n({ renderMarkdown, renderMermaidSvg });");

test("Markdown escapes HTML and unsafe links and renders GFM blocks", () => {
  const output = renderMarkdown([
    "# Workbench", "", "<script>alert(1)</script>",
    "[bad](javascript:alert(1)) [encoded](java&#x73;cript:alert(1)) [bad](JaVaScRiPt:evil)",
    "[ok](https://example.test/index) [local](notes.md#part)", "",
    "**bold** *italic* ~~draw~~ `code`", "", "> quoted", "",
    "- [x] ready", "- [ ] pending", "", "1. first", "", "---", "",
    "| Name | State |", "| --- | :---: |", "| file | ready |", "",
    "```html", "<img src=x onerror=alert(1)>", "```"
  ].join("\n"));
  assert.match(output, /<h1>Workbench<\/h1>/);
  assert.match(output, /&lt;script&gt;alert\(1\)&lt;\/script&gt;/);
  assert.doesNotMatch(output, /<script|<img|href="javascript:|href="java&/i);
  assert.match(output, /href="https:\/\/example\.test\/index"/);
  assert.match(output, /href="notes\.md#part"/);
  assert.match(output, /<strong>bold<\/strong> <em>italic<\/em> <del>draw<\/del> <code>code<\/code>/);
  assert.match(output, /<blockquote><p>quoted<\/p><\/blockquote>/);
  assert.match(output, /<input type="checkbox" disabled checked> ready/);
  assert.match(output, /<input type="checkbox" disabled> pending/);
  assert.match(output, /<ol start="1"><li>first<\/li><\/ol>/);
  assert.match(output, /<hr>/);
  assert.match(output, /<table><thead><tr><th class="md-left">Name<\/th>/);
  assert.match(output, /<pre><code>&lt;img /);
});

test("Mermaid renders supported diagrams offline and escapes markup in labels", () => {
  const cases = [
    ["flowchart LR\nsubgraph box[Pipeline]\nA[Start] -->|yes| B(Next)\nB -- step --> C{Choose}\nC -.-> D((End))\nend\nD ==> A\nA --- C", "Pipeline", /<polygon /],
    ["sequenceDiagram\nactor User\nparticipant API as Service\nUser->>API: <img src=x>\nAPI-->>User: OK\nNote over User,API: Request complete\nAPI->User: done\nUser-->API: bye", "Request complete", /stroke-dasharray=/],
    ["stateDiagram-v2\n[*] --> Idle\nstate \"On duty\" as Active\nIdle --> Active: start\nActive --> [*]", "On duty", /<circle /],
    ['pie title Usage\n"Used" : 25\n"Free" : 75', "Free 75%", / A88,88 /],
  ];
  for (const [source, label, shape] of cases) {
    const output = renderMarkdown("```mermaid\n" + source + "\n```");
    assert.match(output, /<svg xmlns="http:\/\/www\.w3\.org\/2000\/svg" viewBox="0 0 \d+ \d+"/, source);
    assert.match(output, /<\/g><\/svg>/);
    assert.ok(output.includes(label), label);
    assert.match(output, shape);
    assert.doesNotMatch(output, /<img|<script|\sstyle\s*=|\b(?:NaN|Infinity)\b/i);
  }
  for (const direction of ["TD", "TB", "LR", "RL", "BT"]) {
    assert.match(renderMermaidSvg(`graph ${direction}; A-->B`), /<svg/, direction);
  }
  const fallback = renderMermaidSvg("gantt\n<script>alert(1)</script>");
  assert.match(fallback, /<pre><code>gantt\n&lt;script&gt;/);
});

test("workspace statuses share four sprite states and preserve legacy running", () => {
  const declarations = ["slimeStateFiles", "disconnectStatuses"].map(name =>
    script.match(new RegExp("const " + name + " = .*;"))[0]).join("\n");
  const mapping = script.slice(script.indexOf("function bodyIconState"), script.indexOf("function bodyIcon("));
  const { bodyIconState, slimeStateFiles } = runInNewContext(
    declarations + mapping + "({ bodyIconState, slimeStateFiles });");
  assert.deepEqual({ ...slimeStateFiles }, { IDLE: "idle", ASK: "ask", STOP: "stop", WORKING: "running" });
  for (const [expected, statuses] of [
    ["IDLE", ["idle", "waiting", "done", "todo"]],
    ["ASK", ["ask", "blocked"]],
    ["STOP", ["stop", "stopped", "error", "cancelled", "completed", "exited"]],
    ["WORKING", ["working", "running"]]
  ]) {
    for (const status of statuses) assert.equal(bodyIconState({ status }), expected, status);
  }
  assert.equal(bodyIconState({ status: "idle", briefings: [{ answer: null }] }), "ASK");
  assert.equal(bodyIconState({ status: "idle", briefings: [{ answer: 0 }] }), "IDLE");
  assert.equal(bodyIconState({ status: "ask", subagentRunning: true }), "WORKING");
  assert.equal(bodyIconState({ status: "idle", inlineShellRunning: true }), "WORKING");
  assert.equal(bodyIconState({ status: "error", subagentRunning: true }), "STOP");
  assert.equal(bodyIconState({ status: "blocked", disconnected: true, inlineShellRunning: true }), "STOP");
});

test("cursor addressing, relative movement, save and overwrite", () => {
  const terminal = new TerminalScreen(12, 6);
  terminal.feed("first\rNEW\n\x1b[2D!\x1b[1C?\x1b[2E\x1b[2Gx\x1b7");
  assert.equal(row(terminal, 0).trimEnd(), "NEWst");
  assert.equal(row(terminal, 1).trimEnd(), " ! ?");
  assert.equal(row(terminal, 3).trimEnd(), " x");
  terminal.feed("\x1b[1F\x1b[2B\x1b[1A\x1b[6d\x1b[4Gz\x1b8Y\x1b[s\x1b[1;6f.\x1b[uZ");
  assert.equal(row(terminal, 0).trimEnd(), "NEWst.");
  assert.equal(row(terminal, 3).trimEnd(), " xYZ");
  assert.equal(row(terminal, 5).trimEnd(), "   z");
  terminal.feed("\x1b[5;1H\tT\bX\b!");
  assert.equal(row(terminal, 4).trimEnd(), "        !");
});

test("erase display and line, edit characters and scroll only within margins", () => {
  const terminal = new TerminalScreen(8, 5);
  terminal.feed("abcdefgh\x1b[1;3H\x1b[2@\x1b[P\x1b[2X");
  assert.equal(row(terminal, 0), "ab  def ");
  terminal.feed("\x1b[1K\x1b[1;5H\x1b[K");
  assert.equal(row(terminal, 0), "        ");
  terminal.feed("\x1b[1;1Htop\x1b[2;1Htwo\x1b[3;1Hthree\x1b[4;1Hfour\x1b[5;1Hbottom");
  terminal.feed("\x1b[2;4r\x1b[3;1H\x1b[L");
  assert.equal(row(terminal, 2).trim(), "");
  assert.equal(row(terminal, 3).trim(), "three");
  terminal.feed("\x1b[M\x1b[S\x1b[T");
  assert.equal(row(terminal, 0).trim(), "top");
  assert.equal(row(terminal, 4).trim(), "bottom");
  assert.equal(row(terminal, 2).trim(), "three");
  terminal.feed("\x1b[3;3H\x1b[1J");
  assert.equal(row(terminal, 0).trim(), "");
  assert.equal(row(terminal, 2).trim(), "ee");
  assert.equal(row(terminal, 4).trim(), "bottom");
  terminal.feed("\x1b[J");
  assert.equal(row(terminal, 4).trim(), "");
  terminal.feed("test\x1b[2J");
  assert.equal(row(terminal, 2).trim(), "");
});

test("SGR stores attributes per cell and decodes palette and truecolor forms", () => {
  const terminal = new TerminalScreen();
  terminal.feed("\x1b[1;2;3;4;7;91;104mA\x1b[22;23;24;27;38;5;196;48;2;1;2;3mB");
  terminal.feed("\x1b[38:2::44:55:66;48;5;240mC\x1b[39;49mD\x1b[0mE");
  const plain = value => ({ ...value });
  assert.deepEqual(plain(cell(terminal, 0).style), {
    bold: true, dim: true, italic: true, underline: true, inverse: true,
    fg: "#ffa1ac", bg: "#a6c9ff"
  });
  assert.deepEqual(plain(cell(terminal, 1).style), { fg: "rgb(255,0,0)", bg: "rgb(1,2,3)" });
  assert.deepEqual(plain(cell(terminal, 2).style), { fg: "rgb(44,55,66)", bg: "rgb(88,88,88)" });
  assert.deepEqual(plain(cell(terminal, 3).style), {});
  assert.deepEqual(plain(cell(terminal, 4).style), {});
});

test("alternate screens, origin, delayed wrap and cursor visibility", () => {
  const terminal = new TerminalScreen(6, 4);
  terminal.feed("main\x1b[?1049hALT\x1b[?25l");
  assert.equal(row(terminal, 0).trimEnd(), "ALT");
  assert.equal(terminal.cursorVisible, false);
  terminal.feed("\x1b[?1049l\x1b[?25h!");
  assert.equal(row(terminal, 0).trimEnd(), "main!");
  assert.equal(terminal.cursorVisible, true);
  terminal.feed("\x1b[?47hforty\x1b[?47l\x1b[?47h");
  assert.equal(row(terminal, 0).trimEnd(), "forty");
  terminal.feed("\x1b[?1047l\x1b[?1047h");
  assert.equal(row(terminal, 0).trim(), "");
  terminal.feed("\x1b[2;3r\x1b[?6h\x1b[2;6HX");
  assert.equal(cell(terminal, 5, 2).text, "X");
  assert.equal(terminal.buffer.wrap, true);
  terminal.feed("Y");
  assert.equal(row(terminal, 1), "     X");
  assert.equal(row(terminal, 2), "Y     ");
  assert.equal(terminal.history.length, 0);
});

test("full-width Japanese, combining characters and split surrogate pairs", () => {
  const terminal = new TerminalScreen(8, 3);
  terminal.feed("A日本" + "\ud83d");
  terminal.feed("\ude00e\u0301");
  assert.equal(row(terminal, 0), "A日本😀é");
  assert.deepEqual(Array.from(terminal.buffer.lines[0].cells, value => value.width), [1, 2, 0, 2, 0, 2, 0, 1]);
  terminal.feed("Z\x1b[1;3H!");
  assert.equal(row(terminal, 0), "A !本😀é");
  assert.equal(row(terminal, 1), "Z       ");
  terminal.resize(4, 3);
  assert.equal(row(terminal, 0), "A ! ");
  terminal.resize(10, 5);
  assert.equal(terminal.buffer.lines.length, 5);
  assert.equal(terminal.buffer.lines[0].cells.length, 10);
});

test("scrollback is bounded and ED 3 clears it without touching the screen", () => {
  const terminal = new TerminalScreen(8, 2);
  for (let index = 0; index < 1010; index++) terminal.feed(index + "\r\n");
  assert.equal(terminal.history.length, 1000);
  assert.equal(terminal.history[0].cells.map(cell => cell.text).join("").trim(), "9");
  terminal.feed("\x1b[3J");
  assert.equal(terminal.history.length, 0);
  assert.equal(row(terminal, 0).trim(), "1009");
});

test("OSC and DCS are consumed across arbitrary chunks and device reports match the cursor", () => {
  const data = "あ\x1b]0;window title\x1b\\\x1bPqdelimit\x1b\\\x1b[>0m\x1b(Bい\x1b[6n";
  for (let split = 0; split <= data.length; split++) {
    const replies = [];
    const terminal = new TerminalScreen(12, 2, reply => replies.push(reply));
    terminal.feed(data.slice(0, split));
    terminal.feed(data.slice(split));
    assert.equal(terminal.title, "window title");
    assert.equal(row(terminal, 0).trimEnd(), "あい");
    assert.deepEqual(replies, ["\x1b[1;5R"]);
  }
});

test("DEC line drawing can be selected and restored without consuming text", () => {
  const terminal = new TerminalScreen(12, 2);
  terminal.feed("\x1b(0lqk\x1b7\x1b(Bq\x1b8m\x1b)0\x0ex\x0fq");
  assert.equal(row(terminal, 0).trimEnd(), "┌─┐└│─");
});

test("direct keys encode VT input and respect application cursor and modifiers", () => {
  const terminal = new TerminalScreen();
  const key = (key, modifiers = {}) => terminalKey({
    key, shiftKey: false, altKey: false, ctrlKey: false, getModifierState: () => false, ...modifiers
  }, terminal);
  assert.equal(key("Enter"), "\r");
  assert.equal(key("Backspace"), "\x7f");
  assert.equal(key("Escape"), "\x1b");
  assert.equal(key("F2"), "\x1bOQ");
  assert.equal(key("PageDown"), "\x1b[6~");
  assert.equal(key("ArrowUp"), "\x1b[A");
  assert.equal(key("Home"), "\x1b[H");
  assert.equal(key("End", { shiftKey: true }), "\x1b[1;2F");
  assert.equal(key("c", { ctrlKey: true }), "\x03");
  assert.equal(key("d", { ctrlKey: true }), "\x04");
  assert.equal(key("界"), "界");
  assert.equal(key("Enter", { isComposing: true }), undefined);
  assert.equal(key("Enter", { keyCode: 229 }), undefined);
  terminal.feed("\x1b[?1h");
  assert.equal(key("ArrowUp"), "\x1bOA");
});

test("terminal IME previews composition and sends confirmed text once", () => {
  const handlers = new Map();
  const packets = [];
  const composingInputs = new WeakSet();
  const terminal = { scrollHeight: 100, scrollTop: 0 };
  const preedit = { hidden: true, textContent: "" };
  const input = { matches: () => true, closest: () => terminal, nextElementSibling: preedit, value: "" };
  const composition = script.slice(
    script.indexOf('document.addEventListener("compositionstart"'),
    script.indexOf('modalForm.addEventListener("submit"')
  );
  runInNewContext(composition, {
    document: { addEventListener: (type, handler) => handlers.set(type, handler) },
    composingInputs,
    sendTerminalInput: (_, data) => packets.push(data)
  });
  const dispatch = (type, fields = {}) => handlers.get(type)({ target: input, ...fields });

  dispatch("compositionstart");
  dispatch("compositionupdate", { data: "にほん" });
  assert.equal(composingInputs.has(input), true);
  assert.equal(preedit.hidden, false);
  assert.equal(preedit.textContent, "にほん");
  input.value = "にほん";
  dispatch("input", { isComposing: true });
  assert.deepEqual(packets, []);

  dispatch("compositionend", { data: "日本" });
  input.value = "日本";
  dispatch("input", { inputType: "insertCompositionText" });
  assert.equal(composingInputs.has(input), false);
  assert.equal(preedit.hidden, true);
  assert.equal(input.value, "");
  assert.deepEqual(packets, ["日本"]);

  dispatch("compositionstart");
  dispatch("compositionend", { data: "" });
  assert.deepEqual(packets, ["日本"]);
});

const chatKeys = script.slice(script.indexOf("function chatEnterSubmits"), script.indexOf("const macChatKeyboard"));
const { chatEnterSubmits, nextChatEnterMode } = runInNewContext(
  chatKeys + "\n({ chatEnterSubmits, nextChatEnterMode });"
);
const enter = (mode, modifiers = {}, mac = false) =>
  chatEnterSubmits({ key: "Enter", ...modifiers }, mode, mac);

test("the chat Enter toggle switches in both directions", () => {
  assert.equal(nextChatEnterMode("enter-send"), "ctrl-enter-send");
  assert.equal(nextChatEnterMode("ctrl-enter-send"), "enter-send");
});

test("enter-send submits with Enter and leaves Shift+Enter for a newline", () => {
  assert.equal(enter("enter-send"), true);
  assert.equal(enter("enter-send", { shiftKey: true }), false);
  assert.equal(enter("enter-send", { ctrlKey: true }), false);
  assert.equal(enter("enter-send", { metaKey: true }, true), false);
});

test("ctrl-enter-send leaves Enter for a newline and accepts Command on macOS", () => {
  assert.equal(enter("ctrl-enter-send"), false);
  assert.equal(enter("ctrl-enter-send", { shiftKey: true }), false);
  assert.equal(enter("ctrl-enter-send", { ctrlKey: true }), true);
  assert.equal(enter("ctrl-enter-send", { ctrlKey: true }, true), true);
  assert.equal(enter("ctrl-enter-send", { metaKey: true }), false);
  assert.equal(enter("ctrl-enter-send", { metaKey: true }, true), true);
  assert.equal(enter("ctrl-enter-send", { ctrlKey: true, shiftKey: true }), false);
});

test("neither chat mode submits during IME composition or on another key", () => {
  for (const modifiers of [{ isComposing: true }, { keyCode: 229 }]) {
    assert.equal(enter("enter-send", modifiers), false);
    assert.equal(enter("ctrl-enter-send", { ...modifiers, ctrlKey: true }), false);
    assert.equal(enter("ctrl-enter-send", { ...modifiers, metaKey: true }, true), false);
  }
  assert.equal(enter("enter-send", { key: "a" }), false);
});


test("shell picker renders the host default, escaped options, and the effective tmux hint", () => {
  const escape = script.slice(script.indexOf("const escape ="), script.indexOf("\nlet socket;"));
  const settings = script.slice(script.indexOf("function shellHint("), script.indexOf("function formText("));
  const shellCatalog = {
    default: "sh",
    shells: [
      { id: "sh", label: "POSIX <sh>", persistent_tmux: true },
      { id: "cmd", label: "Command Prompt", persistent_tmux: false }
    ]
  };
  const { shellField, shellHint } = runInNewContext(
    escape + "\n" + settings + "\n({ shellField, shellHint });", { shellCatalog });
  assert.match(shellField(), /name="shell"/);
  assert.match(shellField(), /<option value="">既定のシェル<\/option>/);
  assert.match(shellField(), /POSIX &lt;sh&gt;/);
  assert.match(shellField(), /tmux でセッションを継続/);
  assert.match(shellField("cmd"), /value="cmd" selected/);
  assert.match(shellField("cmd"), /data-shell-hint hidden/);
  assert.equal(shellHint("", "cmd"), "");
  assert.equal(shellHint("sh", "cmd"), "tmux でセッションを継続");
  assert.match(shellField("fish"), /fish（利用不可）/);
});

test("desktop close dialog offers keep, stop and cancel in LUMEN controls", async () => {
  const dialog = page.match(/<dialog id="desktop-close-dialog"[\s\S]*?<\/dialog>/)[0];
  for (const label of [
    "GYUMU-UI を閉じる",
    "バックグラウンドのセッションも閉じますか？",
    "バックグラウンドで継続して閉じる",
    "バックグラウンドもすべて終了して閉じる",
    "キャンセル"
  ]) assert.ok(dialog.includes(label), label);
  assert.equal((dialog.match(/<button type="button"/g) ?? []).length, 3);
  assert.match(dialog, /id="desktop-close-cancel" autofocus/);
  assert.match(script, /desktop \? requestClose\(\) : setWorkspace\(false, true\)/);

  const closeDialog = { open: false, showModal() { this.open = true; } };
  const closeCount = {};
  const closeError = {};
  const closeButtons = [{}, {}, {}];
  const choices = [];
  const desktop = { close: async stop => choices.push(stop) };
  const request = async () => ({
    running_targets: ["body-test"],
    teams: [{ bodies: [{ id: "body-test" }], machines: [{ id: "machine-stopped" }] }]
  });
  const methods = script.slice(script.indexOf("async function requestClose("), script.indexOf("\nif (desktop) {", script.indexOf("async function requestClose(")));
  const { requestClose, confirmDesktopClose } = runInNewContext(
    "let closingDesktop = false;\n" + methods + "\n({ requestClose, confirmDesktopClose });",
    { closeDialog, closeCount, closeError, closeButtons, desktop, request, dismissTooltip() {} });
  await requestClose();
  assert.equal(closeDialog.open, true);
  assert.equal(closeCount.hidden, false);
  assert.match(closeCount.textContent, /ボディ 1 件 ・ 機械 0 件/);
  await confirmDesktopClose(false);
  await confirmDesktopClose(true);
  assert.deepEqual(choices, [false, true]);
  assert.ok(closeButtons.every(button => !button.disabled));
});
