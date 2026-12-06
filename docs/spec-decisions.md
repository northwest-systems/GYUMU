# GYUMU 確定設計方針

本書は、元の設計仕様（TTJ 1.2.0 / TTJCore v0.2.2 適用版）に対して確定した **提案 1〜10** および **追加コア要件（独立 Shell セッション・セッション間会話・チケットレベルの分岐/収束）** をまとめた差分仕様である。

## 1. 確定した追加コア要件
1. **独立 Shell セッション（LLM と同格）**:
   - `SessionKind::Llm` と `SessionKind::Shell` を同格で管理する。
   - AI は複数の独立 Shell セッションを生成し、長時間コマンド（ビルド・テスト・監視）をバックグラウンド実行できる（純正 CLI ツールタイムアウトを回避）。
   - AI・ユーザー双方から `peek` / `send` / `wait` / `attach` / `stop` が可能。
2. **セッション間アクセス・会話（bot 同士の会話モデル）**:
   - **併用方式**: SQLite 上の構造化メッセージ箱（`gyumu msg send / list / read`）＋ 状態/画面観測（`gyumu ps --json` / `gyumu inspect <id> --json` / `gyumu peek <id>`）＋ 明示的な入力/プロンプト投入（`gyumu send <id> ...`）。
3. **チケットレベルの分岐・収束と細かい clear**:
   - 親子関係（`parent_id` / `child_ids` / `split_depth`）や親終了に伴う子終了は持たない（原則 8 維持）。
   - `work_scope` でセッションを束ね、`gyumu slots context collect --scope <scope>` で複数セッションの成果・メッセージ・申し送りを集約する。
   - `gyumu slots context discard` と `gyumu clear` は軽量な世代交代として実行し、作業コンテキストと申し送りを新世代へ引き継ぐ。

## 2. 採用済み提案（1〜10）とコンテキスト注入方針
- **コンテキスト注入・記憶統合（案 D 統一方式・Provider 特別扱いなし）**:
  - **リポジトリ規約層（`AGENTS.md` / `CLAUDE.md` / `GEMINI.md`）**: 全 Provider 共通で純正 CLI 標準の読み込みに委ねる（GYUMU によるブロックや自動上書きは行わない）。
  - **GYUMU 動的コンテキスト層**: `ContextManager` が `soul`、承認済み `memory`、作業 `context` を `SlotBundle` として供給する。`ContextBuilder` は `generations/<n>/context.md` と `manifest.json` を生成する。本文は Codex の `-c developer_instructions=...`、Claude Code の `--append-system-prompt ...`、agy の `--prompt-interactive ...` でセッションに直接注入する。
- **OSC 7501 / 7577 バイパス**: `tmux` 専用ソケットで `allow-passthrough all` を有効化し、`pipe-pane -O` 経由のリレー（`_osc7501-relay`）で OSC 7501 / 7577（ST/BEL 両終端）を外側クライアント TTY へ透過転送する。
- **対話 CLI と OSC 7577 による明示的なチャット返信** — プロバイダーの利用規約に沿った起動経路と純正 CLI のセッションを維持するため、`tmux` や PTY で対話モードを使い、`-p` や `exec` のワンショット起動で包まない。ボディのチャットはユーザーの送信内容、提案への選択回答、LLM が OSC 7577 で明示的に送った返信だけを表示する。通常の端末出力（`pty.out`）は CLI に表示し、OSC 7577 が出力されなければチャットに返信は追加しない。ブラウザーの PTY は返信を保存した後、WebSocket の `chat.reply` で通知する。
- **提案 1**: TTJ 1.2.0 / TTJCore v0.2.2 準拠（TTJ 側 Session 非保持、同一 `worker_id` + `Task.handoffs` 継続）。
- **提案 2**: `gyumu rebirth` の 2 段階非同期ハンドオフ（`setsid` ワンショット移行プロセスによる親プロセス巻き込み死回避）。
- **提案 3**: リポジトリ共有ファイル（`AGENTS.md` / `CLAUDE.md` / `GEMINI.md`）非汚染。個体ごとの `context.md` を各 CLI のセッション限定公式オプションで注入。
- **提案 4**: `gyumu slots context set --file work.json` で指定個体の作業コンテキストを設定する。
- **提案 5**: `provider_session_id` の後付け紐付け（bind）許容、コンテキスト使用率自動発火は公式実測値対応 Provider 限定。
- **提案 6**: 世代限定リース トークン（`GYUMU_LEASE_TOKEN`）＋ Linux `/proc/<pid>/stat` 祖先確認。Shell 端末へは非付与。
- **提案 7**: tmux 専用ソケット分離（`tmux -L gyumu-<project-id>`）、`-r`（`read-only,ignore-size`）、AI ウィンドウ `remain-on-exit on`、`gyumu detach [id]` 定義。
- **提案 8**: WSL 実行時に `/mnt/<drive>/` の Windows バイナリを検出した場合は `doctor` で警告・クロス OS 混在ガード。
- **提案 9**: PID 再利用対策 `ProcessIdentity { pid, start_time_ticks, tmux_pane_id }`。
- **提案 10**: Profile 記憶インデックスはユーザー領域側 DB へ分離（プロジェクト DB と独立）、決定論的な秘密情報/矛盾/権限変更ガード。

## 3. ContextManager とバックエンド

- Core と CLI は `ContextManager` を介して取得・設定・紐付け・申し送り・収束・完了・ブロックを行う。参照は `gyumu start --context-ref <ref>` または `gyumu slots context bind <id> --ref <ref>` で受け付ける。
- `[context_manager]` の既定は `backend = "ttjcore"`。`gyumu init --context-backend local` は SQLite 単体で利用できるプロジェクトを作成する。旧設定と既存の参照・保留キューも読み込む。
- `src/context_manager/ttjcore.rs` が TTJCore への IPC、公式リリースからの自動導入、初回起動、自動起動設定を担う。既存参照は `ticket.snapshot` で読み取り、世代交代は `Task.handoffs` に申し送り、分岐は `task.create_one_shot` で作成する。スロットで指定した作業の説明や制約は GYUMU のプロジェクトデータとして保持し、外部の作業状態と申し送りはバックエンドから取得する。
- 接続障害時の申し送りと状態更新は固定の operation ID で保留する。復旧後の `gyumu slots sync` は未送信なら最新 revision を取得し、応答を取得できなかった送信は同じパラメータで再送する。通常の読み書き・同期は自動でサービスを再起動しない。
