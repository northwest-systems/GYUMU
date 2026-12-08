# GYUMU × FIDEL 統合設計書

## 1. 背景と目的

単体 CLI 版 FIDEL（`fidel begin / collect / check`）の実運用で判明した 9 つの課題（並走セッションとの干渉、作業ファイル位置の不明瞭さ、セッション ID・Reviewer ライフサイクルの未定義、指示原本・Expected 抽出元のブレによる繰り返し FAIL）を、**GYUMU ランタイムにネイティブ統合することで構造的に解消する**。

| 単体 FIDEL の現場課題 | GYUMU 統合による解決 |
| --- | --- |
| 1〜3. `begin` / `collect` / `check` が作業ツリー全体を対象にし並走セッションで停止・混入・失効 | `WorkContext.paths`（または `--path`）を `scope_paths` として自動引き継ぎ、Git 状態・差分・失効判定をスコープ内だけに閉じる |
| 4. サブコマンド別 `--help` 不足 | `gyumu verify <subcommand> --help`（clap）で全オプション・スキーマを自動提供 |
| 5. 作業ファイルの置き場ズレ・リポジトリ汚染 | `DataPaths.project_data_dir/verifications/<ver_id>.json`＋`runtime.sqlite3` に統一隔離 |
| 6. セッション識別子の取り方不明・自己レビュー偽装リスク | `GYUMU_LEASE_TOKEN` と祖先 PID 検証（`resolve_caller_from_env`）で実 `IndividualId` + `Generation` を自動確定し、同一セッションの自己レビューを機械的に不可能化 |
| 7. Reviewer の立て方・待ち方・後片付け不明 | `gyumu verify review` / `wait` で読み取り専用 Reviewer 個体を自動起動・イベント待機・完了後自動停止（`close_terminal`） |
| 8. Expected を拾う元の決まりが無い（3 回 FAIL） | 紐づく `WorkContext` / TTJ `Ticket`・`Job` の `criteria`・`instructions`・`exclusions` から正本ベースで自動生成・照合基準を固定 |
| 9. 指示原本に入れる内容・置き場が不明 | 依頼原文＋対象 `WorkContext` / TTJ 定義＋承認済み回答を自動で不変スナップショット化（リポジトリ外） |

---

## 2. 責務境界（GYUMU vs TTJ vs 単体 FIDEL）

```mermaid
flowchart LR
  subgraph TTJ["TTJ / TTJCore（仕事の正本・長期資産）"]
    T1["Ticket / Job<br/>(title, criteria, paths, exclusions)"]
    T2["Artifact (report)<br/>Job.evidence"]
    T3["Project.findings[]<br/>(issue / proposal)"]
  end

  subgraph GYUMU["GYUMU ランタイム（実行・検証・完了ゲート）"]
    G1["verify begin / collect<br/>(scope_paths 差分 & ハッシュ)"]
    G2["verify review / wait<br/>(独立 Reviewer 起動・待機・後片付け)"]
    G3["verify submit / check<br/>(GYUMU_LEASE_TOKEN 分離検証)"]
    G4["slots context finish<br/>(PASS ゲート)"]
  end

  T1 -->|"自動取得: 指示原本・Expected骨子・paths"| G1
  G1 --> G2 --> G3 --> G4
  G4 -->|"PASS レポート登録"| T2
  G4 -->|"Proposal / 別件記録"| T3
```

- **TTJ / TTJCore**: 現行原則（Git 非依存・セッション非保持・別セッション非強制）を維持する。`Ticket` / `Job` / `Artifact` / `Finding` の既存スキーマをそのまま連携口として使う。
- **GYUMU**: Git 差分取得、スナップショットハッシュ・失効検知、`GYUMU_LEASE_TOKEN` による真正なセッション分離、独立 Reviewer セッションの起動・待機・後片付け、`finish` 完了ゲートを担う。`local` バックエンド単体でも完結動作する。
- **単体 FIDEL**: GYUMU を使わない環境（単発 CLI・他ツール環境）向けの軽量スタンドアロン検証ツールとして共存可能（検証ロジックは将来共通クレート化も視野）。

---

## 3. データモデルと保存構造

### 3.1 新設モジュール

`GYUMU/src/verify/`（新規モジュール）に集約する。

- `src/verify/mod.rs`: `VerificationRecord`・`VerifyExpected`・`VerifyReview`・状態遷移・`evaluate_review`
- `src/verify/snapshot.rs`: `scope_paths` 限定の Git 差分・未追跡・テキスト成果物スナップショット取得と SHA-256 ハッシュ計算（単体 FIDEL `snapshot.rs` の検証済みロジックを移植・拡張）
- `src/verify/report.rs`: Markdown / JSON レポート生成

### 3.2 保存先（リポジトリ外・完全隔離）

- **メタデータ／状態インデックス**: `<project_data_dir>/runtime.sqlite3` に `verifications` テーブルを追加
- **詳細バンドル（指示原本・差分・レビュー・レポート）**: `<project_data_dir>/verifications/<ver_id>.json`（`DataPaths` に `verifications_dir: PathBuf` を追加）

```sql
CREATE TABLE IF NOT EXISTS verifications (
    verify_id TEXT PRIMARY KEY,           -- 例: ver-01J...
    work_scope TEXT NOT NULL,             -- WorkScopeId
    work_ref_backend TEXT,                -- "local" | "ttjcore"
    work_ref_id TEXT,                     -- 例: tkt-..., local work_id
    implementer_id TEXT NOT NULL,         -- IndividualId (リース検証済み)
    implementer_generation INTEGER NOT NULL,
    reviewer_id TEXT,                     -- 独立 Reviewer の IndividualId
    reviewer_generation INTEGER,
    status TEXT NOT NULL,                 -- begun | collected | reviewing | passed | failed | stale | canceled
    snapshot_hash TEXT,                   -- collect 時の sha256:...
    bundle_path TEXT NOT NULL,            -- <project_data_dir>/verifications/<ver_id>.json
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL
);
```

### 3.3 `WorkContext` / `SetWorkRequest` の拡張

[context_manager/mod.rs](file:///C:/Users/INI/orca/projects/no-repo/GYUMU/src/context_manager/mod.rs#L31-L58) の `WorkContext` / `SetWorkRequest` に以下をオプショナル項目として追加する（`#[serde(default)]` で後方互換維持）。

```rust
#[serde(default)]
pub paths: Vec<String>,        // TTJ Ticket.paths / Job.paths に対応
#[serde(default)]
pub exclusions: Vec<String>,   // TTJ Ticket.exclusions に対応
#[serde(default, skip_serializing_if = "Option::is_none")]
pub instructions: Option<String>,
```

---

## 4. 指示原本と Expected の正本化ルール

「前の Ticket で 3 回 FAIL した」原因（Implementer と Reviewer の抽出基準のズレ）を、構造上起きないように固定する。

1. **指示原本の自動構成（`verify begin`）**:
   - 対象個体に `WorkContext` が紐づいている場合、GYUMU が以下を 1 つの不変テキストとして自動組み立てする：
     - `objective`（Ticket / Job のタイトル・目的）
     - `criteria[]`（達成条件一覧）
     - `instructions`（手順・詳細指示）
     - `exclusions[]`（やらないこと・除外事項）
     - `paths[]`（許可・対象パス範囲）
     - `--instruction <FILE>` が追加指定された場合は「追加のユーザー原文・承認済み回答」セクションとしてそのまま併記
2. **Expected の正本自動導出と固定**:
   - `--expected <FILE>` を省略した場合、`WorkContext` から **自動で初期 `expected.items` を導出** する：
     - `criteria[i]` → 各 1 項目（`id: "E-001"..`, `basis: "work.criteria[i]"`）
     - `exclusions[]` が存在する場合 → 除外事項不侵の 1 項目（`basis: "work.exclusions"`）
   - `--expected <FILE>` を明示指定した場合も、各 `basis` は上記正本または `--spec` の明示適用節への参照を必須とする。
   - **拾わないもの（Reviewer 共通基準として組み込み）**: 参照仕様書の対象外節、要求実現のための純粋な内部実装詳細、未承認改善案（Proposal へ分離）。
   - `begin` 完了後の `expected` 改変は禁止（DB / バンドル側で `begin` 以降イミュータブル）。

---

## 5. CLI 設計（`gyumu verify` + `finish` ゲート）

### 5.1 サブコマンド一覧

| コマンド | 実行主体 | 動作 |
| --- | --- | --- |
| `gyumu verify begin [--id <IND>] [--path <PATH>...] [--instruction <FILE>] [--expected <FILE>] [--spec <FILE>...] [--artifact <FILE>...] [--json]` | Implementer / 人間 | リースから Implementer を確定。`WorkContext.paths`（または `--path`）を `scope_paths` に設定し、スコープ内クリーン確認・`base_commit` 記録・指示原本と Expected 固定。`verify_id` を返す |
| `gyumu verify collect <VERIFY_ID> [--artifact <FILE>...] [--json]` | Implementer | `scope_paths` 内の Git 差分（committed / staged / unstaged / untracked）とテキスト成果物のみ収集し、`snapshot_hash` と `D-001`.. を確定 |
| `gyumu verify review <VERIFY_ID> [--provider <P>] [--profile <PROF>] [--wait] [--timeout <SEC>] [--keep-reviewer] [--json]` | Implementer / 人間 | `collect` 済みスナップショットに対し、独立した読み取り専用 Reviewer セッションを起動。`--wait` 指定時は判定完了まで待機し、既定で終了後に Reviewer セッションを自動停止・解放する |
| `gyumu verify submit <VERIFY_ID> --review <FILE> [--json]` | **Reviewer 専用** | 呼び出し元リースを検証し、`caller.individual_id != verification.implementer_id` を強制。`evaluate_review`＋ライブ失効確認を実行して結果を保存し、Implementer へ `SessionMessage`（`kind: "verify_result"`）を自動送信。終了コード `0` (PASS) / `1` (FAIL) |
| `gyumu verify wait <VERIFY_ID> [--timeout <SEC>] [--json]` | Implementer / 人間 | `status` が `passed` / `failed` / `stale` / `canceled` に遷移するまで待機（`runtime_events` / SQLite ポーリング間隔制御）し、結果とレポート要約を返す |
| `gyumu verify show <VERIFY_ID> [--format markdown\|json]` | 任意 | 保存済みレポートと状態（現在スナップショットとの失効有無を含む）を表示 |
| `gyumu verify cancel <VERIFY_ID> [--reason <TEXT>]` | Implementer / 人間 | 検証を中止し、稼働中の Reviewer セッションがあれば停止・後片付けする |

> [!TIP]
> 通常の 1 フローは Implementer 視点で **3 コマンド**に短縮される：
> 1. `gyumu verify begin --json`（`WorkContext` から `paths` / `criteria` / `exclusions` を自動継承）
> 2. 実装後、`gyumu verify collect <ver_id> --json`
> 3. `gyumu verify review <ver_id> --wait --json`（Reviewer 起動 → 待機 → 自動後片付けまで一括）

### 5.2 `gyumu slots context finish` 完了ゲート

`ProfileConfig.policy`（[profile/mod.rs](file:///C:/Users/INI/orca/projects/no-repo/GYUMU/src/profile/mod.rs)）に以下を追加する。

```toml
[policy]
fidelity_gate = "off" # "off" | "warn" | "require"
```

- `fidelity_gate = "off"`（既定・後方互換）: 従来通り `finish` 実行。
- `fidelity_gate = "warn"`: 未検証または失効時に警告を出しつつ `finish` を許可。
- `fidelity_gate = "require"`:
  1. 現在の `WorkRef` に対応する最新 `verification` が `status == "passed"` であること
  2. `finish` 実行時点のライブスナップショット（`scope_paths` 内）が `verification.snapshot_hash` と一致すること（`collect` 後の改変で失効していれば拒否）
  3. 条件を満たした場合のみ `report_outcome` を実行し、検証レポートを `Outcome.evidence` / `artifact_refs` に自動添付する。

---

## 6. セッション分離・Reviewer ライフサイクル（GYUMU 原則 8 準拠）

- **親子関係は持たない**: Reviewer 個体は通常の独立 `Individual` として `start_llm` で起動し、Implementer との関連は `verifications.reviewer_id` と監査イベント（`verify.reviewer_started`）のみに記録する（GYUMU 設計原則 8 を厳守）。
- **真正なセッション分離**:
  - `verify submit` は `resolve_caller_from_env(true)` で `GYUMU_LEASE_TOKEN`＋祖先 PID を検証し、以下を機械的に強制する：
    - `caller.individual_id != verification.implementer_id`（同一セッションの自己レビュー不可）
    - `verification.reviewer_id` が割り当て済みなら `caller.individual_id == reviewer_id`（無関係な別セッションからのなりすまし不可）
  - 人間オペレーターが別端末から手動 `submit` する場合は `--allow-operator-review` 等の明示フラグか別セッションリースを要求する。
- **Reviewer へ渡す隔離コンテキスト（Context Pack）**:
  - `ContextBuilder` が Reviewer 専用 `context.md` を生成する。含めるのは以下のみ：
    1. Reviewer 運用ルール（忠実性のみ検査、成果物変更禁止、4 方向比較、`gyumu verify submit` の実行手順）
    2. `ver_id` とバンドルファイルパス（`<project_data_dir>/verifications/<ver_id>.json`）
    3. 未実装 Proposal 一覧（存在する場合）
  - **含めないもの**: Implementer の会話ログ、推論過程、自己評価、checkpoint の主観メモ。
- **読み取り専用ガードと改変検知**:
  - Reviewer 個体は `read_only = true`（プロファイル制約＋指示）で起動し、`allow_shared_workdir = true` で対象リポジトリを参照可能にする。
  - 万一 Reviewer が成果物を書き換えても、`verify submit` 時のライブスナップショット比較で即座に `stale`（FAIL）として検知される。
- **自動後片付け**:
  - `verify submit` 完了時（または `verify review --wait` 完了時 / `verify cancel` 時）、`--keep-reviewer` が無ければ GYUMU が `close_terminal(reviewer_id)` を実行して Reviewer セッションを終了し、入力一時ファイルを削除する（`<ver_id>.json` 本体はプロジェクトデータ領域に検証証跡として保持）。

---

## 7. TTJ 連携（現行 1.2.0 → 次期 2.0.0）

現行の [src/context_manager/ttjcore.rs](file:///C:/Users/INI/orca/projects/no-repo/GYUMU/src/context_manager/ttjcore.rs) は **TTJCore 0.2.2（TTJ/1.2.0）** 向けであるため、2 段階で無理なく接続する。

| 連携項目 | Phase A（現行 TTJCore 0.2.2 / `local`） | Phase B（TTJCore 0.3.1+ / TTJ 2.0.0 対応時） |
| --- | --- | --- |
| スコープ・基準取得 | `ticket.snapshot` の `scope_paths`・`exclusions`・`criteria`（`local` は `WorkContext`） | `ticket.brief` の `paths`・`exclusions`・`criteria`・`instructions` |
| 検証レポート保存 | `Outcome.artifact_refs` / `evidence` にバンドルパス＋ハッシュを記録 | `artifact.create (kind: "report")` で登録し `Job.evidence` へ紐づけ |
| Proposal / 別件の昇格 | レポート JSON・Markdown 内に保持（一覧出力） | `finding.report (kind: "proposal" \| "issue")` で TTJ `Project.findings[]` へ自動登録 |
| 再検証・差し戻し | `SessionMessage` で Implementer へ差し戻し通知 | 同上＋必要に応じ `Ticket.handoff` へ差し戻し要約を反映 |

---

## 8. 段階的実装計画

1. **Phase 1（コア検証エンジン＋CLI 基盤）**:
   - `src/verify/`（`model` / `snapshot` / `review` / `report`）を GYUMU に追加、`verifications` テーブル作成
   - `WorkContext` に `paths` / `exclusions` / `instructions` を追加
   - `gyumu verify begin / collect / submit / show / cancel` 実装（`GYUMU_LEASE_TOKEN` 分離チェック・`scope_paths` 並走隔離）
2. **Phase 2（Reviewer 自動ライフサイクル＋完了ゲート）**:
   - `gyumu verify review`（独立 Reviewer 起動・専用 Context Pack 生成・自動後片付け）と `gyumu verify wait` 実装
   - `ProfileConfig.policy.fidelity_gate` と `finish_context` 完了ゲート実装
   - `GYUMU/skills/gyumu/SKILL.md` へ検証フロー追記
3. **Phase 3（UI・可観測性）**:
   - GYUMU Web UI（`src/ui/`）に検証ステータス・Comparison 表・Findings 表示を追加（任意）
4. **Phase 4（TTJCore 0.3.1 / TTJ 2.0.0 連携）**:
   - `src/context_manager/ttjcore.rs` の TTJ/2.0.0 対応と合わせて、`Artifact (report)`・`Project.findings[]`（`proposal` / `issue`）自動連携を有効化

---

## 9. 確認したい設計判断ポイント

1. **`fidelity_gate` の既定値**: 既存ワークフローを壊さない `off` を既定にし、プロジェクトまたはプロファイル単位で `require` に切り替える方針でよいか？（それとも既定 `warn` にするか）
2. **単体 FIDEL との位置づけ**: GYUMU へ統合後、単体 `FIDEL` リポジトリは「GYUMU 非利用環境向けの独立 CLI」として残すか、それとも今回直した単体 FIDEL のビルド・プッシュ後に開発軸を GYUMU 側へ寄せるか？
3. **着手順**: Phase 1（GYUMU コア検証エンジン＋`local`＆現行 TTJCore 連携）から先に入れるか、それとも先に GYUMU の TTJCore 2.0.0 対応を済ませてから Phase 1〜4 を繋ぐか？
