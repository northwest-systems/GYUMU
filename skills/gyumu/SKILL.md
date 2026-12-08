---
name: gyumu
description: GYUMUランタイム上で純正AIエージェント自身がコンテキストのclear（世代交代）、チケット単位のセッション分岐・収束、独立Shellによる長時間コマンド実行・監視、他セッションとの状況閲覧・メッセージ連携を行うための操作スキル。
---

# GYUMU 自己管理スキル

あなたは GYUMU 上で稼働する独立した個体である。以下の決定論的 CLI を用いて、コンテキスト・作業・独立セッション・長時間コマンドを自律的に管理せよ。

インラインシェルとプロバイダー純正サブエージェントは原則禁止である。個体のプロファイルの `allow_inline_shell` と `allow_subagents` がそれぞれの利用を許可する。独立 Shell を起動できる LLM 個体には `allow_shell_launch` が必要で、人間オペレーターは直接起動できる。自動分岐は `allow_split` と `allow_auto_split` に従う。現在の許可はコンテキストの「GYUMU Operation Rules」で確認する。

## 1. 自身の状態と作業の登録・確認

```bash
gyumu self --json
gyumu slots list --json
gyumu slots context inspect --json
gyumu slots context set --file work.json --json
gyumu slots context retain --file checkpoint.json
```

## 2. コンテキストの細かい clear（世代交代）

調査から実装への切り替えや会話履歴の肥大化時には、必要な Checkpoint だけを保存して新しい世代へ切り替える（旧会話全文は持ち越さない）。

```bash
gyumu slots context discard --reason "調査完了、実装へ移行" --summary "原因を特定済み" --next-step "src/foo.rsを修正" --json
# または詳細指定:
gyumu rebirth --spec rebirth.json --json
```

`slots context discard`、`rebirth`、`clear` が `scheduled` を返したら、速やかに応答を終了すること。独立した移行プロセスが新世代を起動する。

## 3. チケット単位の分岐（split）と収束（collect）

自動分岐が許可されている場合、独立作業（レビュー、並列調査、別サブ作業）は `gyumu split` で独立セッションとして開始できる。共有作業ディレクトリを使う場合は明示的な `allow_shared_workdir` が必要である。

```bash
gyumu split --spec split.json --json
# 分岐した複数セッションの成果・Checkpoint・メッセージを同一 work_scope で収束:
gyumu slots context collect --scope <work_scope> --json
```

## 4. 独立 Shell セッション（タイムアウトを気にしない実行・監視）

起動が許可されている場合、長時間ビルド・テスト・ログ監視・サーバー起動は独立 Shell セッションで実行できる。

```bash
gyumu shell start --label build --cmd "cargo test" --json
gyumu shell peek sh-001 --lines 80
gyumu shell wait sh-001 --timeout 30 --json
gyumu shell send sh-001 "echo check"
gyumu shell stop sh-001
```

## 5. 他セッションの観測と bot 同士の会話（メッセージ連携）

```bash
gyumu ps --json
gyumu sessions --json
gyumu inspect gym-002 --json
gyumu peek gym-002 --lines 60
gyumu start --detach --profile <name> --context "初期コンテキスト" --json
gyumu msg send --to gym-002 --kind status --body "API仕様を確定しました" --deliver --json
gyumu msg list --unread --mark-read --json
```

## 6. SOUL・検証付き記憶・バックエンド確認

```bash
# 検証済み記憶の検索・候補提案（自己承認不可・人間が approve）
gyumu slots soul show --json
gyumu slots memory search --query "keyword" --json
gyumu slots memory propose --file candidate.json --json

# バックエンド障害の状況確認と復旧後の再送
gyumu slots doctor --json
gyumu slots sync --json
```

## 7. 完了と Blocked

プロセス終了や「完了」発言だけでは完了にならない。必ず検証可能な証拠を添えて終了する。

```bash
gyumu slots context finish --evidence evidence.json
gyumu slots context block --reason-file reason.md --unblock "認証トークン設定後に再開"
```

## 8. 忠実性検証（FIDEL 統合 `gyumu verify`）

プロファイルの `fidelity_gate` が `require` の場合（または任意に検証したい場合）、`finish` の前に以下を実行する。並走セッションがある場合は `--path`（未指定時は `WorkContext.paths` を自動継承）でスコープを限定する。

- **事前定義・計画承認（`verify begin` の前）**: 指示や仕様にあいまいな点（対象範囲・除外事項・境界条件・達成条件）がある場合は推測で進めず、まず人間に質問してあいまいな点をなくし、計画（Expected・対象パス・除外事項）の承認を得てから `gyumu verify begin` で固定する。
- **最小差分での手戻りとループ防止**: FAIL 時は `gyumu verify show "$VERIFY_ID" --format delta` で「不足（追加が必要）」「過剰（削除・Proposal分離・または amend）」「充足済み（変更不要）」の必要な差分だけを確認し、充足済み箇所は触らず該当差分のみ修正する。自動手戻り再検証は最大 2 回までとし、要件解釈のズレ・判断不能・同一原因での再発・2 回超過時はループせず Required Delta を人間へ提示して判断（追加修正 / `gyumu verify amend` / 取り消し）を仰ぐ。

```bash
# 1. 計画承認後、作業前に指示原本・Expected・スコープ内ベースラインを固定
VERIFY_ID=$(gyumu verify begin --path src/target.rs)

# 途中でユーザーから要件追加・仕様変更があった場合（元の履歴を保持して追記）
gyumu verify amend "$VERIFY_ID" --instruction /tmp/amend.md --expected /tmp/amend-expected.json --supersede E-001 --path src/extra.rs --json

# 2. 指示範囲のみ実装後、スコープ内の実差分を収集
gyumu verify collect "$VERIFY_ID" --json

# 3. 独立した読み取り専用 Reviewer セッションを起動して判定を待つ（完了後自動後片付け）
gyumu verify review "$VERIFY_ID" --wait --json

# Reviewer セッション側が判定結果を提出する場合（GYUMU_LEASE_TOKEN で同一セッションを自動拒否）
gyumu verify submit "$VERIFY_ID" --review /path/to/review.json --json

# 状態・レポート確認（必要な差分のみ表示は --format delta） / 中止
gyumu verify show "$VERIFY_ID"
gyumu verify show "$VERIFY_ID" --format delta
gyumu verify cancel "$VERIFY_ID" --reason "作業方針変更"
```
