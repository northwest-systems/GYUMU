# GYUMU（ぎゅむ）

純正 AI エージェント（Codex / Claude Code / Antigravity CLI）が自身のコンテキスト・作業・独立セッション（LLM / Shell）・世代交代（細かい `clear`）・分岐／収束・セッション間連携を決定論的に自己管理するための Rust ランタイムです。

- GYUMU 自身は推論モデル・独自 LLM API クライアントを持ちません。
- SOUL・検証済み記憶・作業コンテキストを `gyumu slots` で管理します。既定のバックエンドは `ttjcore` です。オフラインで単体利用する場合は `local` を選べます。
- 個体間の親子関係（`parent_id` / `child_ids` / `split_depth`）を管理せず、`work_scope` による緩やかな束ねと収束を行います。

## クイックスタート（Linux / WSL2）

```bash
# ビルド・インストール（WSL2 では ext4 側 target-dir 指定を推奨）
CARGO_TARGET_DIR=~/.cache/gyumu-target cargo install --path . --locked

# 環境確認・初期化
gyumu doctor
gyumu init
gyumu slots doctor

# オフラインで使う新規プロジェクトは初期化時に local を選択
# gyumu init --context-backend local

# プロファイルの既定プロバイダーを使って起動（Attach / Detach）
gyumu start --profile default
gyumu start --detach --profile abc --context "あいうえお"
# 標準入力からコンテキストを直接流し込むことも可能
# echo "初期コンテキスト" | gyumu start --detach --profile abc --context -
# 必要時のみプロバイダーを上書き（codex / claude / agy / mock）
gyumu start --provider mock --detach
# 既存の作業参照を持つ個体を起動
# gyumu start --context-ref <ref> --detach

# セッション一覧・確認・接続・切断・切り替え
gyumu ps
gyumu peek gym-001 --lines 80
gyumu attach gym-001
gyumu attach gym-001 --shell
gyumu attach gym-001 --read-only
gyumu detach gym-001
gyumu switch gym-002

# 独立 Shell セッション（ツールタイムアウト回避・長時間監視）
gyumu shell start --label build --cmd "cargo test" --json
gyumu shell wait sh-001 --timeout 30 --json
gyumu shell peek sh-001 --lines 80
gyumu shell send sh-001 "echo status"

# セッション間会話（bot 同士の状況確認・連絡）
gyumu msg send --to gym-002 --kind status --body "仕様確定" --deliver
gyumu msg list --unread --mark-read

# 細かいコンテキスト clear（世代交代）・分岐・収束
gyumu slots context discard --id gym-001 --reason "調査完了、実装へ移行" --summary "原因特定" --next-step "修正実装"
gyumu split --spec split.json --json
gyumu slots context collect --scope <work_scope> --json
```

## Self-Update

プロジェクトの初期化前でも、GitHub Releases から GYUMU を更新できます。
Windows / Linux の x86_64 版に対応し、OS の `curl` と `tar` を使用します。
更新時はリリースの `SHA256SUMS.txt` でアーカイブを検証します。

```bash
gyumu update --check          # 最新リリースを確認
gyumu update                  # 最新版をインストール
gyumu update --version <tag>  # リリースを指定（例 v0.1.2）
```

## バックエンド設定

`.gyumu/project.toml` とユーザーデータディレクトリの `config.toml` では `[context_manager]` を使います。プロジェクト側で指定した項目が優先されます。旧 `[work]` 形式も読み込めます。

```toml
[context_manager]
backend = "ttjcore"
# profile = "default"  # プロファイル名。home と選択式
# home = "/path/to/backend-home"
# project = "<project-id>"  # 新規作業の作成先
```

標準バックエンドは TTJCore 0.2.2（TTJ/1.2.0）と互換の実装を使用します。初期化時、または設定済みプロジェクトで最初に LLM 個体を起動するときにバックエンドを準備します。実行ファイルが見つからない場合、`curl` で GitHub Releases の最新タグを解決し、Git でそのソースを取得して Cargo の `install --path . --locked` で公式 CLI をビルドします。ネットワーク、Git、Rust/Cargo、ビルド用ツールチェーンが必要です。`GYUMU_NO_AUTO_INSTALL=1` で自動導入を無効にできます。

Windows ではプロファイル指定時に自動起動を登録します。Linux/WSL では `systemctl --user` が使える場合にユーザーユニットを登録します。登録できない場合もサービスは利用でき、理由は `gyumu slots doctor` に表示されます。障害時は端末操作を続けられます。バックエンド復旧後に `gyumu slots sync` で保留した更新を再送します。`gyumu init` を再実行すると、設定済みバックエンドを明示的に起動できます。

## スロット操作

| 操作 | コマンド |
| --- | --- |
| 状態と参照 | `gyumu slots list --id <id> --json` |
| SOUL の表示 | `gyumu slots soul show --profile <name>` |
| 記憶の提案と検索 | `gyumu slots memory propose --file candidate.json`、`gyumu slots memory search --query <q>` |
| 記憶の確認と審査 | `gyumu slots memory list`、`show`、`approve`、`reject`、`revoke`、`audit` |
| 作業と世代マニフェストの確認 | `gyumu slots context inspect --id <id> --json` |
| 作業の設定と紐付け | `gyumu slots context set --file work.json --id <id>`、`gyumu slots context bind <id> --ref <ref>` |
| 申し送りと世代交代 | `gyumu slots context retain --file checkpoint.json --id <id>`、`gyumu slots context discard --id <id>` |
| スコープ集約 | `gyumu slots context collect --scope <scope>` |
| 完了と停止理由 | `gyumu slots context finish --evidence evidence.json --id <id>`、`gyumu slots context block --reason-file reason.md --id <id>` |

管理対象の個体内から実行すると `--id` を省略できます。記憶は検証情報を付けて提案し、承認された記憶が次の世代に注入されます。

## テスト実行（WSL2 / Linux）

テストは `local` の単体動作と、`ttjcore` の実機接続・停止中の保留・復旧時の再同期を検証します。実機シナリオには tmux と PATH 上の TTJCore 0.2.2 が必要です。

```bash
GYUMU_NO_AUTO_INSTALL=1 CARGO_TARGET_DIR=~/.cache/gyumu-target cargo test
```
