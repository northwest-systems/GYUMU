use clap::{Args, Parser, Subcommand};
use serde_json::json;
use std::fs;
use std::io::{self, Read, Write};
use std::path::PathBuf;
use std::time::Duration;

use crate::context_manager::{Checkpoint, SetWorkRequest};
use crate::core::error::{GyumuError, Result};
use crate::core::ids::{IndividualId, OperationId, ProfileId, WorkScopeId};
use crate::core::model::{ProviderKind, RuntimeState};
use crate::lifecycle::{
    BlockRequest, FinishRequest, RebirthRequest, SplitRequest, StartLlmRequest, StartShellRequest,
};
use crate::memory::{MemoryStatus, ProposeMemoryRequest};
use crate::runtime::{
    GyumuRuntime, VerifyAmendRequest, VerifyBeginRequest, VerifyReviewRequest, VerifySubmitRequest,
    render_verification_report_json,
};
use crate::verify::{ProposalItem, report as verify_report};

#[derive(Debug, Parser)]
#[command(
    name = "gyumu",
    version,
    about = "GYUMU self-managed native AI agent runtime"
)]
pub struct Cli {
    /// Target project root directory (defaults to GYUMU_PROJECT_ROOT or current directory)
    #[arg(long, global = true)]
    pub project: Option<PathBuf>,

    /// User data directory override (defaults to GYUMU_DATA_DIR or OS local data dir)
    #[arg(long, global = true)]
    pub data_dir: Option<PathBuf>,

    #[command(subcommand)]
    pub command: Commands,
}

#[derive(Debug, Subcommand)]
pub enum Commands {
    /// Check for and install GYUMU updates from GitHub Releases
    Update {
        /// Check for updates without downloading or installing
        #[arg(long)]
        check: bool,
        /// Target release version or tag (e.g. 0.1.2 or v0.1.2)
        #[arg(long)]
        version: Option<String>,
        /// Override GitHub repository (owner/name)
        #[arg(long)]
        repo: Option<String>,
        /// Reinstall even when already on the target version
        #[arg(long)]
        force: bool,
        /// Output JSON
        #[arg(long)]
        json: bool,
    },
    /// View and edit settings in a local browser
    Ui {
        #[arg(long, default_value = "127.0.0.1")]
        host: String,
        #[arg(long, default_value_t = 8770)]
        port: u16,
        #[arg(long)]
        open: bool,
        /// Stop the saved UI server and its background sessions.
        #[arg(long, conflicts_with_all = ["open", "ephemeral"])]
        stop: bool,
        /// Exit the server on UI detach while leaving tmux sessions alive.
        #[arg(long)]
        ephemeral: bool,
    },
    /// Inspect terminal, environment, and provider capabilities
    Doctor {
        #[arg(long)]
        json: bool,
    },
    /// Initialize .gyumu/project.toml and default profile
    Init {
        /// Select the context backend (defaults to the standard backend)
        #[arg(long)]
        context_backend: Option<String>,
    },
    /// Manage profiles
    Profile {
        #[command(subcommand)]
        action: ProfileAction,
    },
    /// Launch a new independent LLM individual
    Start {
        /// Override the profile's default provider when needed
        #[arg(long)]
        provider: Option<String>,
        /// Profile to launch (uses its configured provider, model, SOUL, and slots)
        #[arg(long)]
        profile: Option<String>,
        #[arg(long)]
        scope: Option<String>,
        #[arg(long)]
        label: Option<String>,
        #[arg(long)]
        workdir: Option<String>,
        #[arg(long)]
        detach: bool,
        #[arg(long)]
        allow_shared_workdir: bool,
        #[arg(long)]
        operation_id: Option<String>,
        /// Inline initial context text injected at launch (pass '-' to read from stdin)
        #[arg(long)]
        context: Option<String>,
        #[arg(long)]
        context_ref: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// Manage independent Shell sessions (timeout-free long-running execution & monitoring)
    Shell {
        #[command(subcommand)]
        action: ShellAction,
    },
    /// Show project & session status summary
    Status {
        #[arg(long)]
        json: bool,
        /// Read team status and notifications from the UI workspace.
        #[arg(long, requires = "json")]
        workspace: bool,
    },
    /// Send an OSC 7577 chat reply through the current GYUMU terminal.
    Reply {
        #[arg(long)]
        message: String,
    },
    /// List sessions (LLM and Shell)
    Ps {
        #[arg(long)]
        json: bool,
    },
    /// List sessions (alias / picker summary)
    Sessions {
        #[arg(long)]
        json: bool,
    },
    /// Inspect detailed state of a session
    Inspect {
        id: String,
        #[arg(long)]
        json: bool,
    },
    /// Capture recent screen lines from a session without attaching
    Peek {
        id: String,
        #[arg(long)]
        shell: bool,
        #[arg(long, default_value_t = 80)]
        lines: usize,
    },
    /// Attach to an existing AI or Shell terminal
    Attach {
        id: String,
        #[arg(long)]
        shell: bool,
        #[arg(long)]
        read_only: bool,
    },
    /// Detach attached clients without stopping AI or Shell
    Detach { id: Option<String> },
    /// Switch active terminal view to another session
    Switch {
        id: String,
        #[arg(long)]
        shell: bool,
        #[arg(long)]
        read_only: bool,
    },
    /// Explicitly send input text to a session terminal
    Send {
        id: String,
        text: String,
        #[arg(long)]
        shell: bool,
        #[arg(long)]
        no_enter: bool,
    },
    /// Inter-session messaging (bot-to-bot status sharing and conversation)
    Msg {
        #[command(subcommand)]
        action: MsgAction,
    },
    /// Stop AI (or Shell session) process; preserves LLM user shell window
    Stop { id: String },
    /// Reconcile persisted state with real process/tmux state without blind restart
    Recover {
        id: String,
        #[arg(long)]
        json: bool,
    },
    /// Manage terminal lifecycles
    Terminal {
        #[command(subcommand)]
        action: TerminalAction,
    },
    /// Clean up old generation context artifacts
    Gc {
        #[arg(long)]
        dry_run: bool,
    },

    // ---- AI Self-Management Commands ----
    /// Show current AI caller identity (and optionally bind provider_session_id)
    #[command(name = "self")]
    SelfInfo {
        #[arg(long)]
        bind_provider_session: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// Manage soul, memory, and context slots
    Slots {
        #[command(subcommand)]
        action: SlotsAction,
    },
    /// Integrated FIDEL fidelity verification (begin / amend / collect / review / submit / wait / show / cancel)
    Verify {
        #[command(subcommand)]
        action: VerifyAction,
    },
    /// Spawn a new independent LLM session (no parent/child linkage)
    Split {
        #[arg(long)]
        spec: PathBuf,
        #[arg(long)]
        id: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// Transition same individual to a fresh generation (clear old conversation)
    Rebirth {
        #[arg(long)]
        spec: PathBuf,
        #[arg(long)]
        sync: bool,
        #[arg(long)]
        id: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// Fine-grained context clear (lightweight rebirth preserving work_scope & checkpoint)
    Clear {
        #[arg(long, default_value = "Fine-grained context clear")]
        reason: String,
        #[arg(long)]
        summary: Option<String>,
        #[arg(long)]
        next_step: Option<String>,
        #[arg(long)]
        operation_id: Option<String>,
        #[arg(long)]
        sync: bool,
        #[arg(long)]
        id: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// Internal detached one-shot transition helper (not a resident daemon)
    #[command(name = "_transition", hide = true)]
    InternalTransition { operation_id: String },

    /// Internal per-pane OSC 7501 bypass relay (attached via tmux pipe-pane -O, exits on pane EOF)
    #[command(name = "_osc7501-relay", hide = true)]
    InternalOsc7501Relay {
        #[arg(long, hide = true)]
        reply_pane: Option<String>,
        #[arg(long)]
        socket: String,
        #[arg(long)]
        session: String,
        #[arg(long)]
        wrap_dcs: bool,
        #[arg(long)]
        sink: Option<PathBuf>,
    },
}

#[derive(Debug, Subcommand)]
pub enum ProfileAction {
    List,
    Show { name: String },
}

#[derive(Debug, Subcommand)]
pub enum ShellAction {
    /// Start an independent Shell session (runs without tool timeout)
    Start {
        #[arg(long)]
        cmd: Option<String>,
        #[arg(long)]
        scope: Option<String>,
        #[arg(long)]
        label: Option<String>,
        #[arg(long)]
        workdir: Option<String>,
        #[arg(long)]
        shell: Option<String>,
        #[arg(long)]
        operation_id: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// Capture recent output of a Shell session
    Peek {
        id: String,
        #[arg(long, default_value_t = 80)]
        lines: usize,
    },
    /// Send a command or text into a Shell session
    Send {
        id: String,
        text: String,
        #[arg(long)]
        no_enter: bool,
    },
    /// Wait up to timeout seconds for a Shell command to finish (keeps running on timeout)
    Wait {
        id: String,
        #[arg(long, default_value_t = 10)]
        timeout: u64,
        #[arg(long, default_value_t = 40)]
        lines: usize,
        #[arg(long)]
        json: bool,
    },
    /// Stop a standalone Shell session process
    Stop { id: String },
    /// Close the Shell pane of an LLM or Shell session
    Close { id: String },
}

#[derive(Debug, Subcommand)]
pub enum MsgAction {
    /// Send a structured message to another session or broadcast to a work_scope
    Send(MsgSendArgs),
    /// List messages for a session or work_scope
    List {
        #[arg(long)]
        scope: Option<String>,
        #[arg(long, name = "for")]
        for_session: Option<String>,
        #[arg(long)]
        unread: bool,
        #[arg(long)]
        mark_read: bool,
        #[arg(long, default_value_t = 50)]
        limit: usize,
        #[arg(long)]
        json: bool,
    },
}

#[derive(Debug, Args)]
pub struct MsgSendArgs {
    #[arg(long)]
    pub to: Option<String>,
    #[arg(long)]
    pub from: Option<String>,
    #[arg(long)]
    pub scope: Option<String>,
    #[arg(long, default_value = "chat")]
    pub kind: String,
    #[arg(long)]
    pub body: String,
    /// Also deliver a notification line into the target session's terminal
    #[arg(long)]
    pub deliver: bool,
    #[arg(long)]
    pub json: bool,
}

#[derive(Debug, Subcommand)]
pub enum TerminalAction {
    Close { id: String },
}

#[derive(Debug, Subcommand)]
pub enum VerifyAction {
    /// Fix instruction, expected items, and scoped baseline before work
    Begin {
        /// Implementer individual ID (omitted when called inside a managed session)
        #[arg(long)]
        id: Option<String>,
        /// Target Git scope path (file or directory, repeatable; defaults to WorkContext.paths)
        #[arg(long = "path")]
        paths: Vec<String>,
        /// Optional verbatim instruction file (supplementing or replacing WorkContext)
        #[arg(long)]
        instruction: Option<PathBuf>,
        /// Optional expected.json file (defaults to deriving from bound WorkContext)
        #[arg(long)]
        expected: Option<PathBuf>,
        /// Official specification file(s) to snapshot (repeatable)
        #[arg(long = "spec")]
        specs: Vec<PathBuf>,
        /// Non-Git text artifact(s) to track (repeatable)
        #[arg(long = "artifact")]
        artifacts: Vec<String>,
        /// Output JSON
        #[arg(long)]
        json: bool,
    },
    /// Append a user-directed mid-work requirement addition or change without overwriting history
    Amend {
        verify_id: String,
        /// Verbatim user amendment/addition instruction file (required)
        #[arg(long)]
        instruction: PathBuf,
        /// Additional expected.json items (IDs must be new and unique)
        #[arg(long)]
        expected: Option<PathBuf>,
        /// Mark an active Expected ID as superseded by this amendment (repeatable)
        #[arg(long = "supersede")]
        supersedes: Vec<String>,
        /// Expand Git --path scope for scoped verifications (repeatable)
        #[arg(long = "path")]
        paths: Vec<String>,
        /// Additional official specification file(s) to snapshot (repeatable)
        #[arg(long = "spec")]
        specs: Vec<PathBuf>,
        /// Output JSON
        #[arg(long)]
        json: bool,
    },
    /// Collect scoped Git diffs and text artifacts into a verifiable snapshot
    Collect {
        verify_id: String,
        /// Additional text artifact(s) to include (repeatable)
        #[arg(long = "artifact")]
        artifacts: Vec<String>,
        /// Output JSON
        #[arg(long)]
        json: bool,
    },
    /// Launch an independent read-only Reviewer session (optionally waiting & auto-cleaning up)
    Review {
        verify_id: String,
        /// Override Reviewer provider (codex / claude / agy / mock)
        #[arg(long)]
        provider: Option<String>,
        /// Override Reviewer profile
        #[arg(long)]
        profile: Option<String>,
        /// Optional JSON file containing unimplemented proposals (array of {description, reason})
        #[arg(long)]
        proposals: Option<PathBuf>,
        /// Wait until Reviewer submits a verdict
        #[arg(long)]
        wait: bool,
        /// Wait timeout in seconds when --wait is set
        #[arg(long, default_value_t = 300)]
        timeout: u64,
        /// Keep the Reviewer session running after completion instead of auto-cleaning it up
        #[arg(long)]
        keep_reviewer: bool,
        /// Output JSON
        #[arg(long)]
        json: bool,
    },
    /// Submit Reviewer verdict (enforces session separation via GYUMU_LEASE_TOKEN)
    Submit {
        verify_id: String,
        /// Reviewer JSON file path
        #[arg(long)]
        review: PathBuf,
        /// Allow an external human operator outside a Reviewer session lease to submit
        #[arg(long)]
        allow_operator_review: bool,
        /// Optional reviewer label when --allow-operator-review is set
        #[arg(long)]
        reviewer_label: Option<String>,
        /// Output format: markdown, delta, or json
        #[arg(long, default_value = "markdown")]
        format: String,
        /// Output JSON summary
        #[arg(long)]
        json: bool,
    },
    /// Wait for an active verification to reach a terminal verdict
    Wait {
        verify_id: String,
        #[arg(long, default_value_t = 300)]
        timeout: u64,
        /// Keep Reviewer session running instead of auto-cleaning up
        #[arg(long)]
        keep_reviewer: bool,
        /// Output JSON
        #[arg(long)]
        json: bool,
    },
    /// Show verification status, live staleness, and report
    Show {
        verify_id: String,
        /// Output format: markdown, delta, or json
        #[arg(long, default_value = "markdown")]
        format: String,
        /// Output full JSON payload
        #[arg(long)]
        json: bool,
    },
    /// Cancel a verification and clean up any running Reviewer session
    Cancel {
        verify_id: String,
        #[arg(long)]
        reason: Option<String>,
    },
}

#[derive(Debug, Subcommand)]
pub enum SlotsAction {
    /// Check context backend health
    Doctor {
        #[arg(long)]
        json: bool,
    },
    /// Show the state and references of each slot
    List {
        #[arg(long)]
        id: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// Replay queued context updates
    Sync {
        #[arg(long)]
        json: bool,
    },
    Soul {
        #[command(subcommand)]
        action: SoulAction,
    },
    Memory {
        #[command(subcommand)]
        action: MemoryAction,
    },
    Context {
        #[command(subcommand)]
        action: ContextAction,
    },
}

#[derive(Debug, Subcommand)]
pub enum SoulAction {
    /// Show a profile's soul
    Show {
        #[arg(long)]
        profile: Option<String>,
        #[arg(long)]
        json: bool,
    },
}

#[derive(Debug, Subcommand)]
pub enum ContextAction {
    /// Inspect the live context and current generation manifest
    Inspect {
        #[arg(long)]
        id: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// Bind an individual to an existing context reference
    Bind {
        individual_id: String,
        #[arg(long = "ref")]
        reference: String,
        #[arg(long)]
        json: bool,
    },
    /// Clear the conversation and retain the work context for the next generation
    Discard {
        #[arg(long, default_value = "Fine-grained context clear")]
        reason: String,
        #[arg(long)]
        summary: Option<String>,
        #[arg(long)]
        next_step: Option<String>,
        #[arg(long)]
        sync: bool,
        #[arg(long)]
        id: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// Save checkpoint for current work
    Retain {
        #[arg(long)]
        file: PathBuf,
        #[arg(long)]
        operation_id: Option<String>,
        #[arg(long)]
        id: Option<String>,
    },
    /// Register or update work objective/criteria/constraints
    Set {
        #[arg(long)]
        file: PathBuf,
        #[arg(long)]
        operation_id: Option<String>,
        #[arg(long)]
        id: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// Converge results, sessions, checkpoints, and messages across a work_scope
    Collect {
        #[arg(long)]
        scope: String,
        #[arg(long)]
        json: bool,
    },
    /// Finish current work with verifiable evidence
    Finish {
        #[arg(long)]
        evidence: PathBuf,
        #[arg(long)]
        id: Option<String>,
    },
    /// Mark current work as Blocked with reason and unblock condition
    Block {
        #[arg(long)]
        reason_file: PathBuf,
        #[arg(long)]
        unblock: Option<String>,
        #[arg(long)]
        operation_id: Option<String>,
        #[arg(long)]
        id: Option<String>,
    },
}

#[derive(Debug, Subcommand)]
pub enum MemoryAction {
    /// Propose a new memory candidate (never auto-promoted)
    Propose {
        #[arg(long)]
        file: PathBuf,
        #[arg(long)]
        json: bool,
    },
    /// Search approved memories only (excludes unverified & revoked/superseded)
    Search {
        #[arg(long)]
        query: String,
        #[arg(long)]
        scope: Option<String>,
        #[arg(long)]
        tag: Vec<String>,
        #[arg(long, default_value_t = 10)]
        limit: usize,
        #[arg(long)]
        json: bool,
    },
    /// List memory records
    List {
        #[arg(long)]
        scope: Option<String>,
        #[arg(long)]
        status: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// Show a single memory record
    Show {
        id: String,
        #[arg(long)]
        json: bool,
    },
    /// Approve a verified candidate memory (updates MEMORY.md index)
    Approve {
        id: String,
        #[arg(long, default_value = "operator")]
        approver: String,
        #[arg(long)]
        supersedes: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// Reject a candidate memory
    Reject {
        id: String,
        #[arg(long)]
        reason: Option<String>,
    },
    /// Revoke an approved memory (updates MEMORY.md index)
    Revoke {
        id: String,
        #[arg(long)]
        reason: String,
    },
    /// Audit memory records for missing verification and potential conflicts
    Audit {
        #[arg(long)]
        json: bool,
    },
}

pub fn run() -> Result<()> {
    let cli = Cli::parse();

    // Fast path: OSC 7501 pipe-pane relay does not need SQLite or project config.
    if let Commands::InternalOsc7501Relay {
        reply_pane,
        socket,
        session,
        wrap_dcs,
        sink,
    } = cli.command
    {
        return crate::terminal::osc7501::run_relay(
            &socket,
            &session,
            wrap_dcs,
            sink.as_deref(),
            reply_pane.as_deref(),
        );
    }

    if let Commands::Update {
        check,
        version,
        repo,
        force,
        json,
    } = &cli.command
    {
        let repo = repo.as_deref();
        let version = version.as_deref();
        if *check {
            let result = crate::update::check_for_update(repo, version)?;
            if *json {
                println!("{}", serde_json::to_string_pretty(&result)?);
            } else {
                println!("Current version: {}", result.current_version);
                println!("Release version: {}", result.latest_version);
                if result.update_available {
                    println!("An update is available.");
                } else {
                    println!("GYUMU is up to date.");
                }
                if !result.asset_available {
                    println!(
                        "Release asset {} is unavailable. See {}",
                        result.asset_name, result.release_url
                    );
                }
            }
        } else {
            let result = crate::update::perform_update(repo, version, *force)?;
            if *json {
                println!("{}", serde_json::to_string_pretty(&result)?);
            } else {
                println!("Current version: {}", result.current_version);
                println!("Release version: {}", result.target_version);
                if let Some(sha256) = result.sha256 {
                    println!("SHA-256 verified: {sha256}");
                    println!("Updated {}", result.installed_path.display());
                } else {
                    println!("GYUMU is up to date.");
                }
                for warning in result.warnings {
                    eprintln!("Warning: {warning}");
                }
            }
        }
        return Ok(());
    }

    let project_root = cli
        .project
        .or_else(|| std::env::var("GYUMU_PROJECT_ROOT").ok().map(PathBuf::from))
        .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")));
    let data_dir = cli.data_dir.as_deref();

    if let Commands::Ui {
        host,
        port,
        open,
        stop,
        ephemeral,
    } = &cli.command
    {
        return if *stop {
            crate::ui::stop(&project_root, data_dir)
        } else {
            crate::ui::serve(&project_root, data_dir, host, *port, *open, *ephemeral)
        };
    }

    if let Commands::Init { context_backend } = cli.command {
        let rt =
            GyumuRuntime::init_with_backend(&project_root, data_dir, context_backend.as_deref())?;
        println!(
            "Initialized GYUMU project '{}' (id: {}, socket: {})",
            rt.config.project_name, rt.config.paths.project_id, rt.config.paths.tmux_socket
        );
        return Ok(());
    }

    if matches!(
        cli.command,
        Commands::Status {
            workspace: true,
            ..
        }
    ) {
        let status = crate::ui::workspace_status(&project_root, data_dir)?;
        println!("{}", serde_json::to_string_pretty(&status)?);
        return Ok(());
    }
    if let Commands::Reply { message } = &cli.command {
        if message.trim().is_empty() {
            return Err(GyumuError::InvalidArgument("reply message is empty".into()));
        }
        let payload = crate::ui::encode_base64(message.as_bytes());
        let terminal = if cfg!(windows) { "CONOUT$" } else { "/dev/tty" };
        let mut terminal = std::fs::OpenOptions::new().write(true).open(terminal)?;
        write!(terminal, "\x1b]7577;msg={payload}\x07")?;
        return Ok(());
    }

    let rt = GyumuRuntime::open(&project_root, data_dir)?;

    match cli.command {
        Commands::Init { .. }
        | Commands::Ui { .. }
        | Commands::Reply { .. }
        | Commands::Update { .. } => unreachable!(),
        Commands::Doctor { json: as_json } => {
            let report = rt.doctor()?;
            if as_json {
                println!("{}", serde_json::to_string_pretty(&report)?);
            } else {
                println!(
                    "GYUMU Doctor — Project: {} ({})",
                    report.project_name, report.project_id
                );
                println!("Context backend: {}", report.context_backend);
                println!(
                    "External instructions ({}):",
                    report.external_instructions.len()
                );
                for file in &report.external_instructions {
                    println!(
                        "  - {} / {}: {} ({} bytes)",
                        file.scope,
                        file.provider_hint,
                        file.path.display(),
                        file.size_bytes
                    );
                }
                println!(
                    "Terminal: {} available={} version={} osc7501_passthrough={} osc7577_passthrough={}",
                    report.terminal.backend,
                    report.terminal.available,
                    report.terminal.version.as_deref().unwrap_or("none"),
                    report.terminal.supports_osc7501_passthrough,
                    report.terminal.supports_osc7577_passthrough
                );
                println!(
                    "Environment: {} pid_verify={} git_worktree={} kernel_isolation={}",
                    report.environment.kind,
                    report.environment.process_identity_verification,
                    report.environment.git_worktree_available,
                    report.environment.kernel_isolation
                );
                println!("Providers:");
                for p in &report.providers {
                    let warn = p
                        .cross_os_warning
                        .as_deref()
                        .map(|w| format!(" [WARN: {w}]"))
                        .unwrap_or_default();
                    println!(
                        "  - {:<6} available={:<5} ver={:<18} path={}{}",
                        p.provider,
                        p.available,
                        p.version.as_deref().unwrap_or("none"),
                        p.binary_path.as_deref().unwrap_or("not found"),
                        warn
                    );
                }
            }
        }
        Commands::Profile { action } => match action {
            ProfileAction::List => {
                for p in rt.profiles.list()? {
                    println!("{p}");
                }
            }
            ProfileAction::Show { name } => {
                let id = ProfileId::parse(name)?;
                let prof = rt.profiles.load(&id)?;
                println!("{}", serde_json::to_string_pretty(&prof)?);
            }
        },
        Commands::Start {
            provider,
            profile,
            scope,
            label,
            workdir,
            detach,
            allow_shared_workdir,
            operation_id,
            context,
            context_ref,
            json: as_json,
        } => {
            let initial_prompt = resolve_inline_context(context)?;
            let req = StartLlmRequest {
                operation_id: operation_id.map(OperationId::parse).transpose()?,
                provider: provider.as_deref().map(ProviderKind::parse).transpose()?,
                profile: profile.map(ProfileId::parse).transpose()?,
                work_scope: scope.map(WorkScopeId::parse).transpose()?,
                label,
                workdir,
                detach,
                auto_launched: false,
                allow_shared_workdir,
                initial_prompt,
                initial_work: None,
                context_ref,
                context_refs: Vec::new(),
            };
            let res = rt.start_llm(req, None)?;
            if as_json {
                println!("{}", serde_json::to_string_pretty(&res)?);
            } else {
                println!(
                    "Started {} (gen {}, provider {}, scope {}, tmux {}:{})",
                    res.individual_id,
                    res.generation,
                    res.provider,
                    res.work_scope,
                    res.tmux_socket,
                    res.tmux_session
                );
            }
            if !detach {
                rt.attach(&res.individual_id, false, false)?;
            }
        }
        Commands::Shell { action } => match action {
            ShellAction::Start {
                cmd,
                scope,
                label,
                workdir,
                shell,
                operation_id,
                json: as_json,
            } => {
                let caller = resolve_optional_caller(&rt, None)?;
                let inherited_scope = match scope {
                    Some(s) => Some(WorkScopeId::parse(s)?),
                    None => std::env::var("GYUMU_WORK_SCOPE")
                        .ok()
                        .and_then(|s| WorkScopeId::parse(s).ok()),
                };
                let req = StartShellRequest {
                    operation_id: operation_id.map(OperationId::parse).transpose()?,
                    work_scope: inherited_scope,
                    label,
                    workdir,
                    shell,
                    command: cmd,
                };
                let res = rt.start_shell(req, caller.as_ref().map(IndividualId::as_str))?;
                if as_json {
                    println!("{}", serde_json::to_string_pretty(&res)?);
                } else {
                    println!(
                        "Started shell session {} (scope {}, pid {}, pane {})",
                        res.individual_id, res.work_scope, res.pid, res.shell_pane_id
                    );
                }
            }
            ShellAction::Peek { id, lines } => {
                let ind_id = IndividualId::parse(id)?;
                println!("{}", rt.peek(&ind_id, true, lines)?);
            }
            ShellAction::Send { id, text, no_enter } => {
                let ind_id = IndividualId::parse(id)?;
                rt.send_terminal_input(&ind_id, true, &text, !no_enter)?;
            }
            ShellAction::Wait {
                id,
                timeout,
                lines,
                json: as_json,
            } => {
                let ind_id = IndividualId::parse(id)?;
                let res = rt.wait_shell(&ind_id, timeout, lines)?;
                if as_json {
                    println!("{}", serde_json::to_string_pretty(&res)?);
                } else {
                    println!(
                        "{}: finished={} state={} exit={:?}",
                        res.individual_id, res.finished, res.runtime_state, res.exit_status
                    );
                    if !res.output_tail.is_empty() {
                        println!("---\n{}", res.output_tail);
                    }
                }
            }
            ShellAction::Stop { id } => {
                let ind_id = IndividualId::parse(id)?;
                match rt.stop_ai(&ind_id)? {
                    RuntimeState::Exited => println!("Stopped shell session {ind_id}"),
                    state => println!("Stop unconfirmed for shell session {ind_id} ({state})"),
                }
            }
            ShellAction::Close { id } => {
                let ind_id = IndividualId::parse(id)?;
                rt.close_shell(&ind_id)?;
                println!("Closed shell pane for {ind_id}");
            }
        },
        Commands::Status { json: as_json, .. }
        | Commands::Ps { json: as_json }
        | Commands::Sessions { json: as_json } => {
            let rows = rt.list_sessions()?;
            if as_json {
                println!("{}", serde_json::to_string_pretty(&rows)?);
            } else {
                println!("GYUMU / Project: {}\n", rt.config.project_name);
                println!(
                    "{:<10} {:<5} {:<4} {:<8} {:<9} {:<16} {:<14} {:<8}",
                    "ID", "KIND", "GEN", "PROVIDER", "RUNTIME", "WORK", "SCOPE", "ATTACHED"
                );
                for r in &rows {
                    let work_col = r
                        .work_state
                        .map(|ws| format!("{}:{}", r.work_backend, ws))
                        .unwrap_or_else(|| r.work_backend.clone());
                    println!(
                        "{:<10} {:<5} {:<4} {:<8} {:<9} {:<16} {:<14} {:<8}",
                        r.id.as_str(),
                        r.kind.as_str(),
                        r.generation,
                        r.provider.as_str(),
                        r.effective_state.as_str(),
                        work_col,
                        r.work_scope.as_str(),
                        if r.attached { "yes" } else { "no" }
                    );
                }
                let active_llm = rows
                    .iter()
                    .filter(|r| {
                        r.kind == crate::core::SessionKind::Llm && r.effective_state.is_active()
                    })
                    .count();
                let active_sh = rows
                    .iter()
                    .filter(|r| {
                        r.kind == crate::core::SessionKind::Shell && r.effective_state.is_active()
                    })
                    .count();
                println!(
                    "\nActive LLM: {active_llm} | Active Shell: {active_sh} | Total: {}",
                    rows.len()
                );
            }
        }
        Commands::Inspect { id, json: as_json } => {
            let ind_id = IndividualId::parse(id)?;
            let rep = rt.inspect(&ind_id)?;
            if as_json {
                println!("{}", serde_json::to_string_pretty(&rep)?);
            } else {
                println!("{}", serde_json::to_string_pretty(&rep)?);
            }
        }
        Commands::Peek { id, shell, lines } => {
            let ind_id = IndividualId::parse(id)?;
            println!("{}", rt.peek(&ind_id, shell, lines)?);
        }
        Commands::Attach {
            id,
            shell,
            read_only,
        } => {
            let ind_id = IndividualId::parse(id)?;
            rt.attach(&ind_id, shell, read_only)?;
        }
        Commands::Detach { id } => {
            let parsed = id.map(IndividualId::parse).transpose()?;
            rt.detach(parsed.as_ref())?;
            println!("Detached.");
        }
        Commands::Switch {
            id,
            shell,
            read_only,
        } => {
            let ind_id = IndividualId::parse(id)?;
            rt.switch(&ind_id, shell, read_only)?;
        }
        Commands::Send {
            id,
            text,
            shell,
            no_enter,
        } => {
            let ind_id = IndividualId::parse(id)?;
            rt.send_terminal_input(&ind_id, shell, &text, !no_enter)?;
        }
        Commands::Msg { action } => match action {
            MsgAction::Send(args) => {
                let from = match args.from.as_deref() {
                    Some(from) if from != "self" => from.to_owned(),
                    _ => resolve_optional_caller(&rt, args.from)?
                        .map(|id| id.to_string())
                        .or_else(|| std::env::var("GYUMU_SESSION_ID").ok())
                        .unwrap_or_else(|| "operator".to_string()),
                };
                let to = args.to.map(IndividualId::parse).transpose()?;
                let scope = match args.scope {
                    Some(s) => Some(WorkScopeId::parse(s)?),
                    None => std::env::var("GYUMU_WORK_SCOPE")
                        .ok()
                        .and_then(|s| WorkScopeId::parse(s).ok()),
                };
                let msg = rt.send_message(
                    &from,
                    to.as_ref(),
                    scope,
                    &args.kind,
                    &args.body,
                    args.deliver,
                )?;
                if args.json {
                    println!("{}", serde_json::to_string_pretty(&msg)?);
                } else {
                    println!(
                        "Sent {} ({} -> {}, scope {})",
                        msg.id,
                        msg.from_session,
                        msg.to_session.as_deref().unwrap_or("*"),
                        msg.work_scope
                    );
                }
            }
            MsgAction::List {
                scope,
                for_session,
                unread,
                mark_read,
                limit,
                json: as_json,
            } => {
                let scope_id = scope.map(WorkScopeId::parse).transpose()?;
                let target = match for_session.as_deref() {
                    Some(id) if id != "self" => for_session,
                    _ => resolve_optional_caller(&rt, for_session)?.map(|id| id.to_string()),
                };
                let msgs = rt.list_messages(
                    scope_id.as_ref(),
                    target.as_deref(),
                    unread,
                    mark_read,
                    limit,
                )?;
                if as_json {
                    println!("{}", serde_json::to_string_pretty(&msgs)?);
                } else {
                    for m in &msgs {
                        println!(
                            "[{}] {} ({} -> {} | {}): {}",
                            m.created_at.format("%H:%M:%S"),
                            m.id,
                            m.from_session,
                            m.to_session.as_deref().unwrap_or("*"),
                            m.kind,
                            m.body
                        );
                    }
                }
            }
        },
        Commands::Stop { id } => {
            let ind_id = IndividualId::parse(id)?;
            match rt.stop_ai(&ind_id)? {
                RuntimeState::Exited => {
                    println!("Stopped {ind_id} (user shell preserved if present).")
                }
                state => println!("Stop unconfirmed for {ind_id} ({state})"),
            }
        }
        Commands::Recover { id, json: as_json } => {
            let ind_id = IndividualId::parse(id)?;
            let rep = rt.recover(&ind_id)?;
            if as_json {
                println!("{}", serde_json::to_string_pretty(&rep)?);
            } else {
                println!(
                    "Recovered {}: {} -> {} (terminal_alive={})",
                    rep.individual_id, rep.previous_state, rep.observed_state, rep.terminal_alive
                );
                for n in &rep.notes {
                    println!("  - {n}");
                }
            }
        }
        Commands::Terminal { action } => match action {
            TerminalAction::Close { id } => {
                let ind_id = IndividualId::parse(id)?;
                rt.close_terminal(&ind_id)?;
                println!("Closed terminal session for {ind_id}.");
            }
        },
        Commands::Gc { dry_run } => {
            let paths = rt.gc(dry_run)?;
            for p in &paths {
                println!(
                    "{} {}",
                    if dry_run { "[dry-run]" } else { "[removed]" },
                    p.display()
                );
            }
            if paths.is_empty() {
                println!("Nothing to clean up.");
            }
        }

        // ---- AI Self-Management ----
        Commands::SelfInfo {
            bind_provider_session,
            json: as_json,
        } => {
            let caller = rt.resolve_caller_from_env(false)?;
            // Proposal 5: Bind provider_session_id if passed or discovered via ANTIGRAVITY_CONVERSATION_ID.
            let discovered =
                bind_provider_session.or_else(|| std::env::var("ANTIGRAVITY_CONVERSATION_ID").ok());
            if let Some(psid) = discovered {
                rt.store.bind_provider_session_id(
                    &caller.individual_id,
                    caller.generation,
                    &psid,
                )?;
            }
            let rep = rt.inspect(&caller.individual_id)?;
            if as_json {
                println!("{}", serde_json::to_string_pretty(&rep)?);
            } else {
                println!(
                    "Individual: {} | Gen: {} | Profile: {} | Scope: {} | State: {}",
                    rep.individual.id,
                    rep.generation.number,
                    rep.individual.profile_id,
                    rep.individual.work_scope,
                    rep.effective_state
                );
            }
        }
        Commands::Split {
            spec,
            id,
            json: as_json,
        } => {
            let caller = resolve_optional_caller(&rt, id)?;
            let req: SplitRequest = serde_json::from_str(&fs::read_to_string(&spec)?)?;
            let res = rt.split(caller.as_ref(), req)?;
            if as_json {
                println!("{}", serde_json::to_string_pretty(&res)?);
            } else {
                println!(
                    "Split spawned independent session {} (scope {}, profile {})",
                    res.individual_id, res.work_scope, res.profile_id
                );
            }
        }
        Commands::Rebirth {
            spec,
            sync,
            id,
            json: as_json,
        } => {
            let ind_id = resolve_target_individual(&rt, id)?;
            let req: RebirthRequest = serde_json::from_str(&fs::read_to_string(&spec)?)?;
            // Proposal 2: Default to detached two-stage async handoff when called from inside AI.
            let async_handoff = !sync;
            let res = rt.request_rebirth(&ind_id, req, async_handoff)?;
            if as_json {
                println!("{}", serde_json::to_string_pretty(&res)?);
            } else {
                println!(
                    "Rebirth {}: {} gen {} -> {} (op: {}). Stop issuing tool calls.",
                    res.status,
                    res.individual_id,
                    res.previous_generation,
                    res.new_generation,
                    res.operation_id
                );
            }
        }
        Commands::Clear {
            reason,
            summary,
            next_step,
            operation_id,
            sync,
            id,
            json: as_json,
        } => clear_context(
            &rt,
            id,
            reason,
            summary,
            next_step,
            operation_id,
            sync,
            as_json,
        )?,
        Commands::Slots { action } => run_slots(&rt, action)?,
        Commands::Verify { action } => run_verify(&rt, action)?,
        Commands::InternalTransition { operation_id } => {
            let op_id = OperationId::parse(operation_id)?;
            // Small grace period so parent AI process sees the rebirth acceptance response.
            std::thread::sleep(Duration::from_millis(250));
            let _ = rt.execute_rebirth_transition(&op_id, Duration::from_secs(10))?;
        }
        Commands::InternalOsc7501Relay { .. } => unreachable!(),
    }

    Ok(())
}

fn run_slots(rt: &GyumuRuntime, action: SlotsAction) -> Result<()> {
    match action {
        SlotsAction::Doctor { json: as_json } => {
            let report = rt.slots_doctor()?;
            if as_json {
                println!("{}", serde_json::to_string_pretty(&report)?);
            } else {
                println!(
                    "{} available={} compatible={} pending={}",
                    report.backend, report.available, report.compatible, report.pending
                );
                for warning in report.warnings {
                    println!("Warning: {warning}");
                }
                if let Some(error) = report.error {
                    println!("{error}");
                }
            }
        }
        SlotsAction::List { id, json: as_json } => {
            let id = resolve_target_individual(rt, id)?;
            let slots = rt.list_slots(&id)?;
            if as_json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&json!({ "individual_id": id, "slots": slots }))?
                );
            } else {
                for item in slots {
                    println!(
                        "{:?} {} {}",
                        item.kind,
                        item.state,
                        item.references.join(", ")
                    );
                    if let Some(error) = item.error {
                        println!("  {error}");
                    }
                }
            }
        }
        SlotsAction::Sync { json: as_json } => {
            let report = rt.slots_sync()?;
            if as_json {
                println!("{}", serde_json::to_string_pretty(&report)?);
            } else {
                println!(
                    "Synced {} operation(s), {} still pending",
                    report.synced.len(),
                    report.still_pending.len()
                );
                for error in report.errors {
                    println!("{error}");
                }
            }
        }
        SlotsAction::Soul {
            action:
                SoulAction::Show {
                    profile,
                    json: as_json,
                },
        } => {
            let profile = match profile {
                Some(profile) => ProfileId::parse(profile)?,
                None => match resolve_optional_caller(rt, None)? {
                    Some(id) => {
                        rt.store
                            .get_individual(&id)?
                            .ok_or_else(|| GyumuError::NotFound(format!("individual '{id}'")))?
                            .profile_id
                    }
                    None => ProfileId::default_profile(),
                },
            };
            let soul = rt.show_soul(&profile)?;
            if as_json {
                println!("{}", serde_json::to_string_pretty(&soul)?);
            } else {
                println!("{}", soul.content);
            }
        }
        SlotsAction::Memory { action } => match action {
            MemoryAction::Propose {
                file,
                json: as_json,
            } => {
                let req: ProposeMemoryRequest = serde_json::from_str(&fs::read_to_string(&file)?)?;
                let res = rt.memory.propose(req)?;
                if as_json {
                    println!("{}", serde_json::to_string_pretty(&res)?);
                } else {
                    println!(
                        "Proposed candidate {} (scope={}, kind={})",
                        res.record.id, res.record.scope, res.record.kind
                    );
                    for w in &res.conflict_warnings {
                        println!("  [WARN] {w}");
                    }
                }
            }
            MemoryAction::Search {
                query,
                scope,
                tag,
                limit,
                json: as_json,
            } => {
                let recs = rt.memory.search(&query, scope.as_deref(), &tag, limit)?;
                if as_json {
                    println!("{}", serde_json::to_string_pretty(&recs)?);
                } else {
                    for r in &recs {
                        println!("{} [{}] ({}): {}", r.id, r.scope, r.kind, r.content);
                    }
                }
            }
            MemoryAction::List {
                scope,
                status,
                json: as_json,
            } => {
                let st = status.as_deref().map(MemoryStatus::parse).transpose()?;
                let recs = rt.memory.list(scope.as_deref(), st)?;
                if as_json {
                    println!("{}", serde_json::to_string_pretty(&recs)?);
                } else {
                    for r in &recs {
                        println!(
                            "{} {:<10} [{}] ({}): {}",
                            r.id,
                            r.status.as_str(),
                            r.scope,
                            r.kind,
                            r.content
                        );
                    }
                }
            }
            MemoryAction::Show { id, json: as_json } => {
                let rec = rt
                    .memory
                    .get(&id)?
                    .ok_or_else(|| GyumuError::NotFound(format!("memory '{id}'")))?;
                if as_json {
                    println!("{}", serde_json::to_string_pretty(&rec)?);
                } else {
                    println!("{}", serde_json::to_string_pretty(&rec)?);
                }
            }
            MemoryAction::Approve {
                id,
                approver,
                supersedes,
                json: as_json,
            } => {
                let rec = rt.memory.approve(&id, &approver, supersedes.as_deref())?;
                if as_json {
                    println!("{}", serde_json::to_string_pretty(&rec)?);
                } else {
                    println!("Approved {} (MEMORY.md index updated).", rec.id);
                }
            }
            MemoryAction::Reject { id, reason } => {
                let rec = rt.memory.reject(&id, reason.as_deref())?;
                println!("Rejected {}.", rec.id);
            }
            MemoryAction::Revoke { id, reason } => {
                let rec = rt.memory.revoke(&id, &reason)?;
                println!("Revoked {} (MEMORY.md index updated).", rec.id);
            }
            MemoryAction::Audit { json: as_json } => {
                let rep = rt.memory.audit()?;
                if as_json {
                    println!("{}", serde_json::to_string_pretty(&rep)?);
                } else {
                    println!("{}", serde_json::to_string_pretty(&rep)?);
                }
            }
        },
        SlotsAction::Context { action } => match action {
            ContextAction::Inspect { id, json: as_json } => {
                let id = resolve_target_individual(rt, id)?;
                let context = rt.inspect_context(&id)?;
                let individual = rt
                    .store
                    .get_individual(&id)?
                    .ok_or_else(|| GyumuError::NotFound(format!("individual '{id}'")))?;
                let path = rt
                    .config
                    .paths
                    .generation_dir(id.as_str(), individual.current_generation)
                    .join("manifest.json");
                let manifest: Option<serde_json::Value> = if path.is_file() {
                    Some(serde_json::from_str(&fs::read_to_string(path)?)?)
                } else {
                    None
                };
                if !as_json {
                    println!("Context for {id}");
                }
                println!(
                    "{}",
                    serde_json::to_string_pretty(
                        &json!({ "context": context, "manifest": manifest })
                    )?
                );
            }
            ContextAction::Bind {
                individual_id,
                reference,
                json: as_json,
            } => {
                let id = IndividualId::parse(individual_id)?;
                let context = rt.bind_context(&id, &reference)?;
                if as_json {
                    println!("{}", serde_json::to_string_pretty(&context)?);
                } else {
                    println!("Bound {id} to {}", context.reference.reference);
                }
            }
            ContextAction::Discard {
                reason,
                summary,
                next_step,
                sync,
                id,
                json: as_json,
            } => clear_context(rt, id, reason, summary, next_step, None, sync, as_json)?,
            ContextAction::Set {
                file,
                operation_id,
                id,
                json: as_json,
            } => {
                let ind_id = resolve_target_individual(rt, id)?;
                let raw = fs::read_to_string(&file)?;
                let mut v: serde_json::Value = serde_json::from_str(&raw)?;
                if v.get("work_scope").is_none() {
                    let scope = rt
                        .store
                        .get_individual(&ind_id)?
                        .map(|i| i.work_scope.as_str().to_string())
                        .unwrap_or_else(|| WorkScopeId::generate().as_str().to_string());
                    v["work_scope"] = json!(scope);
                }
                let req: SetWorkRequest = serde_json::from_value(v)?;
                let op = operation_id.map(OperationId::parse).transpose()?;
                let wref = rt.set_context(&ind_id, req, op)?;
                if as_json {
                    println!("{}", serde_json::to_string_pretty(&wref)?);
                } else {
                    println!("Work registered: {}:{}", wref.backend, wref.reference);
                }
            }
            ContextAction::Collect {
                scope,
                json: as_json,
            } => {
                let scope_id = WorkScopeId::parse(scope)?;
                let col = rt.collect_scope(&scope_id)?;
                if as_json {
                    println!("{}", serde_json::to_string_pretty(&col)?);
                } else {
                    println!(
                        "Scope {}: {} work(s), {} session(s), {} message(s)",
                        col.work_scope,
                        col.works.len(),
                        col.sessions.len(),
                        col.messages.len()
                    );
                    println!("{}", serde_json::to_string_pretty(&col)?);
                }
            }
            ContextAction::Retain {
                file,
                operation_id,
                id,
            } => {
                let ind_id = resolve_target_individual(rt, id)?;
                let cp: Checkpoint = serde_json::from_str(&fs::read_to_string(&file)?)?;
                let op = operation_id.map(OperationId::parse).transpose()?;
                rt.retain_context(&ind_id, cp, op)?;
                println!("Checkpoint saved for {ind_id}.");
            }
            ContextAction::Finish { evidence, id } => {
                let ind_id = resolve_target_individual(rt, id)?;
                let req: FinishRequest = serde_json::from_str(&fs::read_to_string(&evidence)?)?;
                rt.finish_context(&ind_id, req)?;
                println!("Work finished with evidence for {ind_id}.");
            }
            ContextAction::Block {
                reason_file,
                unblock,
                operation_id,
                id,
            } => {
                let ind_id = resolve_target_individual(rt, id)?;
                let reason = fs::read_to_string(&reason_file)?.trim().to_string();
                let req = BlockRequest {
                    operation_id: operation_id.map(OperationId::parse).transpose()?,
                    reason,
                    unblock_condition: unblock,
                    block: None,
                };
                rt.block_context(&ind_id, req)?;
                println!("Marked work as Blocked for {ind_id}.");
            }
        },
    }
    Ok(())
}

fn run_verify(rt: &GyumuRuntime, action: VerifyAction) -> Result<()> {
    match action {
        VerifyAction::Begin {
            id,
            paths,
            instruction,
            expected,
            specs,
            artifacts,
            json: as_json,
        } => {
            let impl_id = resolve_target_individual(rt, id)?;
            let res = rt.verify_begin(VerifyBeginRequest {
                implementer_id: impl_id,
                scope_paths: paths,
                instruction_file: instruction,
                instruction_text: None,
                expected_file: expected,
                spec_files: specs,
                artifact_paths: artifacts,
                workdir_override: None,
            })?;
            if as_json {
                println!("{}", serde_json::to_string_pretty(&res)?);
            } else {
                println!("{}", res.verify_id);
            }
        }
        VerifyAction::Amend {
            verify_id,
            instruction,
            expected,
            supersedes,
            paths,
            specs,
            json: as_json,
        } => {
            let res = rt.verify_amend(VerifyAmendRequest {
                verify_id,
                instruction_file: Some(instruction),
                instruction_text: None,
                expected_file: expected,
                supersede_ids: supersedes,
                scope_paths: paths,
                spec_files: specs,
            })?;
            if as_json {
                println!("{}", serde_json::to_string_pretty(&res)?);
            } else {
                println!(
                    "Amended {} ({}): active_expected={}, superseded={}",
                    res.verify_id,
                    res.amendment_id,
                    res.active_expected,
                    res.superseded.len()
                );
            }
        }
        VerifyAction::Collect {
            verify_id,
            artifacts,
            json: as_json,
        } => {
            let res = rt.verify_collect(&verify_id, &artifacts)?;
            if as_json {
                println!("{}", serde_json::to_string_pretty(&res)?);
            } else {
                println!(
                    "Collected {} (snapshot={}, diffs={}, artifacts={}, unverified={})",
                    res.verify_id, res.snapshot_hash, res.diffs, res.artifacts, res.unverified
                );
            }
        }
        VerifyAction::Review {
            verify_id,
            provider,
            profile,
            proposals,
            wait,
            timeout,
            keep_reviewer,
            json: as_json,
        } => {
            let proposals: Vec<ProposalItem> = match proposals {
                Some(path) => serde_json::from_str(&fs::read_to_string(&path)?)?,
                None => Vec::new(),
            };
            let res = rt.verify_review(VerifyReviewRequest {
                verify_id,
                provider: provider.as_deref().map(ProviderKind::parse).transpose()?,
                profile: profile.map(ProfileId::parse).transpose()?,
                proposals,
                wait,
                timeout_secs: timeout,
                keep_reviewer,
            })?;
            if as_json {
                println!("{}", serde_json::to_string_pretty(&res)?);
            } else {
                println!(
                    "Verification {}: status={} reviewer={}",
                    res.verify_id,
                    res.status.as_str(),
                    res.reviewer_id
                );
                if let Some(md) = &res.report_markdown {
                    print!("{md}");
                }
            }
        }
        VerifyAction::Submit {
            verify_id,
            review,
            allow_operator_review,
            reviewer_label,
            format,
            json: as_json,
        } => {
            let caller = rt.resolve_caller_from_env(true).ok();
            let res = rt.verify_submit(VerifySubmitRequest {
                verify_id,
                review_file: review,
                caller_individual_id: caller.as_ref().map(|c| c.individual_id.clone()),
                caller_generation: caller.as_ref().map(|c| c.generation),
                allow_operator_review,
                operator_label: reviewer_label,
            })?;
            if as_json {
                println!("{}", serde_json::to_string_pretty(&res)?);
            } else if format == "json" {
                print!("{}", render_verification_report_json(&res.report)?);
            } else if format == "delta" {
                print!("{}", verify_report::render_delta_markdown(&res.report));
            } else {
                print!("{}", res.report_markdown);
            }
            if !res.passed {
                return Err(GyumuError::Conflict(format!(
                    "verification '{}' did not pass (status={})",
                    res.verify_id,
                    res.status.as_str()
                )));
            }
        }
        VerifyAction::Wait {
            verify_id,
            timeout,
            keep_reviewer,
            json: as_json,
        } => {
            let res = rt.verify_wait(&verify_id, timeout, keep_reviewer)?;
            if as_json {
                println!("{}", serde_json::to_string_pretty(&res)?);
            } else {
                println!(
                    "Verification {}: status={} timed_out={}",
                    res.verify_id,
                    res.status.as_str(),
                    res.timed_out
                );
                if let Some(md) = &res.report_markdown {
                    print!("{md}");
                }
            }
        }
        VerifyAction::Show {
            verify_id,
            format,
            json: as_json,
        } => {
            let res = rt.verify_show(&verify_id)?;
            if as_json {
                println!("{}", serde_json::to_string_pretty(&res)?);
            } else if format == "json"
                && let Some(report) = &res.report
            {
                print!("{}", render_verification_report_json(report)?);
            } else if format == "delta"
                && let Some(report) = &res.report
            {
                print!("{}", verify_report::render_delta_markdown(report));
            } else if let Some(md) = &res.report_markdown {
                print!("{md}");
            } else {
                println!(
                    "Verification {}: status={} live_stale={:?} bundle={}",
                    res.row.verify_id,
                    res.row.status.as_str(),
                    res.live_stale,
                    res.row.bundle_path
                );
            }
        }
        VerifyAction::Cancel { verify_id, reason } => {
            rt.verify_cancel(&verify_id, reason.as_deref())?;
            println!("Canceled verification {verify_id}.");
        }
    }
    Ok(())
}

fn clear_context(
    rt: &GyumuRuntime,
    id: Option<String>,
    reason: String,
    summary: Option<String>,
    next_step: Option<String>,
    operation_id: Option<String>,
    sync: bool,
    as_json: bool,
) -> Result<()> {
    let ind_id = resolve_target_individual(rt, id)?;
    let checkpoint = if summary.is_some() || next_step.is_some() {
        Some(Checkpoint {
            summary: summary.unwrap_or_else(|| reason.clone()),
            next_step,
            artifact_refs: Vec::new(),
        })
    } else {
        None
    };
    let req = RebirthRequest {
        operation_id: operation_id.map(OperationId::parse).transpose()?,
        reason,
        provider: None,
        checkpoint,
        context_refs: Vec::new(),
        clear_only: true,
    };
    let res = rt.request_rebirth(&ind_id, req, !sync)?;
    if as_json {
        println!("{}", serde_json::to_string_pretty(&res)?);
    } else {
        println!(
            "Clear/Rebirth {}: {} gen {} -> {} (op: {})",
            res.status,
            res.individual_id,
            res.previous_generation,
            res.new_generation,
            res.operation_id
        );
    }

    Ok(())
}

fn resolve_target_individual(
    rt: &GyumuRuntime,
    explicit_id: Option<String>,
) -> Result<IndividualId> {
    match explicit_id.as_deref() {
        Some(id) if id != "self" => IndividualId::parse(id),
        _ => Ok(rt.resolve_caller_from_env(false)?.individual_id),
    }
}

fn resolve_optional_caller(
    rt: &GyumuRuntime,
    explicit_id: Option<String>,
) -> Result<Option<IndividualId>> {
    if explicit_id.is_some()
        || [
            "GYUMU_LEASE_TOKEN",
            "GYUMU_INDIVIDUAL_ID",
            "GYUMU_GENERATION",
        ]
        .iter()
        .any(|key| std::env::var_os(key).is_some())
    {
        return Ok(Some(resolve_target_individual(rt, explicit_id)?));
    }
    Ok(None)
}

fn resolve_inline_context(raw: Option<String>) -> Result<Option<String>> {
    resolve_inline_context_from_reader(raw, io::stdin())
}

fn resolve_inline_context_from_reader<R: Read>(
    raw: Option<String>,
    reader: R,
) -> Result<Option<String>> {
    let Some(value) = raw else {
        return Ok(None);
    };
    let text = if value == "-" {
        const MAX_CONTEXT_BYTES: usize = 256 * 1024;
        let mut bytes = Vec::new();
        reader
            .take((MAX_CONTEXT_BYTES + 1) as u64)
            .read_to_end(&mut bytes)?;
        if bytes.len() > MAX_CONTEXT_BYTES {
            return Err(GyumuError::InvalidArgument(
                "--context stdin exceeds 256 KiB".into(),
            ));
        }
        String::from_utf8(bytes).map_err(|_| {
            GyumuError::InvalidArgument("--context stdin must be valid UTF-8".into())
        })?
    } else {
        value
    };
    if text.contains('\0') {
        return Err(GyumuError::InvalidArgument(
            "--context must not contain NUL bytes".into(),
        ));
    }
    if text.trim().is_empty() {
        return Err(GyumuError::InvalidArgument(
            "--context must not be empty".to_string(),
        ));
    }
    Ok(Some(text))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[test]
    fn start_parses_profile_and_inline_context_without_provider() {
        let cli = Cli::try_parse_from([
            "gyumu",
            "start",
            "--detach",
            "--profile",
            "abc",
            "--context",
            "あいうえお",
        ])
        .unwrap();
        match cli.command {
            Commands::Start {
                provider,
                profile,
                detach,
                context,
                ..
            } => {
                assert!(provider.is_none());
                assert_eq!(profile.as_deref(), Some("abc"));
                assert!(detach);
                assert_eq!(context.as_deref(), Some("あいうえお"));
            }
            other => panic!("unexpected command: {other:?}"),
        }
    }

    #[test]
    fn inline_context_supports_literal_stdin_and_rejects_blank() {
        assert_eq!(
            resolve_inline_context_from_reader(None, Cursor::new("")).unwrap(),
            None
        );
        assert_eq!(
            resolve_inline_context_from_reader(Some("あいうえお".into()), Cursor::new("")).unwrap(),
            Some("あいうえお".into())
        );
        assert_eq!(
            resolve_inline_context_from_reader(Some("-".into()), Cursor::new("line1\nline2\n"))
                .unwrap(),
            Some("line1\nline2\n".into())
        );
        assert!(resolve_inline_context_from_reader(Some("   ".into()), Cursor::new("")).is_err());
        assert!(
            resolve_inline_context_from_reader(Some("-".into()), Cursor::new(" \n\t ")).is_err()
        );
    }

    #[test]
    fn stdin_context_checks_byte_limit_and_nul() {
        let read = |bytes: &[u8]| resolve_inline_context_from_reader(Some("-".into()), bytes);
        let mut content = vec![b'a'; 256 * 1024];
        assert_eq!(read(&content).unwrap().unwrap().len(), content.len());
        content.push(b'a');
        assert!(read(&content).unwrap_err().to_string().contains("256 KiB"));
        let multibyte = "あ".repeat(90_000);
        assert!(read(multibyte.as_bytes()).is_err());
        assert!(
            read(b"hello\0world")
                .unwrap_err()
                .to_string()
                .contains("NUL")
        );
        assert!(read(&[0xff]).is_err());
    }
}
