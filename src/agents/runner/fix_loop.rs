//! Shared validator/fix-loop driver: one `LLM turn → tool dispatch → verdict`
//! loop behind the validator pass, the plan audit and the specialist streaming
//! turn. Abort, cancellation and hard LLM/backend errors yield `Err` (strict
//! failure), never `Ok(false, …)`: a cancelled run records no verdict and must
//! not be read as an authoritative rejection.
//!
//! One run is bounded twice: an iteration cap ([`MAX_FIX_LOOP_ROUNDS`]) and a
//! wall-clock deadline enforced by the crate's [`TurnWatchdog`] /
//! [`DeadlineKind`] machinery. The idle window is the crate's fixed turn
//! watchdog ([`FIX_LOOP_IDLE_LIMIT_SECS`] = [`TURN_WATCHDOG_SECS`], deliberately
//! not configurable) and the absolute hard cap is **derived from the effective
//! Manager turn cap** (`manager_turn_hard_cap_secs`) by
//! [`resolve_fix_loop_hard_cap_secs`], floored at [`FIX_LOOP_HARD_CAP_SECS`]: a
//! raised Manager cap lengthens the loop instead of silently truncating it, and a
//! lowered one is never outlived. At the configured floor the two bounds meet:
//! the resolved hard cap (599 s) sits just below the 600 s idle window, and
//! [`crate::manager::r#loop::TurnWatchdog::expired_at`] evaluates the hard cap
//! **before** the idle bound, so a run that is both idle and over-cap is reported
//! as [`DeadlineKind::HardCap`] ("turn deadline") and the idle watchdog can never
//! win there. That floor is the configurable minimum
//! ([`crate::config::MIN_MANAGER_TURN_HARD_CAP_SECS`] = 600 s), so the shadowing
//! is reachable only with the smallest allowed Manager cap. The idle window is
//! fed by observable progress (a completed tool call, an injected steering
//! notice). The Manager turn bound [`crate::manager::r#loop::MAX_TURNS`] does not
//! count these inner rounds.
//! Hitting either bound returns
//! [`FixLoopResult::Exhausted`] with an explicit reason — never a silent success.
//! Fail closed on a missing verdict: after the three verdict reminders, a
//! validator that never called `leave_verdict` gets `approved = false` with a
//! "no verdict recorded" reason, the deliverable fails and its plan line stays
//! unchecked.
//!
//! Concurrency metering (design §4): every LLM turn this driver issues is re-metered
//! as [`pool::CallClass::Validator`] by [`fix_loop_call_context`], against the pool
//! of the **auditor's** resolved `(backend_url, model)` pair. Nothing here acquires
//! or releases a slot — the single chokepoint is
//! [`crate::llm::ChatClient::chat_stream`] — and no slot is ever held across the
//! tool round, a compaction pass, or a notice drain.

use crate::agents::Agent;
use crate::agents::runner::execution::may_record_verdict;
use crate::agents::runner::formatting::{format_tool_args_full, format_tool_args_preview};
use crate::agents::validation::{
    NO_EXPLICIT_APPROVAL_REASON, is_leave_verdict_tool, parse_verdict_args, validation_brief_absent,
};
use crate::harness::ToolError;
use crate::harness::monitor::{HarnessMonitor, Intervention, RepetitionDetector};
use crate::manager::ContextEngine;
use crate::manager::context::CompactionOutcome;
use crate::manager::r#loop::{DeadlineKind, TURN_WATCHDOG_SECS, TurnWatchdog};
use crate::orchestrator::SpecialistRegistry;
use crate::orchestrator::pool;
use crate::orchestrator::{
    ActiveWorkerGuard, PreemptibleStreamSink, emit_status, is_current_or_global_cancelled,
    register_active_worker_with_token, update_active_worker_context,
};
use crate::session::worker_journal::{mirror_append_here, mirror_collapse_here};
use crate::types::{ChatRequest, Message, ToolCall, ToolDef};
use crate::{harness, llm, tool_names};
use std::time::Duration;

/// Outcome of one fix-loop run, before the caller maps it to its own
/// `(bool, String)` contract or error type.
#[derive(Debug)]
pub enum FixLoopResult {
    /// The model submitted a `leave_verdict` (or the caller's verdict callback
    /// fired): `(approved, critique)`.
    Verdict { approved: bool, critique: String },
    /// Aborted by cancellation / steer preemption. Callers MUST surface this as
    /// a failure (see module docs for the strict-abort decision).
    Aborted,
    /// The run hit one of its own bounds — the round cap ([`MAX_FIX_LOOP_ROUNDS`])
    /// or the wall-clock deadline ([`FIX_LOOP_IDLE_LIMIT_SECS`] /
    /// [`FIX_LOOP_HARD_CAP_SECS`]) — without ever recording a verdict. This is an
    /// explicit failed outcome carrying the reason the run ended; it is not a
    /// `Verdict { approved: false, … }`, so callers can tell "the auditor ran out
    /// of budget" from "the auditor rejected the deliverable".
    Exhausted { reason: String },
}

// ── Fix-loop bounds ──────────────────────────────────────────

/// How many LLM rounds **one** fix-loop run may take (validator pass, plan audit
/// or any other [`run_fix_loop`] driver).
///
/// A validator pass normally concludes in a handful of rounds (inspection tools +
/// one verdict); 200 leaves generous headroom for deep inspection and complex tasks
/// while making an unbounded inner loop impossible.
pub const MAX_FIX_LOOP_ROUNDS: usize = 200;

/// How many verdict reminders a validator gets before the run is concluded
/// **without** a verdict, i.e. fail closed.
const VERDICT_REMINDERS: usize = 3;

/// Prefix that marks a tool result as a failure for this driver's own dispatch
/// calls — [`dispatch_tool_call`] classifies success by this prefix, so it is a
/// named constant rather than a literal repeated at the call site.
pub const TOOL_ERROR_PREFIX: &str = "ERROR: ";

/// The repetition-intervention fallback handed to [`dispatch_tool_call`]. The
/// verdict tool is named through its constant, never as a raw tool-name
/// literal; the `{tool}` placeholder is substituted by the dispatcher.
pub fn repetition_intervention_fallback() -> String {
    format!(
        "Tool repetition detected for '{{tool}}'. Conclude by calling {} or proceed with the task.",
        tool_names::TOOL_LEAVE_VERDICT,
    )
}

/// Idle bound of one fix-loop run, i.e. how long it may go with **no observable
/// progress** before it is torn down. Reuses the crate's turn-watchdog bound
/// ([`TURN_WATCHDOG_SECS`]) so there is exactly one wall-clock vocabulary.
///
/// This window is shadowed at the smallest allowed Manager cap: the resolved hard
/// cap is then 599 s, i.e. below this bound, and
/// [`crate::manager::r#loop::TurnWatchdog::expired_at`] reports the hard cap
/// first — see [`FIX_LOOP_HARD_CAP_SECS`] for the exact interaction.
pub const FIX_LOOP_IDLE_LIMIT_SECS: u64 = TURN_WATCHDOG_SECS;

/// **Floor and default** of the absolute wall-clock bound of one fix-loop run,
/// progress or not — not the value a run actually gets.
///
/// The effective bound is resolved from the enclosing Manager turn's cap by
/// [`resolve_fix_loop_hard_cap_secs`]: the configurable
/// `manager_turn_hard_cap_secs` (see
/// [`crate::config::active_manager_turn_hard_cap_secs`], default
/// [`TURN_HARD_CAP_SECS`]) divided by six, clamped to this floor and kept
/// strictly inside the Manager cap. At the default Manager cap the resolved value
/// is exactly this constant (10800 / 6 = 1800), so an unset key changes nothing.
///
/// **Floor/watchdog shadowing.** At the smallest allowed Manager cap
/// ([`crate::config::MIN_MANAGER_TURN_HARD_CAP_SECS`] = 600 s) the resolved bound
/// is 599 s, i.e. just below [`FIX_LOOP_IDLE_LIMIT_SECS`] (600 s), and
/// [`crate::manager::r#loop::TurnWatchdog::expired_at`] evaluates the hard cap
/// **before** the idle bound. A run that is both idle and over-cap is therefore
/// reported as [`DeadlineKind::HardCap`] ("turn deadline") and the 600 s idle
/// watchdog can never win at that floor.
pub const FIX_LOOP_HARD_CAP_SECS: u64 = 30 * 60;

/// The Manager turn hard cap the enclosing turn actually runs under, in seconds.
///
/// [`crate::config::active_manager_turn_hard_cap_secs`] is the single source of
/// truth: it already clamps a configured `manager_turn_hard_cap_secs` into
/// [`crate::config::MIN_MANAGER_TURN_HARD_CAP_SECS`]..=
/// [`crate::config::MAX_MANAGER_TURN_HARD_CAP_SECS`] (logging any clamp) and
/// falls back to [`crate::config::DEFAULT_MANAGER_TURN_HARD_CAP_SECS`] when no
/// config is active.
///
/// Read only by [`FixLoopBounds::new`]; [`FixLoopBounds::at`] stays the fully
/// injectable seam and never touches process-global config.
///
/// **Install-once assumption.** This reads the **process-global** active config,
/// while the enclosing turn's own cap is a snapshot of the `Config` handed to
/// [`crate::ui::session::SessionBounds::from_config`]. The two agree because the
/// config is installed exactly once at startup ([`crate::config::set_active`])
/// and never swapped afterwards. A future config *reload* must therefore
/// re-install the active config; otherwise the fix loop would resolve its hard
/// cap against a different Manager cap than the turn that drives it.
fn effective_manager_cap_secs() -> u64 {
    crate::config::active_manager_turn_hard_cap_secs()
}

/// Resolve the absolute wall-clock bound of one fix-loop run from the effective
/// Manager turn hard cap (`manager_cap_secs`), in seconds.
///
/// Pure and **total**: defined for every `u64`, no overflow, no panic, never `0`.
///
/// ```text
/// FIX_LOOP_HARD_CAP_SECS
///     .max(manager_cap_secs / 6)
///     .min(manager_cap_secs.saturating_sub(1))
///     .max(1)
/// ```
///
/// Each term carries one documented guarantee:
///
/// - **`/ 6` — today's exact relationship.** The default Manager cap is 10800 s
///   and 10800 / 6 = 1800 = [`FIX_LOOP_HARD_CAP_SECS`], so an unset
///   `manager_turn_hard_cap_secs` resolves to precisely the constant it replaces:
///   nothing changes for existing users. A raised cap scales the fix loop with it
///   (a 12 h turn gives the loop 2 h instead of the old 30 min).
/// - **[`FIX_LOOP_HARD_CAP_SECS`] is the floor.** A *lowered* Manager cap must not
///   starve the fix loop of all its budget: the loop always gets at least 30 min
///   of its own, which is the pre-existing behaviour for every cap up to 10800 s.
/// - **`.min(manager_cap_secs - 1)` — the invariant.** The fix loop "can never
///   outlive the turn that drives it" for every **effective** Manager cap, i.e.
///   for every `manager_cap_secs >= 2`: the resolved bound stays strictly below the
///   Manager cap even when the floor would otherwise exceed it (e.g. 600 → 599).
///   `saturating_sub` keeps the subtraction defined at `0`.
/// - **`.max(1)` — totality.** The result is never `0`, so a degenerate
///   `manager_cap_secs` of `0` or `1` cannot produce an already-expired deadline
///   (`0`) and the whole function stays total. Those two inputs are the only
///   saturation points at which the invariant above does **not** hold (`0 → 1`
///   exceeds the cap, `1 → 1` equals it), and neither is reachable in production:
///   [`crate::config::effective_manager_turn_hard_cap_secs`] clamps the effective
///   cap to at least [`crate::config::MIN_MANAGER_TURN_HARD_CAP_SECS`], so the
///   argument is always `>= 600` in practice and `0`/`1` merely saturate to `1` to
///   keep the function total for every `u64`.
///
/// Boundary values (computed by this exact expression):
///
/// | `manager_cap_secs` | resolved | why |
/// |--------------------|----------|-----|
/// | `0`                | `1`      | floor → 1800, capped at 0, `.max(1)` |
/// | `1`                | `1`      | floor → 1800, capped at 0, `.max(1)` |
/// | `2`                | `1`      | floor → 1800, capped at 1 |
/// | `599`              | `598`    | floor → 1800, capped at 598 |
/// | `600`              | `599`    | `600 / 6 = 100` floored to 1800, capped at 599 |
/// | `1800`             | `1799`   | `1800 / 6 = 300` floored to 1800, capped at 1799 |
/// | `10800` (default)  | `1800`   | `10800 / 6 = 1800` = [`FIX_LOOP_HARD_CAP_SECS`] |
/// | `43200` (12 h)     | `7200`   | `43200 / 6 = 7200`, inside the cap |
/// | `604800` (7 d max) | `100800` | `604800 / 6 = 100800`, inside the cap |
/// | `u64::MAX`         | `3074457345618258602` | `u64::MAX / 6`, inside the cap |
pub fn resolve_fix_loop_hard_cap_secs(manager_cap_secs: u64) -> u64 {
    FIX_LOOP_HARD_CAP_SECS
        .max(manager_cap_secs / 6)
        .min(manager_cap_secs.saturating_sub(1))
        .max(1)
}

/// The iteration + wall-clock bounds of one [`run_fix_loop`] run.
///
/// The wall-clock half is the crate's existing [`TurnWatchdog`] (idle window +
/// absolute cap) reporting [`DeadlineKind`]; the iteration half is a plain round
/// counter compared against `max_rounds`. Injectable (`at`) so both bounds are
/// testable without waiting for real time to pass.
#[derive(Debug, Clone)]
pub struct FixLoopBounds {
    watchdog: TurnWatchdog,
    max_rounds: usize,
    idle_limit: Duration,
    hard_limit: Duration,
}

impl Default for FixLoopBounds {
    fn default() -> Self {
        Self::new(MAX_FIX_LOOP_ROUNDS)
    }
}

impl FixLoopBounds {
    /// Arm bounds with the wall-clock limits the enclosing Manager turn actually
    /// runs under.
    ///
    /// The idle window is the fixed turn watchdog
    /// ([`FIX_LOOP_IDLE_LIMIT_SECS`]) and the hard cap is resolved from the
    /// effective `manager_turn_hard_cap_secs` by
    /// [`resolve_fix_loop_hard_cap_secs`] — a raised Manager cap must not truncate
    /// legitimate validator work at the old constant, and a lowered one must not be
    /// outlived. [`FixLoopBounds::at`] stays the fully injectable test seam and
    /// never reads config.
    ///
    /// The cap is read from the **process-global** active config (see
    /// `effective_manager_cap_secs` for the install-once assumption this relies
    /// on); the enclosing turn's own bound is instead a snapshot of the `Config`
    /// passed to [`crate::ui::session::SessionBounds::from_config`].
    pub fn new(max_rounds: usize) -> Self {
        Self::at(
            std::time::Instant::now(),
            max_rounds,
            Duration::from_secs(FIX_LOOP_IDLE_LIMIT_SECS),
            Duration::from_secs(resolve_fix_loop_hard_cap_secs(effective_manager_cap_secs())),
        )
    }

    /// Arm bounds anchored at an explicit instant (test seam).
    pub fn at(
        now: std::time::Instant,
        max_rounds: usize,
        idle_limit: Duration,
        hard_limit: Duration,
    ) -> Self {
        Self {
            watchdog: TurnWatchdog::at(now, idle_limit, hard_limit),
            max_rounds,
            idle_limit,
            hard_limit,
        }
    }

    /// `true` when `round` (1-based) exceeds the iteration cap.
    pub fn round_cap_reached(&self, round: usize) -> bool {
        round > self.max_rounds
    }

    /// The iteration cap itself, for reason strings and tests.
    pub fn max_rounds(&self) -> usize {
        self.max_rounds
    }

    /// The absolute wall-clock bound this run is armed with, for reason strings
    /// and tests: [`FIX_LOOP_HARD_CAP_SECS`] at the default Manager cap, otherwise
    /// the value [`resolve_fix_loop_hard_cap_secs`] derives from
    /// `manager_turn_hard_cap_secs`.
    pub fn hard_limit(&self) -> Duration {
        self.hard_limit
    }

    /// Which wall-clock bound the run has blown (`None` = still inside both).
    pub fn deadline_expired(&self) -> Option<DeadlineKind> {
        self.watchdog.expired()
    }

    /// [`FixLoopBounds::deadline_expired`] anchored at an explicit instant
    /// (test seam).
    pub fn deadline_expired_at(&self, now: std::time::Instant) -> Option<DeadlineKind> {
        self.watchdog.expired_at(now)
    }

    /// Record observable forward progress, resetting the stalled-run window.
    pub fn note_round_progress(&mut self) {
        self.watchdog.note_progress();
    }

    /// [`FixLoopBounds::note_round_progress`] anchored at an explicit instant
    /// (test seam, mirroring `TurnWatchdog::note_progress_at`).
    pub fn note_round_progress_at(&mut self, now: std::time::Instant) {
        self.watchdog.note_progress_at(now);
    }

    /// Reason for blowing the iteration cap.
    pub fn round_cap_reason(&self) -> String {
        format!(
            "fix-loop iteration cap: this validation run exceeded its {} rounds without recording a verdict — run aborted and reported as not approved",
            self.max_rounds
        )
    }

    /// Reason for blowing a wall-clock bound, spelled by the crate's own
    /// [`DeadlineKind::describe`] so the wording matches the turn watchdog.
    pub fn deadline_reason(&self, kind: DeadlineKind) -> String {
        format!(
            "{} — no verdict was recorded and the deliverable is reported as not approved",
            kind.describe(self.idle_limit, self.hard_limit)
        )
    }
}

/// Everything the shared driver needs to run the turn loop.
///
/// Built by thin wrappers (validation.rs / execution.rs) so each call site
/// keeps only its prompt/brief/status specifics.
pub struct LoopParams<'a> {
    pub client: &'a llm::ChatClient,
    pub model: String,
    /// Stream/worker tag, e.g. `validator-coder-t-xxx` or `coder-t-xxx`.
    pub tag: String,
    /// Worker name shown in the stream registry, e.g. `validator-coder`.
    pub worker_name: String,
    pub task_id: Option<String>,
    /// Active-worker registry key (the `ActiveWorkerGuard.0` value).
    pub worker_key: String,
    pub engine: &'a mut ContextEngine,
    pub tools: Vec<ToolDef>,
    pub token: &'a tokio_util::sync::CancellationToken,
    pub mon_cfg: &'a crate::config::MonitoringConfig,
    pub cfg: &'a crate::config::Config,
    /// Sampling temperature (0.0 for validators, cfg.temperature for specialists).
    pub temperature: f32,
    /// Status line emitted once per turn, e.g.
    /// `"{tag}: evaluating test & inspection output (turn {turn})..."`.
    /// The driver appends ` (turn N)` automatically; keep the trailing `...`.
    pub status_template: String,
    /// Role label for `debug_log::log_validation_verdict`.
    pub verdict_log_role: String,
    /// Iteration + wall-clock bounds of this run ([`FixLoopBounds`]). Hitting
    /// either bound ends the run with [`FixLoopResult::Exhausted`] — an explicit
    /// failed outcome, never a silent success.
    pub bounds: FixLoopBounds,
    /// Prefix for the "aborted before tool {name}" warn log.
    pub abort_log_prefix: String,
    /// Whether to emit a per-tool `emit_status` line (the deliverable/specialist
    /// loop does, the plan-auditor loop does not).
    pub emit_tool_status: bool,
    /// User-level notice injected when a `rebirth` call succeeds (wording
    /// differs between validator and specialist loops).
    pub rebirth_notice: String,
    /// Reasoning-effort **dial** of this run, already resolved by the caller.
    /// A validator run carries the **validator** value
    /// ([`crate::config::SpecialistConfig::validator_reasoning_effort`] →
    /// [`crate::config::Config::reasoning_effort`] — never the specialist's own
    /// value, which is a different model's dial); the `None` case means the key
    /// is omitted from the wire body. A blank string is treated as unset by
    /// [`normalized_reasoning_effort`] at the request chokepoint below.
    ///
    /// Orthogonal to the thinking **cap**: `mon_cfg.max_thinking_tokens` stays
    /// the ceiling and is read separately per turn.
    pub reasoning_effort: Option<String>,
}

/// Normalize a configured reasoning-effort string for the wire body.
///
/// Same contract as the Manager path's private helper in
/// `src/llm/stream.rs::normalized_reasoning_effort`, restated here because that
/// one is module-private and this is the chokepoint for **specialist and
/// validator** requests: the value is a free-form pass-through (no vocabulary
/// check), but a blank one is meaningless, so an empty or whitespace-only string
/// becomes `None` and `ChatRequest::reasoning_effort`
/// (`skip_serializing_if = "Option::is_none"`) omits the key entirely. Anything
/// else is trimmed and sent verbatim.
pub fn normalized_reasoning_effort(raw: Option<&str>) -> Option<String> {
    raw.map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
}

/// Build the canonical `ChatRequest` shared by all fix-loop turn calls.
///
/// `reasoning_effort` is the **already-resolved** dial for this run (see
/// [`LoopParams::reasoning_effort`]); the caller owns the precedence chain and
/// this builder owns the normalization, so no call site can send a blank value.
/// `enable_thinking` stays `None` on purpose — the binary off switch is not a
/// dial, and the internal fast calls keep it hard-coded.
pub fn build_turn_request(
    model: &str,
    engine: &ContextEngine,
    tools: &[ToolDef],
    cfg: &crate::config::Config,
    temperature: f32,
    reasoning_effort: Option<&str>,
) -> ChatRequest {
    ChatRequest {
        model: model.to_string(),
        messages: engine.messages().to_vec(),
        tools: Some(tools.to_vec()),
        stream: Some(true),
        enable_thinking: None,
        reasoning_effort: normalized_reasoning_effort(reasoning_effort),
        temperature: Some(temperature),
        top_p: Some(cfg.top_p),
        presence_penalty: Some(cfg.presence_penalty),
        frequency_penalty: Some(cfg.frequency_penalty),
    }
}

// ── Fix-loop tool blueprint ────────────────────────────────────
//
// The "blueprint" of a fix-loop run is the set of tool schemas handed to the
// model plus the tool calls that same run may dispatch. It is spelled
// **exclusively** with the constants of [`crate::tool_names`]: no tool name is
// re-typed as a string literal here, so the blueprint, the dispatcher
// (`src/harness/mod.rs`) and the specialist registry cannot drift apart by a
// typo.
//
// The classes let the blueprint be reasoned about **by class** rather than by
// ad-hoc name comparisons. A role may never receive the verdict class unless the
// crate's public role check [`may_record_verdict`] (`runner/execution.rs`)
// admits it; this block calls that check instead of restating it, so the identity
// rule lives in exactly one place.

/// The tools that record a validation verdict (bare + `terminal__` variant).
/// [`tool_names`] owns the spellings — the verdict rows of
/// [`tool_names::TOOL_ALIAS_TABLE`] enumerated by [`tool_names::tool_spellings_for`]
/// plus the predicate [`tool_names::is_leave_verdict_tool_name`] — and
/// [`is_verdict_recording_tool`] answers from that owner, never from this list,
/// which only mirrors the two canonical spellings as a `&'static [&'static str]`.
pub const VERDICT_RECORDING_TOOLS: &[&str] = &[
    tool_names::TOOL_LEAVE_VERDICT,
    tool_names::TERMINAL_LEAVE_VERDICT,
];

/// The verdict spelling family exactly as [`tool_names`] owns it: the alias-table
/// rows that resolve onto the verdict tool plus its canonical spellings. Callers
/// that need to enumerate verdict spellings must use this (or
/// [`is_verdict_recording_tool`]) instead of re-typing names.
pub fn verdict_recording_tool_spellings() -> Vec<&'static str> {
    tool_names::tool_spellings_for(tool_names::TOOL_LEAVE_VERDICT)
}

/// Tools advertised to every fix-loop role regardless of allow-lists: answering a
/// steering notice is not a privilege (it is the same contract
/// `dispatch_specialist` applies to [`tool_names::TOOL_REPLY_TO_ARBITRATOR`]).
pub const ALWAYS_ADVERTISED_TOOLS: &[&str] = &[tool_names::TOOL_REPLY_TO_ARBITRATOR];

/// Read-only inspection tools an auditor may be advertised. Only names that
/// `src/harness/mod.rs` actually serves belong here: advertising an unclaimed
/// spelling promises the model a tool nobody dispatches, and the call comes back
/// `ToolError::UnknownTool`. Names published by an MCP server reach the model
/// through the MCP view of the blueprint, not through this list.
pub const INSPECTION_TOOLS: &[&str] = &[
    tool_names::TOOL_READ_FILE,
    tool_names::TOOL_GREP_SEARCH,
    tool_names::TOOL_GLOB,
    tool_names::TERMINAL_READ_FILE,
    tool_names::TERMINAL_GREP_SEARCH,
    tool_names::TERMINAL_GLOB,
    tool_names::TOOL_PTY_SPAWN,
    tool_names::TOOL_PTY_WRITE,
    tool_names::TOOL_PTY_READ,
    tool_names::TOOL_PTY_CLOSE,
    tool_names::TOOL_PTY_LIST,
    tool_names::TOOL_REBIRTH,
    tool_names::TOOL_SLEEP,
];

/// File-mutating / command-executing tools: never part of an auditor blueprint
/// unless the caller's allow-list explicitly grants them.
pub const MUTATING_TOOLS: &[&str] = &[
    tool_names::TOOL_WRITE_FILE,
    tool_names::TOOL_REPLACE,
    tool_names::TOOL_RUN_COMMAND,
    tool_names::TERMINAL_WRITE_FILE,
    tool_names::TERMINAL_REPLACE,
    tool_names::TERMINAL_RUN_COMMAND,
];

/// Which blueprint class a tool name belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BlueprintToolClass {
    /// Advertised to every role ([`ALWAYS_ADVERTISED_TOOLS`]).
    AlwaysAdvertised,
    /// Read-only inspection ([`INSPECTION_TOOLS`]).
    Inspection,
    /// File mutation / execution ([`MUTATING_TOOLS`]).
    Mutating,
    /// Verdict recording ([`VERDICT_RECORDING_TOOLS`]) — restricted to the
    /// validator role.
    Verdict,
    /// Unclassified (Manager-only tools, MCP names, aliases): decided purely by
    /// the caller's allow-list / registry entry.
    Other,
}

/// Classify a tool name (aliases and `terminal__` variants included).
pub fn blueprint_tool_class(name: &str) -> BlueprintToolClass {
    if is_verdict_recording_tool(name) {
        return BlueprintToolClass::Verdict;
    }
    if ALWAYS_ADVERTISED_TOOLS.contains(&name) {
        return BlueprintToolClass::AlwaysAdvertised;
    }
    let norm = harness::normalize_tool_name(name);
    if INSPECTION_TOOLS.contains(&norm.as_str()) || INSPECTION_TOOLS.contains(&name) {
        BlueprintToolClass::Inspection
    } else if MUTATING_TOOLS.contains(&norm.as_str()) || MUTATING_TOOLS.contains(&name) {
        BlueprintToolClass::Mutating
    } else {
        BlueprintToolClass::Other
    }
}

/// `true` when `name` names a verdict-recording tool, answered by the crate's
/// single owner of verdict spellings:
/// [`crate::agents::validation::is_leave_verdict_tool`] →
/// [`tool_names::is_leave_verdict_tool_name`] (the verdict rows of
/// [`tool_names::TOOL_ALIAS_TABLE`] plus the
/// [`tool_names::LEAVE_VERDICT_NAME_SUFFIXES`] rule). A locally kept list such as
/// [`VERDICT_RECORDING_TOOLS`] can only drift and would re-open the verdict class
/// to a role that has no verdict authority, so it is never consulted here.
pub fn is_verdict_recording_tool(name: &str) -> bool {
    is_leave_verdict_tool(name)
}

/// The fix loop's one and only question about verdict authority. It defers to
/// the crate's **public** role check [`may_record_verdict`] instead of restating
/// it: a caller without a role (the Manager) or with any non-validator role has
/// no verdict authority, and no allow-list or prompt blueprint can widen that.
pub fn caller_may_record_verdict(caller: &harness::ToolCaller) -> bool {
    let registry = SpecialistRegistry::canonical();
    caller
        .agent()
        .is_some_and(|agent| may_record_verdict(agent, &registry))
}

/// The fail-closed verdict rejection, spelled with the crate's existing
/// verdict-rejection vocabulary: a typed [`ToolError::Forbidden`] (the very
/// variant the agent-loop role check in `runner/execution.rs` reports) rendered
/// into the tool-error text the caller sees. No new error type is invented.
fn verdict_role_rejection(caller: &harness::ToolCaller, tool: &str) -> String {
    let forbidden = ToolError::Forbidden {
        tool: tool.to_string(),
        caller: caller.role_name(),
    };
    format!(
        "VERDICT REJECTED — {forbidden}. Only the {} role may record a validation verdict: {} cannot approve or reject its own deliverable. No verdict was recorded and no verdict file was touched — the deliverable must still pass the automated validator.",
        Agent::Validator.as_str(),
        caller.role_name(),
    )
}

/// The never-meant-to-be-validated guard at the fail-closed collapse site, gated
/// by the crate's **one** validation-brief probe
/// ([`crate::agents::validation::validation_brief_absent`]).
///
/// `Some(Verdict { approved: true, … })` only when the durable
/// `{tid}-validation-skip.md` record explains a brief that was **never written**
/// (`ErrorKind::NotFound`): the task is validation-free by design, so this pass
/// can neither certify nor reject it and it ends not-rejected with the recorded
/// reason. A brief that exists but came back **blank** or **unreadable** is a
/// different brief state, never explained by a record — the guard returns `None`
/// and the caller fails closed with [`no_verdict_outcome`]. Restating those brief
/// states here is not an option: they all come back from the one probe, so this
/// site can no longer be wider than `runner/execution.rs` or
/// `agents::validation::run_automated_validation`.
fn validation_skip_verdict(task_id: Option<&str>, tag: &str) -> Option<FixLoopResult> {
    let raw = task_id?;
    // Genuinely absent brief only — blank, unreadable, present or a refused id
    // all fall through to the fail-closed collapse.
    if !validation_brief_absent(raw) {
        return None;
    }
    let reason = crate::agents::PromptBuilder::validation_skip_record_for_task(Some(raw))?;
    let note = format!("Validation skipped by design: {reason}");
    tracing::info!("{tag}: {note} — no verdict expected for this task");
    emit_status(format!("{tag}: VALIDATION SKIPPED by design — {reason}"));
    Some(FixLoopResult::Verdict {
        approved: true,
        critique: note,
    })
}

/// The fail-closed outcome of a run that ends with **no recorded verdict**:
/// `(reason, operator_note)`. The reason always carries
/// [`NO_EXPLICIT_APPROVAL_REASON`], so a missing verdict can never be read as an
/// approval and the plan line stays unchecked.
fn no_verdict_outcome(
    tag: &str,
    caller: &harness::ToolCaller,
    verdict_authority: bool,
) -> (String, String) {
    let reason = if verdict_authority {
        format!(
            "{tag} did not call {} after {VERDICT_REMINDERS} reminders: no validation verdict was recorded. {NO_EXPLICIT_APPROVAL_REASON}",
            tool_names::TOOL_LEAVE_VERDICT,
        )
    } else {
        // A caller the public verdict check refuses can never conclude
        // this run with a verdict, so there is nothing to wait for —
        // carry the typed rejection as the reason.
        format!(
            "{} — {NO_EXPLICIT_APPROVAL_REASON}",
            verdict_role_rejection(caller, tool_names::TOOL_LEAVE_VERDICT),
        )
    };
    let outcome_note = if verdict_authority {
        format!("no verdict after {VERDICT_REMINDERS} reminders")
    } else {
        format!("caller '{}' has no verdict authority", caller.role_name())
    };
    (reason, outcome_note)
}

/// Role-aware blueprint allow-list: an explicit prompt/blueprint allow-list may
/// name anything, but a verdict-recording tool is **dropped** for any role the
/// public verdict check `may_record_verdict` refuses. A blueprint describes
/// intent, never authority.
pub fn role_filtered_blueprint(
    caller: &harness::ToolCaller,
    allowed_tools: &[String],
) -> Vec<String> {
    let may_record = caller_may_record_verdict(caller);
    allowed_tools
        .iter()
        .filter(|name| {
            matches!(caller, harness::ToolCaller::Manager)
                || !matches!(
                    name.as_str(),
                    tool_names::TOOL_PAUSE_SUBAGENT | tool_names::TOOL_RESUME_SUBAGENT
                )
        })
        .filter(|name| may_record || !is_verdict_recording_tool(name))
        .cloned()
        .collect()
}

/// [`assemble_tools`] driven by the caller itself (its blueprint allow-list is
/// filtered through [`role_filtered_blueprint`] first).
pub fn assemble_tools_for_caller(
    caller: &harness::ToolCaller,
    entry_allows: impl Fn(&str) -> bool,
    mcp_servers: &[String],
) -> Vec<ToolDef> {
    let blueprint = caller
        .allowed_tools()
        .map(|allowed| role_filtered_blueprint(caller, allowed));
    assemble_tools(blueprint.as_deref(), entry_allows, mcp_servers)
}

/// The tool schemas one fix-loop run may actually advertise. Even when a caller
/// assembled its tool list from a blueprint that named a verdict tool, a role
/// rejected by [`may_record_verdict`] never sees a verdict tool in the schema
/// list: the fix loop strips the whole verdict class from its own advertised view.
/// Fail closed by construction — a tool the model is never told about cannot be
/// requested from the blueprint.
pub fn advertised_tools_for_caller(
    tools: &[ToolDef],
    caller: &harness::ToolCaller,
) -> Vec<ToolDef> {
    let may_record = caller_may_record_verdict(caller);
    tools
        .iter()
        .filter(|tool| {
            matches!(caller, harness::ToolCaller::Manager)
                || !matches!(
                    tool.function.name.as_str(),
                    tool_names::TOOL_PAUSE_SUBAGENT | tool_names::TOOL_RESUME_SUBAGENT
                )
        })
        .filter(|tool| may_record || !is_verdict_recording_tool(&tool.function.name))
        .cloned()
        .collect()
}

/// Charge `engine` with the exact tool schemas of one fix-loop run and return the
/// charged schema token count. [`crate::manager::context::ContextEngine::should_compact`]
/// budgets the whole request, and its tool-schema term is only as good as what the
/// caller declares: an engine that never calls
/// [`ContextEngine::set_tools`](crate::manager::context::ContextEngine::set_tools)
/// prices the transcript alone and under-prices every turn by the advertised
/// schemas. The list here **must** equal the [`advertised_tools_for_caller`] view
/// that [`build_turn_request`] sends — never a superset, never a subset.
pub fn charge_engine_tool_schema(engine: &mut ContextEngine, advertised: &[ToolDef]) -> usize {
    let previous = engine.tool_schema_tokens();
    engine.set_tools(advertised);
    let charged = engine.tool_schema_tokens();
    if previous != charged {
        tracing::debug!(
            "fix-loop tool-schema budget {}: {previous} -> {charged} tokens across {} advertised tool(s)",
            if previous == 0 {
                "charged"
            } else {
                "re-priced"
            },
            advertised.len(),
        );
    }
    charged
}

/// Assemble the tool list: `ToolDef::default_tools()` filtered by either an
/// explicit prompt-blueprint allow-list or the registry entry's namespaces, plus
/// MCP tools for the given servers. A prompt/blueprint allow-list can never grant
/// the verdict class on its own — only the registry/entry authority can propose
/// it, and the fix loop strips it from the advertised view of any role
/// [`may_record_verdict`] refuses (see [`advertised_tools_for_caller`]).
pub fn assemble_tools(
    allowed_tools: Option<&[String]>,
    entry_allows: impl Fn(&str) -> bool,
    mcp_servers: &[String],
) -> Vec<ToolDef> {
    let mut tools = Vec::new();
    for tool in ToolDef::default_tools() {
        let name = tool.function.name.as_str();
        let is_allowed = match blueprint_tool_class(name) {
            BlueprintToolClass::AlwaysAdvertised => true,
            // Not grantable by a blueprint alone: the entry/registry authority has
            // to propose it, and the loop-level verdict check has to accept the
            // role.
            BlueprintToolClass::Verdict => entry_allows(name),
            _ => {
                if let Some(allowed) = allowed_tools {
                    allowed.iter().any(|t| {
                        let norm = harness::normalize_tool_name(t);
                        norm == name || t == name
                    })
                } else {
                    entry_allows(name)
                }
            }
        };
        if is_allowed {
            tools.push(tool);
        }
    }
    // Advertising de-dup: the schema list handed to a model must be the
    // **policy-filtered** MCP view, never the raw registry.
    // `harness::allowed_mcp_tools` is the single advertising entry point
    // (`src/harness/mod.rs`), so a name the MCP name policy refused — or one that
    // collides with a built-in — can never even be offered to a model, let alone
    // dispatched by a worker that copied it out of its own tool list.
    for tool in harness::allowed_mcp_tools(mcp_servers) {
        tools.push(ToolDef::from_mcp(&tool));
    }
    tools
}

/// Resolve the validator backend/token/model/effort fallback chain
/// (specialist override → validator entry → global config).
/// Previously duplicated ×2 in validation.rs.
///
/// The fourth element is the validator pass's **reasoning-effort dial**, and it
/// deliberately does **not** fall back to the audited specialist's own
/// `reasoning_effort`: that dial belongs to a different model, and a validator
/// runs up to `max_validator_iterations` times per task, so it is priced
/// separately (feature.md precedence: per-validator value → top-level value →
/// unset). Blank values are normalized away **here**, so an empty
/// `validator_reasoning_effort` falls through to the top-level value instead of
/// masking it; [`build_turn_request`] normalizes again as the wire chokepoint.
pub fn resolve_validator_backend_with_lease(
    cfg: &crate::config::Config,
    specialist: crate::agents::Agent,
) -> (
    String,
    String,
    String,
    Option<String>,
    crate::orchestrator::pool::WorkerLease,
) {
    let specialist_cfg = cfg.orchestration.specialists.get(specialist.as_str());
    let validator_cfg = cfg
        .orchestration
        .specialists
        .get(crate::agents::Agent::Validator.as_str());
    let model = specialist_cfg
        .and_then(|sc| sc.validator_model.as_ref())
        .or_else(|| validator_cfg.and_then(|vc| vc.model.as_ref()))
        .cloned()
        .unwrap_or_else(|| cfg.model.clone());
    let candidates = specialist_cfg
        .and_then(|sc| {
            if !sc.validator_backend_urls.is_empty() {
                Some(sc.validator_backend_urls.clone())
            } else {
                sc.validator_backend_url.as_ref().map(|u| vec![u.clone()])
            }
        })
        .or_else(|| {
            validator_cfg.and_then(|vc| {
                if !vc.backend_urls.is_empty() {
                    Some(vc.backend_urls.clone())
                } else {
                    vc.backend_url.as_ref().map(|u| vec![u.clone()])
                }
            })
        })
        .unwrap_or_else(|| cfg.effective_backend_urls());
    let (backend, lease) =
        crate::orchestrator::pool::select_worker_backend_with_lease(&candidates, &model)
            .unwrap_or_else(|| {
                let b = cfg.backend_url.clone();
                let l = crate::orchestrator::pool::WorkerLease::new(&b, &model);
                (b, l)
            });
    let token = specialist_cfg
        .and_then(|sc| sc.validator_auth_token.as_ref())
        .or_else(|| validator_cfg.and_then(|vc| vc.auth_token.as_ref()))
        .unwrap_or(&cfg.auth_token)
        .to_string();
    let reasoning_effort = specialist_cfg
        .and_then(|sc| normalized_reasoning_effort(sc.validator_reasoning_effort.as_deref()))
        .or_else(|| normalized_reasoning_effort(cfg.reasoning_effort.as_deref()));
    (backend, token, model, reasoning_effort, lease)
}

pub fn resolve_validator_backend(
    cfg: &crate::config::Config,
    specialist: crate::agents::Agent,
) -> (String, String, String, Option<String>) {
    let (backend, token, model, reasoning_effort, _lease) =
        resolve_validator_backend_with_lease(cfg, specialist);
    (backend, token, model, reasoning_effort)
}

/// Shared tool-dispatch core: monitor intervention check → cancellation check
/// → `dispatch_for_async_with_engine`. Returns `(content, execution_succeeded)`
/// where `content` starts with `"ERROR: "` on failure.
#[allow(clippy::too_many_arguments)]
pub async fn dispatch_tool_call(
    monitor: &mut HarnessMonitor,
    tc: &ToolCall,
    caller: harness::ToolCaller,
    engine: &mut ContextEngine,
    token: &tokio_util::sync::CancellationToken,
    abort_log_prefix: &str,
    emit_tool_status: bool,
    error_prefix: &str,
    intervention_fallback: &str,
) -> Option<(String, bool)> {
    // Verdict dispatch rule: a fix loop must never *dispatch* a verdict tool for
    // a role that [`may_record_verdict`] refuses, even if a blueprint allow-list
    // named it and the tool therefore reached this point. The refusal is a typed
    // [`ToolError::Forbidden`] surfaced as a tool error — logged, visible to the
    // caller, and never handed to the dispatcher, so no verdict state is touched.
    if is_verdict_recording_tool(&tc.function.name) && !caller_may_record_verdict(&caller) {
        let rejection = verdict_role_rejection(&caller, &tc.function.name);
        tracing::warn!(
            "{abort_log_prefix} refused to dispatch verdict tool {} for caller '{}'",
            tc.function.name,
            caller.role_name()
        );
        return Some((format!("{error_prefix}{rejection}"), false));
    }

    if tc.is_malformed() {
        let err_msg = format!(
            "{error_prefix}Invalid or truncated arguments for tool '{}': output was cut off or contained unterminated JSON. Please reissue the tool call with complete, valid JSON arguments.",
            tc.function.name
        );
        tracing::warn!(
            "{abort_log_prefix} tool {} had malformed/truncated arguments",
            tc.function.name
        );
        return Some((err_msg, false));
    }

    let args_val: serde_json::Value = serde_json::from_str(&tc.function.arguments)
        .unwrap_or_else(|_| serde_json::Value::String(tc.function.arguments.clone()));
    if emit_tool_status {
        let desc = format_tool_args_preview(&tc.function.name, &args_val);
        emit_status(format!(
            "{}: running {}({desc})",
            abort_log_prefix, tc.function.name
        ));
    }
    let full_args = format_tool_args_full(&tc.function.name, &args_val);
    tracing::info!(
        "{abort_log_prefix} invoking tool: {}({full_args})",
        tc.function.name
    );

    let intervention = monitor.observe_tool(&tc.function.name, &args_val);
    let content = match intervention {
        Intervention::Block | Intervention::Cut => {
            // `intervention_fallback` is a template containing `{tool}`.
            let err_msg = monitor.intervention_error(intervention).unwrap_or_else(|| {
                format!(
                    "{error_prefix}{}",
                    intervention_fallback.replace("{tool}", &tc.function.name)
                )
            });
            tracing::warn!(
                "{abort_log_prefix} tool {} blocked by repetition detector",
                tc.function.name
            );
            err_msg
        }
        Intervention::None => {
            if token.is_cancelled() || is_current_or_global_cancelled() {
                tracing::warn!(
                    "{abort_log_prefix}: aborted before dispatching tool {}",
                    tc.function.name
                );
                return None;
            }
            let invocation = harness::ToolInvocation {
                name: tc.function.name.clone(),
                arguments: args_val,
            };
            match harness::dispatch_for_async_with_engine(&invocation, caller, Some(engine)).await {
                Ok(r) => {
                    tracing::info!(
                        "{abort_log_prefix} tool {} completed with {} chars",
                        tc.function.name,
                        r.content.len()
                    );
                    r.content
                }
                Err(e) => {
                    tracing::warn!("{abort_log_prefix} tool {} error: {e}", tc.function.name);
                    format!("{error_prefix}{e}")
                }
            }
        }
    };
    let execution_succeeded = !content.starts_with(error_prefix);
    Some((content, execution_succeeded))
}

/// Append a tool result to the engine with the shared `rebirth` special-case:
/// a *successful* rebirth replaces the tool result with a user-level
/// checkpoint notice instead of a `Tool` message (a failed rebirth is kept as
/// a normal `Tool` error result).
pub fn append_tool_result(
    engine: &mut ContextEngine,
    tc: &ToolCall,
    content: String,
    execution_succeeded: bool,
    rebirth_notice: &str,
) {
    let is_rebirth = tc.function.name == tool_names::TOOL_REBIRTH;
    if is_rebirth && execution_succeeded {
        mirror_append_here(
            engine,
            Message::User {
                content: rebirth_notice.to_string(),
            },
        );
    } else {
        mirror_append_here(
            engine,
            Message::Tool {
                tool_call_id: tc.id.clone(),
                content,
            },
        );
    }
}

/// Drain the steering notices addressed to `worker_key` and append them to the
/// transcript through the crate's **single** notice renderer
/// ([`crate::orchestrator::render_notice_for_worker`]), the only place a
/// [`crate::orchestrator::SteerNotice`] becomes transcript text. A notice posted
/// mid-turn is injected into that same turn, before compaction or a verdict ends
/// the loop. Both the turn-start and the after-each-tool-round seam route through
/// the same exact-identity routing (`drain_worker_notices` /
/// [`crate::orchestrator::drain_worker_notices_mid_turn`]).
fn inject_drained_notices(
    engine: &mut ContextEngine,
    notices: Vec<crate::orchestrator::SteerNotice>,
) -> usize {
    let injected = notices.len();
    for notice in notices {
        mirror_append_here(
            engine,
            Message::User {
                content: crate::orchestrator::render_notice_for_worker(&notice),
            },
        );
    }
    injected
}

/// Turn-start notice drain + injection (see [`inject_drained_notices`]).
pub fn inject_worker_notices_at_turn_start(engine: &mut ContextEngine, worker_key: &str) -> usize {
    inject_drained_notices(
        engine,
        crate::orchestrator::drain_worker_notices(worker_key),
    )
}

/// Mid-turn notice drain + injection (see [`inject_drained_notices`]).
///
/// Called after every tool round of a live worker loop, so a steer posted
/// mid-turn reaches the model on that worker's very next request.
pub fn inject_worker_notices_mid_turn(engine: &mut ContextEngine, worker_key: &str) -> usize {
    let injected = inject_drained_notices(
        engine,
        crate::orchestrator::drain_worker_notices_mid_turn(worker_key),
    );
    if injected > 0 {
        tracing::info!(
            "{worker_key}: {injected} steering notice(s) injected mid-turn (same turn, before compaction)"
        );
    }
    injected
}

/// How one fix-loop LLM turn is metered against the process-global concurrency
/// pool, and who a queued turn is attributed to.
///
/// **Class.** Every LLM call this driver issues is an *auditor* call — the
/// deliverable validator pass, the plan audit, or a revision pass — never the
/// audited specialist's own turn (that path is [`stream_single_turn`], which
/// keeps the `Specialist` class the runner installed). So the turn is re-metered
/// as [`pool::CallClass::Validator`] at the one place every fix-loop request is
/// issued, instead of inheriting whatever class the enclosing delegation happened
/// to install. Left inherited, a validator pass that queued behind a saturated
/// cap would be blamed on the specialist it audits (design §2 "still pending",
/// §4) — and the reserve/cap decision the client takes from the class would be
/// derived from the wrong role.
///
/// **Identity.** It comes from *this run*, not from the parent context:
/// [`LoopParams::worker_name`] is exactly the label the active-worker registry
/// uses for the pass (`validator-coder`, `validator-planner`) and
/// [`LoopParams::task_id`] is the audited plan task. A queued auditor call is
/// therefore attributable to the auditor run that is waiting and to the task it
/// belongs to, which is the pair the Subagents panel keys its rows on.
///
/// **Scope.** The scope covers the turn and nothing else — not the tool round,
/// not compaction, not a notice drain, not a sleep. The permit itself is taken
/// and released inside [`crate::llm::ChatClient::chat_stream`] per call
/// (design §1.3/§4: nothing is acquired here), so no slot can be held across
/// non-LLM work; scoping the context the same narrow way keeps queue attribution
/// honest about *which* call is waiting and leaves no `Validator` context behind
/// for calls the run's caller makes afterwards.
pub fn fix_loop_call_context(p: &LoopParams<'_>) -> pool::CallContext {
    pool::CallContext::for_agent(
        pool::CallClass::Validator,
        p.worker_name.clone(),
        p.task_id.clone(),
    )
}

/// The shared fix-loop driver: cancel check → worker context update → status
/// emit → turn-start notice drain → streaming LLM turn → abort/steer handling →
/// XML rescue → assistant folding → verdict detection → nudge-on-silence → tool
/// dispatch → mid-turn notice drain → compaction. One implementation behind the
/// deliverable validator, the plan auditor and (via `stream_single_turn`) the
/// specialist turn. Hard LLM errors return `Err`; aborts map to
/// `FixLoopResult::Aborted` — strict, because an aborted run records no verdict.
pub async fn run_fix_loop(
    p: &mut LoopParams<'_>,
    monitor: &mut HarnessMonitor,
    caller: harness::ToolCaller,
) -> Result<FixLoopResult, anyhow::Error> {
    let mut rep_detector =
        RepetitionDetector::new(p.mon_cfg.repetition_threshold, p.mon_cfg.min_pattern_len);
    let mut verdict_nudge_count = 0usize;
    let mut consecutive_malformed_tool_calls = 0u32;
    let mut turn = 0usize;

    // Verdict authority for the whole run: the fix loop asks the crate's public
    // role check [`may_record_verdict`] exactly once, and everything
    // verdict-shaped downstream (what is advertised, what is nudged, what is
    // consumed, what is dispatched) follows from that single answer. A blueprint
    // allow-list naming a verdict tool cannot widen it.
    let verdict_authority = caller_may_record_verdict(&caller);
    // The advertised schema view — the blueprint the model actually sees.
    let advertised = advertised_tools_for_caller(&p.tools, &caller);
    // The request this loop sends carries exactly `advertised` (see
    // `build_turn_request` below), so the engine is charged with that same list
    // before its first budget decision: `should_compact()` /
    // `should_advise_rebirth()` price the **real** request (transcript + tool
    // schemas), never the transcript alone.
    charge_engine_tool_schema(p.engine, &advertised);

    loop {
        turn += 1;

        // Fix-loop bounds: one run may not spin forever. The iteration cap and the
        // wall-clock deadline are evaluated **before** the round's LLM call, so the
        // run is torn down instead of paying for yet another turn, and both
        // exhaustion paths return an explicit failed outcome (`Exhausted` + reason +
        // `warn!`) — never a silent approval.
        if p.bounds.round_cap_reached(turn) {
            let reason = p.bounds.round_cap_reason();
            tracing::warn!(
                "{}: fix-loop bound exhausted — {reason} (round {turn}, cap {})",
                p.tag,
                p.bounds.max_rounds()
            );
            emit_status(format!("{}: {reason}", p.tag));
            return Ok(FixLoopResult::Exhausted { reason });
        }
        if let Some(kind) = p.bounds.deadline_expired() {
            let reason = p.bounds.deadline_reason(kind);
            tracing::warn!("{}: fix-loop deadline exhausted — {reason}", p.tag);
            emit_status(format!("{}: {reason}", p.tag));
            return Ok(FixLoopResult::Exhausted { reason });
        }

        // Only this run's own cancellation token aborts here — not the global
        // token. The strict abort *semantics* (`Err`, not `Ok(false)`) is applied
        // below; the *trigger* stays token-scoped so an unrelated global cancel in
        // a parallel run cannot abort this run.
        if p.token.is_cancelled() {
            tracing::warn!("{}: aborted by cancellation token", p.tag);
            return Ok(FixLoopResult::Aborted);
        }
        update_active_worker_context(&p.worker_key, p.engine.token_count());
        emit_status(format!("{} (turn {turn})", p.status_template));

        // Turn-start notice drain — rendered by the crate's single notice renderer.
        inject_worker_notices_at_turn_start(p.engine, &p.worker_key);

        let req = build_turn_request(
            &p.model,
            p.engine,
            &advertised,
            p.cfg,
            p.temperature,
            p.reasoning_effort.as_deref(),
        );

        let max_tokens = p.mon_cfg.max_stream_tokens.max(256);
        let max_thinking_tokens = p.mon_cfg.max_thinking_tokens.max(256);
        let mut sink = PreemptibleStreamSink::register_full(
            &p.tag,
            Some(p.worker_name.clone()),
            p.task_id.clone(),
            Some(p.token.clone()),
            &p.model,
        );
        // Concurrency metering (design §4): this turn is an auditor call, so it
        // carries the `Validator` call context — the class the pool gate inside
        // `ChatClient::chat_stream` reads to decide cap-vs-reserve and to
        // attribute the queue traffic. Nothing is acquired or released here: the
        // client owns the single `(backend_url, model)` permit for the duration
        // of this call, including every retry attempt of it.
        let stream_out = pool::with_call_context(
            fix_loop_call_context(p),
            llm::chat_stream_resumable(
                p.client,
                &req,
                &mut sink,
                max_tokens,
                max_thinking_tokens,
                &mut rep_detector,
                false,
                Some(p.token),
            ),
        )
        .await;

        let out = match stream_out {
            Ok(o) => o,
            Err(e) => {
                // Strict semantics: a cancelled stream is an abort; any other
                // transport/backend error is a hard failure (previously the
                // deliverable loop broke out and *assumed approved* — unsafe).
                if p.token.is_cancelled() || is_current_or_global_cancelled() {
                    tracing::warn!("{}: aborted during LLM call", p.tag);
                    return Ok(FixLoopResult::Aborted);
                }
                tracing::error!("{} LLM chat call error on turn {turn}: {e:?}", p.tag);
                return Err(e);
            }
        };

        // Behavior-preserving: steer + own-token only (matches both original
        // validator loops); global cancel is honored at the tool-dispatch step.
        if out.was_aborted_by_steer || p.token.is_cancelled() {
            tracing::warn!("{}: aborted during LLM call", p.tag);
            return Ok(FixLoopResult::Aborted);
        }

        let reply = out.reply;
        if out.budget_exceeded {
            tracing::warn!(
                "{}: maximum single-turn output budget of {max_tokens} tokens exceeded",
                p.tag
            );
        }
        if out.thinking_budget_exceeded {
            tracing::warn!(
                "{}: maximum single-turn reasoning budget of {max_thinking_tokens} tokens exceeded",
                p.tag
            );
            crate::orchestrator::emit_status(format!(
                "{}: reasoning budget ({max_thinking_tokens} tokens) reached — nudging out of thinking",
                p.tag
            ));
        }

        let mut tool_calls = reply.tool_calls.clone();
        if tool_calls.is_empty() && p.cfg.enable_xml_rescue {
            let rescued = monitor.rescue_xml(&reply.content);
            if !rescued.is_empty() {
                tool_calls = rescued;
            }
        }

        mirror_append_here(
            p.engine,
            Message::Assistant {
                content: Some(reply.content.clone()),
                reasoning_content: if reply.reasoning.is_empty() {
                    None
                } else {
                    Some(reply.reasoning.clone())
                },
                tool_calls: tool_calls.clone(),
            },
        );

        for tc in &tool_calls {
            if is_leave_verdict_tool(&tc.function.name) {
                // **Verdict role rule.** This loop records a verdict only for a
                // caller accepted by the crate's public role check
                // [`may_record_verdict`]; anything else fails closed — the call is
                // not consumed as a verdict, no verdict is logged, nothing is
                // dispatched, and the run ends NOT approved carrying the typed
                // rejection ([`ToolError::Forbidden`]). No blueprint allow-list can
                // widen this.
                if !verdict_authority {
                    let rejection = verdict_role_rejection(&caller, &tc.function.name);
                    append_tool_result(
                        p.engine,
                        tc,
                        format!("{TOOL_ERROR_PREFIX}{rejection}"),
                        false,
                        &p.rebirth_notice,
                    );
                    tracing::warn!(
                        "{}: verdict call refused by the role gate (caller '{}' may not record verdicts) — failing closed",
                        p.tag,
                        caller.role_name()
                    );
                    emit_status(format!(
                        "{}: VERDICT REJECTED — only {} may record validation verdicts",
                        p.tag,
                        Agent::Validator.as_str()
                    ));
                    update_active_worker_context(&p.worker_key, p.engine.token_count());
                    return Ok(FixLoopResult::Verdict {
                        approved: false,
                        critique: rejection,
                    });
                }

                // The verdict tool is **terminal-only** inside this loop: it is
                // consumed here and never handed to the tool dispatcher, so no fix
                // loop can execute a verdict call on a worker's behalf. A worker's
                // own verdict attempt is refused upstream by
                // `runner/execution.rs::may_record_verdict` and inside this loop by
                // the verdict role rule above.
                let args_val = serde_json::from_str::<serde_json::Value>(&tc.function.arguments)
                    .unwrap_or_else(|_| serde_json::Value::String(tc.function.arguments.clone()));
                let (approved, critique) = match parse_verdict_args(&args_val) {
                    Some(v) => v,
                    // Fail closed: `parse_verdict_args` resolves every payload to a
                    // verdict, so this arm guarantees that an absent, ambiguous or
                    // unparseable verdict is never read as approval.
                    None => (false, NO_EXPLICIT_APPROVAL_REASON.to_string()),
                };
                crate::debug_log::log_validation_verdict(&p.verdict_log_role, approved, &critique);
                tracing::info!(
                    "Validator recorded verdict via {}: approved={}, critique:\n{}",
                    tool_names::TOOL_LEAVE_VERDICT,
                    approved,
                    critique
                );
                return Ok(FixLoopResult::Verdict { approved, critique });
            }
        }

        if tool_calls.is_empty() {
            // A role without verdict authority is never nudged towards a verdict
            // tool (it is not even advertised to it): it concludes the run
            // immediately with the fail-closed outcome below instead.
            if verdict_authority && verdict_nudge_count < VERDICT_REMINDERS {
                verdict_nudge_count += 1;
                let notice = if out.thinking_budget_exceeded {
                    format!(
                        "SYSTEM NOTICE: Maximum reasoning budget of {max_thinking_tokens} tokens reached for this turn. Stop internal reasoning immediately. You have not submitted a verdict using the '{}' tool (reminder {verdict_nudge_count}/{VERDICT_REMINDERS}). Proceed directly to call the '{}' tool with verdict ('APPROVED' or 'REJECTED') and comments, or invoke required inspection tools.",
                        tool_names::TOOL_LEAVE_VERDICT,
                        tool_names::TOOL_LEAVE_VERDICT,
                    )
                } else {
                    format!(
                        "System: You have not submitted a verdict using the '{}' tool (reminder {verdict_nudge_count}/{VERDICT_REMINDERS}). Do not output text. If your analysis and verification are complete, you MUST call the '{}' tool with verdict ('APPROVED' or 'REJECTED') and comments. If you need to perform further verification, invoke the appropriate tools.",
                        tool_names::TOOL_LEAVE_VERDICT,
                        tool_names::TOOL_LEAVE_VERDICT,
                    )
                };
                mirror_append_here(p.engine, Message::User { content: notice });
                continue;
            } else {
                // Never-meant-to-be-validated guard: a task the plan recorded as
                // needing no validation has no verdict to wait for, so it can
                // never be certified *or* rejected by this pass. It ends
                // not-rejected with the recorded reason instead of the fail-closed
                // outcome below — but only when the durable
                // `{tid}-validation-skip.md` record explains a validation brief
                // that was **never written**: the guard goes through the one shared
                // brief probe, so it is exactly as wide as the runner's probe in
                // `runner/execution.rs` and as the guard in
                // `agents::validation::run_automated_validation`. A brief that
                // exists but came back blank or unreadable is **not** rescued; the
                // run falls through to the fail-closed collapse below.
                // (Normally the runner never starts this pass for such a task —
                // see `runner/execution.rs` — this is the same guard at the
                // duplicated collapse site.)
                if let Some(verdict) = validation_skip_verdict(p.task_id.as_deref(), &p.tag) {
                    return Ok(verdict);
                }
                // **Fail closed.** A missing verdict is never approval: after
                // `VERDICT_REMINDERS` reminders the run ends NOT approved with an
                // explicit reason, so a deliverable cannot be certified by a
                // validator that recorded no verdict, and its plan line stays
                // unchecked.
                let (reason, outcome_note) = no_verdict_outcome(&p.tag, &caller, verdict_authority);
                tracing::warn!(
                    "{}: failing closed — {outcome_note} (deliverable NOT approved)",
                    p.tag
                );
                emit_status(format!(
                    "{}: NO VERDICT ({outcome_note}) — deliverable reported as NOT approved",
                    p.tag
                ));
                return Ok(FixLoopResult::Verdict {
                    approved: false,
                    critique: reason,
                });
            }
        }

        let mut turn_had_malformed = false;
        let mut turn_had_successful_tool_call = false;
        for tc in &tool_calls {
            if tc.is_malformed() {
                turn_had_malformed = true;
            }
            if p.token.is_cancelled() || is_current_or_global_cancelled() {
                tracing::warn!(
                    "{}: aborted before tool {}",
                    p.abort_log_prefix,
                    tc.function.name
                );
                return Ok(FixLoopResult::Aborted);
            }
            match dispatch_tool_call(
                monitor,
                tc,
                caller.clone(),
                p.engine,
                p.token,
                &p.abort_log_prefix,
                p.emit_tool_status,
                TOOL_ERROR_PREFIX,
                &repetition_intervention_fallback(),
            )
            .await
            {
                Some((content, succeeded)) => {
                    if succeeded {
                        turn_had_successful_tool_call = true;
                    }
                    append_tool_result(p.engine, tc, content, succeeded, &p.rebirth_notice);
                    if tc.function.name == tool_names::TOOL_REBIRTH && succeeded {
                        update_active_worker_context(&p.worker_key, p.engine.token_count());
                        break;
                    }
                }
                None => {
                    return Ok(FixLoopResult::Aborted);
                }
            }
            update_active_worker_context(&p.worker_key, p.engine.token_count());
        }

        // Mid-turn notice drain: notices posted while this validator / auditor turn
        // was in flight are injected right after the tool round, in the SAME turn —
        // before compaction and before any of the turn's exit paths end the loop —
        // so the steer reaches this worker's very next request instead of waiting
        // in its inbox for the notice TTL to expire.
        let notices_injected = inject_worker_notices_mid_turn(p.engine, &p.worker_key);

        // Periodic inspection reminder for validators (auditors) to avoid endless
        // investigation rabbit-holes without recording a verdict.
        if verdict_authority
            && turn_had_successful_tool_call
            && (turn == 6 || turn == 10 || turn == 15 || (turn >= 20 && turn.is_multiple_of(10)))
        {
            let reminder = format!(
                "SYSTEM NOTICE: You have completed {turn} inspection turns. Please wrap up your analysis. Unless critical unverified points remain, call the '{}' tool immediately with verdict ('APPROVED' or 'REJECTED') and comments.",
                tool_names::TOOL_LEAVE_VERDICT
            );
            mirror_append_here(p.engine, Message::User { content: reminder });
        }

        // Wall-clock progress: observable forward progress — a tool call that
        // actually completed, or a steering notice that reached this worker —
        // refreshes the stalled-run window of the deadline. A run that only
        // produces prose never resets it, so a spinning auditor is torn down by the
        // idle bound while a busy, productive one is never cut off.
        if turn_had_successful_tool_call || notices_injected > 0 {
            p.bounds.note_round_progress();
        }

        if turn_had_malformed {
            consecutive_malformed_tool_calls += 1;
            if consecutive_malformed_tool_calls >= 5 {
                tracing::warn!(
                    "{}: model produced malformed/truncated tool calls 5 times consecutively — terminating fix loop",
                    p.tag
                );
                return Ok(FixLoopResult::Verdict {
                    approved: false,
                    critique: "Specialist/Validator repeatedly produced malformed or truncated tool calls 5 times consecutively.".to_string(),
                });
            }
        } else if turn_had_successful_tool_call {
            consecutive_malformed_tool_calls = 0;
        }
        if p.engine.should_compact() {
            // The compaction outcome is never discarded: `CompactionOutcome` is the
            // only evidence of whether the 70% target was actually reached, and
            // `TargetUnreachable` means the run keeps working over budget. This loop
            // has no renderer, so the outcome surfaces through the orchestrator
            // status channel (the worker line the UI already reads) plus
            // `tracing::warn!`.
            let outcome = p.engine.compact();
            // The mirror collapses with the engine.
            mirror_collapse_here(p.engine);
            tracing::info!("{}: automatic context compaction: {outcome:?}", p.tag);
            if let Some(notice) = fix_loop_compaction_notice(&p.tag, &outcome) {
                tracing::warn!("{notice}");
                emit_status(notice);
            }
        } else if p.engine.should_advise_rebirth() {
            p.engine.inject_rebirth_advisory();
            mirror_collapse_here(p.engine);
        }
    }
}

/// The user-visible line for a fix-loop compaction that did **not** reach its
/// 70% target — `None` when it did. This loop has no renderer, so the caller
/// routes the text through the orchestrator status channel and `tracing::warn!`,
/// mirroring `src/ui/session.rs::surface_compaction_outcome`. It must never claim
/// a compaction that did not happen: [`CompactionOutcome::TargetUnreachable`]
/// means everything trimmable was trimmed and the transcript is still over budget.
pub fn fix_loop_compaction_notice(tag: &str, outcome: &CompactionOutcome) -> Option<String> {
    if outcome.succeeded() {
        return None;
    }
    Some(format!(
        "{tag}: automatic context compaction could not reach its target — removed {} messages / {} tokens and the transcript is still {} tokens against a {}-token target, i.e. still above the compaction threshold. The run continues over budget; an explicit checkpoint pass is required.",
        outcome.messages_removed(),
        outcome.tokens_reclaimed(),
        outcome.final_tokens(),
        outcome.target(),
    ))
}

/// One streaming LLM turn (request build + sink registration +
/// `chat_stream_resumable` + abort classification). Used by the specialist
/// execution loop, which keeps its own tool-dispatch/revision state machine
/// but shares the streaming plumbing with the validator loops.
///
/// Metering: this path deliberately does **not** re-meter the call. It is the
/// audited specialist's own turn, so it keeps the `CallClass::Specialist` context
/// the runner installed (`runner/mod.rs`, `runner/execution.rs`). The auditor
/// classes belong to [`run_fix_loop`] / [`fix_loop_call_context`]; adding a
/// validator class here would meter a specialist turn as a validator pass and
/// blame a queued specialist call on the wrong role.
///
/// Returns `Err` on hard errors; `Ok(None)` on abort/cancellation.
#[allow(clippy::too_many_arguments)]
pub async fn stream_single_turn(
    client: &llm::ChatClient,
    req: &ChatRequest,
    tag: &str,
    worker_name: &str,
    model: &str,
    task_id: Option<String>,
    token: &tokio_util::sync::CancellationToken,
    max_tokens: usize,
    max_thinking_tokens: usize,
    rep_detector: &mut RepetitionDetector,
) -> Result<Option<llm::ResumableStreamOutput>, anyhow::Error> {
    let mut sink = PreemptibleStreamSink::register_full(
        tag,
        Some(worker_name.to_string()),
        task_id,
        Some(token.clone()),
        model,
    );
    let out = llm::chat_stream_resumable(
        client,
        req,
        &mut sink,
        max_tokens,
        max_thinking_tokens,
        rep_detector,
        false,
        Some(token),
    )
    .await;
    match out {
        Ok(o) => {
            if o.was_aborted_by_steer || token.is_cancelled() || is_current_or_global_cancelled() {
                tracing::warn!("{tag}: aborted during LLM call");
                Ok(None)
            } else {
                Ok(Some(o))
            }
        }
        Err(e) => {
            if token.is_cancelled() || is_current_or_global_cancelled() {
                tracing::warn!("{tag}: aborted during LLM call");
                Ok(None)
            } else {
                Err(e)
            }
        }
    }
}

/// Register the active worker for a fix-loop run (shared scaffolding).
pub fn register_loop_worker(
    task_id: Option<String>,
    worker_name: String,
    description: String,
    token: &tokio_util::sync::CancellationToken,
) -> ActiveWorkerGuard {
    register_active_worker_with_token(task_id, worker_name, description, Some(token.clone()))
}

#[cfg(test)]
mod tests {
    use super::{
        append_tool_result, inject_worker_notices_at_turn_start, inject_worker_notices_mid_turn,
    };
    use crate::manager::{ContextEngine, ContextEngineFactory};
    use crate::orchestrator::notice::{TEST_NOTICE_MUTEX, has_worker_inbox, worker_inbox_len};
    use crate::orchestrator::{post_notice_to_worker, render_notice_for_worker};
    use crate::tool_names::{TOOL_REPLY_TO_ARBITRATOR, TOOL_RUN_COMMAND};
    use crate::types::{Message, ToolCall, ToolFunction};

    fn specialist_engine() -> ContextEngine {
        ContextEngineFactory::new(64_000)
            .specialist_context("role prompt".to_string(), "brief".to_string())
    }

    fn user_texts(engine: &ContextEngine) -> Vec<String> {
        engine
            .messages()
            .iter()
            .filter_map(|msg| match msg {
                Message::User { content } => Some(content.clone()),
                _ => None,
            })
            .collect()
    }

    /// Engine mutations owned by the fix loop (both notice injectors,
    /// `append_tool_result`, compaction) are invisible to the runner: they mirror
    /// out through the task-local handle — the same way `CURRENT_WORKER_TOKEN`
    /// reaches this module — and stay a no-op when no journal is scoped.
    #[tokio::test]
    async fn every_fix_loop_engine_mutation_is_mirrored_through_the_task_local() {
        let _notice_lock = TEST_NOTICE_MUTEX.lock().await;
        let key = "mirroredfix-t-1";
        let posted = post_notice_to_worker(key, "mirror me", Some("notice-mirror-1"));

        let journal = crate::session::worker_journal::open(key, 1, 64);
        let mut engine = specialist_engine();
        journal.record_seed(
            &engine,
            &crate::session::worker_journal::WorkerSeed::default(),
        );

        crate::session::worker_journal::with_journal(&journal, || {
            append_tool_result(
                &mut engine,
                &ToolCall {
                    id: "call-mirror-1".to_string(),
                    kind: "function".to_string(),
                    function: ToolFunction {
                        name: TOOL_RUN_COMMAND.to_string(),
                        arguments: "{\"command\":\"ls\"".to_string(),
                    },
                },
                "tool output".to_string(),
                true,
                "(context advisory)",
            );
            inject_worker_notices_at_turn_start(&mut engine, key);
        });

        let mirrored: Vec<crate::session::format::messages::MessageRecord> = engine
            .messages()
            .iter()
            .map(crate::session::format::messages::MessageRecord::from_wire)
            .collect();
        assert_eq!(
            journal.snapshot(),
            mirrored,
            "the mirror must equal the engine after every fix-loop mutation"
        );
        assert!(
            journal
                .snapshot()
                .iter()
                .any(|record| matches!(record, crate::session::format::messages::MessageRecord::Tool { content, .. } if content == "tool output")),
            "the tool result must be mirrored, not only appended"
        );
        assert!(
            user_texts(&engine)
                .iter()
                .any(|text| text == &render_notice_for_worker(&posted)),
            "the injected notice must reach the transcript"
        );
        assert_eq!(
            journal.history_source(),
            crate::session::format::HistorySource::LiveMirror
        );

        // Unscoped: the engine still mutates, the mirror stays frozen — the
        // mirror can never change what the worker does.
        append_tool_result(
            &mut engine,
            &ToolCall {
                id: "call-mirror-2".to_string(),
                kind: "function".to_string(),
                function: ToolFunction {
                    name: TOOL_RUN_COMMAND.to_string(),
                    arguments: "{}".to_string(),
                },
            },
            "unscoped output".to_string(),
            true,
            "(context advisory)",
        );
        assert_eq!(
            journal.len() + 1,
            engine.messages().len(),
            "an unscoped mutation must not be mirrored"
        );

        journal.close();
        crate::session::worker_journal::unregister(key);
    }

    /// The mid-turn seam: a notice posted while a turn is in flight is drained and
    /// injected for the worker it addresses, and the injected text is byte-identical
    /// to the crate's single notice rendering. A notice addressed to another worker
    /// is never injected — it stays queued for that worker.
    #[tokio::test]
    async fn mid_turn_drain_injects_only_its_own_worker_with_the_single_rendering() {
        let _notice_lock = TEST_NOTICE_MUTEX.lock().await;

        let mine = "midturnfix-t-1";
        let foreign = "otherfix-t-2";
        let posted =
            post_notice_to_worker(mine, "prefer the streaming path", Some("notice-mt-self"));
        let foreign_notice =
            post_notice_to_worker(foreign, "not addressed to you", Some("notice-mt-foreign"));

        let mut engine = specialist_engine();
        let before = engine.messages().len();

        let injected = inject_worker_notices_mid_turn(&mut engine, mine);

        assert!(
            injected >= 1,
            "the notice addressed to {mine} must be injected mid-turn"
        );
        let texts = user_texts(&engine);
        assert!(
            texts.contains(&render_notice_for_worker(&posted)),
            "the injected text must be exactly what the crate's single renderer produces"
        );
        let foreign_render = render_notice_for_worker(&foreign_notice);
        assert!(
            !texts.contains(&foreign_render),
            "a notice addressed to another worker must never be injected for this worker"
        );
        assert_eq!(
            engine.messages().len(),
            before + injected,
            "each drained notice is injected as exactly one transcript message"
        );
        assert_eq!(
            worker_inbox_len(mine),
            0,
            "the mid-turn drain consumes what it injected"
        );
        assert_eq!(
            worker_inbox_len(foreign),
            1,
            "the other worker's queue is untouched"
        );
    }

    /// De-duplication: the turn-start seam and the mid-turn seam emit the **same**
    /// rendering — the one from `render_notice_for_worker` — so both turn boundaries
    /// honour one identical reply contract (notice id verbatim + the exact reply
    /// call).
    #[tokio::test]
    async fn turn_start_and_mid_turn_seams_share_one_rendering() {
        let _notice_lock = TEST_NOTICE_MUTEX.lock().await;

        let start_key = "renderstart-t-1";
        let mid_key = "rendermid-t-1";
        let at_start = post_notice_to_worker(
            start_key,
            "steer at turn start",
            Some("notice-render-start"),
        );
        let at_mid = post_notice_to_worker(mid_key, "steer mid turn", Some("notice-render-mid"));

        let mut engine_start = specialist_engine();
        let mut engine_mid = specialist_engine();
        assert_eq!(
            inject_worker_notices_at_turn_start(&mut engine_start, start_key),
            1
        );
        assert_eq!(inject_worker_notices_mid_turn(&mut engine_mid, mid_key), 1);

        let rendered_start = render_notice_for_worker(&at_start);
        let rendered_mid = render_notice_for_worker(&at_mid);
        let texts_start = user_texts(&engine_start);
        let texts_mid = user_texts(&engine_mid);
        assert!(texts_start.contains(&rendered_start));
        assert!(texts_mid.contains(&rendered_mid));

        let notice_text = |texts: &[String], notice_id: &str| -> String {
            texts
                .iter()
                .find(|text| text.contains(notice_id))
                .cloned()
                .unwrap_or_else(|| panic!("notice {notice_id} was not injected as a user message"))
        };
        let text_start = notice_text(&texts_start, &at_start.notice_id);
        let text_mid = notice_text(&texts_mid, &at_mid.notice_id);

        // Same contract from both seams: the shared reply tool and the strict
        // reply wording are present, and the two renderings differ only in the
        // notice id / inquiry fields.
        for text in [text_start.as_str(), text_mid.as_str()] {
            assert!(text.contains(TOOL_REPLY_TO_ARBITRATOR));
            assert!(text.contains("Reply to this notice id only"));
        }
        let shape = |text: &str, notice_id: &str, inquiry: &str| -> String {
            text.replace(notice_id, "<id>")
                .replace(inquiry, "<inquiry>")
        };
        assert_eq!(
            shape(&text_start, &at_start.notice_id, &at_start.user_inquiry),
            shape(&text_mid, &at_mid.notice_id, &at_mid.user_inquiry),
            "both drain seams must render the notice identically"
        );
        assert!(
            !has_worker_inbox(start_key) && !has_worker_inbox(mid_key),
            "a drained inbox is reclaimed, so finished workers leave no entries behind"
        );
    }

    // ── Fix-loop bounds, fail-closed verdicts and verdict-tool routing ──

    use super::{
        FIX_LOOP_HARD_CAP_SECS, FIX_LOOP_IDLE_LIMIT_SECS, FixLoopBounds, FixLoopResult, LoopParams,
        MAX_FIX_LOOP_ROUNDS, VERDICT_REMINDERS, fix_loop_call_context, register_loop_worker,
        resolve_fix_loop_hard_cap_secs, run_fix_loop,
    };
    use crate::agents::Agent;
    use crate::agents::validation::NO_EXPLICIT_APPROVAL_REASON;
    use crate::config::{Config, MonitoringConfig};
    use crate::harness::monitor::HarnessMonitor;
    use crate::manager::r#loop::{DeadlineKind, TURN_HARD_CAP_SECS, TURN_WATCHDOG_SECS};
    use crate::tool_names::{TOOL_LEAVE_VERDICT, TOOL_READ_FILE, TOOL_REBIRTH, TOOL_WRITE_FILE};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::{Duration, Instant};
    use tokio_util::sync::CancellationToken;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    fn sse_text(text: &str) -> String {
        format!(
            "data: {}\n\ndata: [DONE]\n\n",
            serde_json::json!({
                "id": "chatcmpl-fixloop",
                "choices": [{
                    "delta": { "content": text },
                    "finish_reason": "stop"
                }]
            })
        )
    }

    /// One SSE response carrying several tool calls, in wire order.
    fn sse_tool_calls(calls: &[(&str, &str, serde_json::Value)]) -> String {
        let items: Vec<serde_json::Value> = calls
            .iter()
            .enumerate()
            .map(|(idx, (id, name, args))| {
                serde_json::json!({
                    "index": idx,
                    "id": id,
                    "type": "function",
                    "function": { "name": name, "arguments": args.to_string() }
                })
            })
            .collect();
        format!(
            "data: {}\n\ndata: [DONE]\n\n",
            serde_json::json!({
                "id": "chatcmpl-fixloop",
                "choices": [{
                    "delta": { "content": null, "tool_calls": items },
                    "finish_reason": "tool_calls"
                }]
            })
        )
    }

    /// Replay `turns` in order, falling back to a sentinel reply, and count the
    /// LLM calls so a test can prove how many rounds the loop was allowed to take.
    async fn mock_turns(turns: Vec<String>) -> (MockServer, Arc<AtomicUsize>) {
        let server = MockServer::start().await;
        let counter = Arc::new(AtomicUsize::new(0));
        let captured = Arc::clone(&counter);
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(move |_req: &wiremock::Request| {
                let idx = captured.fetch_add(1, Ordering::SeqCst);
                let body = turns
                    .get(idx)
                    .cloned()
                    .unwrap_or_else(|| sse_text("Unexpected call"));
                ResponseTemplate::new(200).set_body_string(body)
            })
            .mount(&server)
            .await;
        (server, counter)
    }

    /// Drive [`run_fix_loop`] against a replaying mock backend.
    ///
    /// `caller` is deliberately chosen by the test: a verdict-routing assertion
    /// must be made with a caller that is *allowed* to run the tool in question,
    /// otherwise "it was not dispatched" could be true for the wrong reason.
    async fn drive(
        server: &MockServer,
        bounds: FixLoopBounds,
        caller: crate::harness::ToolCaller,
        tag: &str,
    ) -> FixLoopResult {
        let cfg = Config::default();
        let mon_cfg = MonitoringConfig::default();
        let backend = format!("{}/v1", server.uri());
        let client = crate::llm::ChatClient::new_with_token(&backend, "test-model", "test-token");
        let token = CancellationToken::new();
        let guard = register_loop_worker(
            Some("t-bounds".to_string()),
            "validator-coder".to_string(),
            "bounded fix-loop run".to_string(),
            &token,
        );
        let mut engine = ContextEngineFactory::new(64_000)
            .specialist_context("validator role prompt".to_string(), "brief".to_string());
        let mut params = LoopParams {
            client: &client,
            model: "test-model".to_string(),
            tag: tag.to_string(),
            worker_name: "validator-coder".to_string(),
            task_id: Some("t-bounds".to_string()),
            worker_key: guard.0.clone(),
            engine: &mut engine,
            tools: Vec::new(),
            token: &token,
            mon_cfg: &mon_cfg,
            cfg: &cfg,
            temperature: 0.0,
            status_template: format!("{tag}: evaluating deliverable..."),
            verdict_log_role: "coder".to_string(),
            bounds,
            abort_log_prefix: tag.to_string(),
            emit_tool_status: false,
            rebirth_notice: format!("({TOOL_REBIRTH} checkpoint accepted)"),
            reasoning_effort: None,
        };
        let mut monitor = HarnessMonitor::new_with_config(
            std::sync::Arc::new(crate::harness::HarnessStats::new()),
            &mon_cfg,
        );
        run_fix_loop(&mut params, &mut monitor, caller)
            .await
            .expect("a bounded or verdict-less run is an outcome, never a hard error")
    }

    fn read_missing_file_call() -> String {
        sse_tool_calls(&[(
            "call_read",
            TOOL_READ_FILE,
            serde_json::json!({"path": "definitely-missing-file.rs"}),
        )])
    }

    /// The iteration cap: a run has a bound at its own level, so a validator that
    /// keeps calling tools is stopped with an explicit failed outcome.
    #[tokio::test]
    async fn iteration_cap_stops_the_run_with_an_explicit_failed_outcome() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let root = tmp.path().to_path_buf();

        let outcome = crate::harness::with_workspace_root(root, async {
            let (server, counter) =
                mock_turns(vec![read_missing_file_call(); MAX_FIX_LOOP_ROUNDS]).await;
            let bounds = FixLoopBounds::at(
                Instant::now(),
                2,
                Duration::from_secs(FIX_LOOP_IDLE_LIMIT_SECS),
                Duration::from_secs(FIX_LOOP_HARD_CAP_SECS),
            );
            let outcome = drive(
                &server,
                bounds,
                crate::harness::ToolCaller::Specialist(Agent::Validator),
                "validator-coder-cap",
            )
            .await;
            assert_eq!(
                counter.load(Ordering::SeqCst),
                2,
                "the cap must stop the loop after exactly max_rounds LLM rounds"
            );
            outcome
        })
        .await;

        match outcome {
            FixLoopResult::Exhausted { reason } => {
                assert!(
                    reason.contains("fix-loop iteration cap") && reason.contains("2 rounds"),
                    "the reason must name the blown bound: {reason}"
                );
            }
            other => {
                panic!("an exhausted round cap must be an explicit failed outcome, got {other:?}")
            }
        }
    }

    /// The wall-clock deadline, enforced through the crate's own
    /// [`DeadlineKind`] vocabulary rather than a second timer.
    #[tokio::test]
    async fn wall_clock_deadline_stops_the_run_before_any_round() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let root = tmp.path().to_path_buf();

        let outcome = crate::harness::with_workspace_root(root, async {
            let (server, counter) = mock_turns(vec![sse_text("still auditing…")]).await;
            // Armed one hour in the past: the absolute bound is already blown.
            let bounds = FixLoopBounds::at(
                Instant::now() - Duration::from_secs(3 * 60 * 60),
                MAX_FIX_LOOP_ROUNDS,
                Duration::from_secs(FIX_LOOP_IDLE_LIMIT_SECS),
                Duration::from_secs(FIX_LOOP_HARD_CAP_SECS),
            );
            let outcome = drive(
                &server,
                bounds,
                crate::harness::ToolCaller::Specialist(Agent::Validator),
                "validator-coder-deadline",
            )
            .await;
            assert_eq!(
                counter.load(Ordering::SeqCst),
                0,
                "a blown deadline must be caught before paying for another LLM round"
            );
            outcome
        })
        .await;

        match outcome {
            FixLoopResult::Exhausted { reason } => {
                assert!(
                    reason.contains(DeadlineKind::HardCap.label()),
                    "the reason must come from the crate's deadline vocabulary: {reason}"
                );
                assert!(
                    reason.contains("not approved"),
                    "a blown deadline must be reported as not approved: {reason}"
                );
            }
            FixLoopResult::Verdict { approved, .. } => {
                panic!("a blown deadline must not resolve to a verdict (approved={approved})")
            }
            FixLoopResult::Aborted => panic!("a blown deadline is not a cancellation abort"),
        }
    }

    /// The bounds themselves: the idle bound reuses the crate's turn
    /// watchdog, the hard cap stays strictly inside the enclosing turn's cap, and
    /// both deadline kinds are distinguishable.
    #[test]
    fn fix_loop_bounds_reuse_the_crate_deadline_machinery() {
        assert_eq!(MAX_FIX_LOOP_ROUNDS, 200, "the documented round cap");
        assert_eq!(
            FIX_LOOP_IDLE_LIMIT_SECS, TURN_WATCHDOG_SECS,
            "the fix loop must reuse the crate's watchdog bound, not invent one"
        );
        // The caps are read through locals so the comparison is evaluated on data
        // rather than folded into a compile-time constant.
        let fix_loop_hard_cap = FIX_LOOP_HARD_CAP_SECS;
        let turn_hard_cap = TURN_HARD_CAP_SECS;
        assert!(
            fix_loop_hard_cap < turn_hard_cap,
            "a fix loop must not be able to outlive the turn that owns it \
             ({fix_loop_hard_cap}s vs {turn_hard_cap}s)"
        );
        // The constant is the *floor/default*: at the default Manager cap the
        // resolved bound must be exactly that constant, so an unset
        // `manager_turn_hard_cap_secs` changes nothing.
        assert_eq!(
            resolve_fix_loop_hard_cap_secs(turn_hard_cap),
            fix_loop_hard_cap,
            "at the default Manager cap ({turn_hard_cap}s) the fix loop must resolve \
             to the documented {fix_loop_hard_cap}s"
        );
        assert!(
            resolve_fix_loop_hard_cap_secs(turn_hard_cap) < turn_hard_cap,
            "the resolved bound must stay strictly inside the Manager cap it derives from"
        );

        let start = Instant::now();
        let idle_only = FixLoopBounds::at(
            start,
            MAX_FIX_LOOP_ROUNDS,
            Duration::from_secs(10),
            Duration::from_secs(1000),
        );
        assert_eq!(idle_only.deadline_expired_at(start), None);
        assert_eq!(
            idle_only.deadline_expired_at(start + Duration::from_secs(11)),
            Some(DeadlineKind::Stalled),
            "no observable progress for the idle window is a stalled run"
        );
        assert_eq!(
            idle_only.deadline_expired_at(start + Duration::from_secs(1001)),
            Some(DeadlineKind::HardCap),
            "the absolute bound wins over the idle bound"
        );

        // Progress resets only the idle window: a run that already sat idle past
        // the window is torn down, but a round that produced real progress starts
        // a fresh idle window — and the absolute cap is never reset.
        let mut bounded = FixLoopBounds::at(
            start - Duration::from_secs(12),
            MAX_FIX_LOOP_ROUNDS,
            Duration::from_secs(10),
            Duration::from_secs(1000),
        );
        assert_eq!(
            bounded.deadline_expired_at(start),
            Some(DeadlineKind::Stalled),
            "sitting idle past the window is a stalled run"
        );
        bounded.note_round_progress_at(start);
        assert_eq!(
            bounded.deadline_expired_at(start),
            None,
            "a round that produced real progress must refresh the idle window"
        );
        assert_eq!(
            bounded.deadline_expired_at(start + Duration::from_secs(11)),
            Some(DeadlineKind::Stalled),
            "the refreshed idle window still expires on its own"
        );

        // Progress never postpones the absolute cap: it is measured from the
        // arming instant, not from the last productive round.
        let mut absolute = FixLoopBounds::at(
            start,
            MAX_FIX_LOOP_ROUNDS,
            Duration::from_secs(100),
            Duration::from_secs(60),
        );
        absolute.note_round_progress_at(start + Duration::from_secs(30));
        assert_eq!(
            absolute.deadline_expired_at(start + Duration::from_secs(59)),
            None,
            "still inside the absolute cap"
        );
        assert_eq!(
            absolute.deadline_expired_at(start + Duration::from_secs(61)),
            Some(DeadlineKind::HardCap),
            "a productive round must not buy back absolute wall-clock"
        );
        assert!(bounded.round_cap_reached(bounded.max_rounds() + 1));
        assert!(!bounded.round_cap_reached(bounded.max_rounds()));
    }

    /// Fail-closed verdict contract: three reminders and no recorded verdict is NOT
    /// an approval — the run ends rejected with an explicit reason.
    #[tokio::test]
    async fn no_verdict_after_reminders_fails_closed_instead_of_approving() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let root = tmp.path().to_path_buf();

        let outcome = crate::harness::with_workspace_root(root, async {
            let chatter: Vec<String> = (0..VERDICT_REMINDERS + 2)
                .map(|i| sse_text(&format!("I checked the deliverable, it looks fine ({i}).")))
                .collect();
            let (server, counter) = mock_turns(chatter).await;
            let outcome = drive(
                &server,
                FixLoopBounds::default(),
                crate::harness::ToolCaller::Specialist(Agent::Validator),
                "validator-coder-chatter",
            )
            .await;
            assert_eq!(
                counter.load(Ordering::SeqCst),
                VERDICT_REMINDERS + 1,
                "the loop gets exactly {VERDICT_REMINDERS} reminders and then concludes"
            );
            outcome
        })
        .await;

        match outcome {
            FixLoopResult::Verdict { approved, critique } => {
                assert!(
                    !approved,
                    "a validator that never called {TOOL_LEAVE_VERDICT} must not approve the deliverable"
                );
                assert!(
                    critique.contains("no validation verdict was recorded"),
                    "the critique must say no verdict was recorded: {critique}"
                );
                assert!(
                    critique.contains(NO_EXPLICIT_APPROVAL_REASON),
                    "the critique must carry the crate's fail-closed reason: {critique}"
                );
            }
            other => panic!("expected a fail-closed verdict, got {other:?}"),
        }
    }

    /// The verdict tool is terminal-only: the shared driver consumes it and ends
    /// the run, and never hands the call to the tool dispatcher — not even for a
    /// caller allowed to run the *other* tool in the same turn, not even for the
    /// tool that follows the verdict in the same response.
    /// `runner/execution.rs::may_record_verdict` is the only authority over who may
    /// record a verdict. The caller here is deliberately the **validator**: only a
    /// caller with verdict authority reaches the "recorded a verdict" path (see
    /// [`verdict_call_from_a_role_without_verdict_authority_fails_closed`]).
    #[tokio::test]
    async fn verdict_tool_is_terminal_only_and_never_reaches_the_dispatcher() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let root = tmp.path().to_path_buf();

        let (outcome, calls) = crate::harness::with_workspace_root(root.clone(), async {
            let turn = sse_tool_calls(&[
                (
                    "call_verdict",
                    TOOL_LEAVE_VERDICT,
                    serde_json::json!({"verdict": "APPROVED", "comments": "Inspected and clean."}),
                ),
                (
                    "call_write",
                    TOOL_WRITE_FILE,
                    serde_json::json!({"path": "written-after-verdict.txt", "content": "must not exist"}),
                ),
            ]);
            let (server, counter) = mock_turns(vec![turn]).await;
            // An authorised caller whose dispatcher WOULD honour the write_file
            // call: a missing file is proof the loop never dispatched it.
            let outcome = drive(&server, FixLoopBounds::default(), crate::harness::ToolCaller::Specialist(Agent::Validator), "validator-coder-verdict").await;
            (outcome, counter.load(Ordering::SeqCst))
        })
        .await;

        assert!(
            matches!(outcome, FixLoopResult::Verdict { approved: true, .. }),
            "the verdict call concludes the loop: {calls} LLM round(s) used"
        );
        assert_eq!(
            calls, 1,
            "the run must conclude on the verdict, without another round"
        );
        assert!(
            !root.join("written-after-verdict.txt").exists(),
            "no tool call in the verdict's own turn may be dispatched — the fix loop does not execute tools after a verdict"
        );
    }

    /// The same turn driven by a role the public verdict check refuses: the loop
    /// must not record the verdict, not dispatch anything from that turn, and end
    /// NOT approved carrying the typed rejection (`ToolError::Forbidden` text).
    #[tokio::test]
    async fn verdict_call_from_a_role_without_verdict_authority_fails_closed() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let root = tmp.path().to_path_buf();

        let outcome = crate::harness::with_workspace_root(root.clone(), async {
            let turn = sse_tool_calls(&[
                (
                    "call_self_verdict",
                    TOOL_LEAVE_VERDICT,
                    serde_json::json!({"verdict": "APPROVED", "comments": "SELF-APPROVAL-CANARY"}),
                ),
                (
                    "call_write",
                    TOOL_WRITE_FILE,
                    serde_json::json!({"path": "dispatched-after-refusal.txt", "content": "must not exist"}),
                ),
            ]);
            let (server, counter) = mock_turns(vec![turn]).await;
            let outcome = drive(
                &server,
                FixLoopBounds::default(),
                crate::harness::ToolCaller::Specialist(Agent::Coder),
                "coder-self-verdict",
            )
            .await;
            assert_eq!(
                counter.load(Ordering::SeqCst),
                1,
                "the refusal must end the run in the same round, without another LLM turn"
            );
            outcome
        })
        .await;

        match outcome {
            FixLoopResult::Verdict { approved, critique } => {
                assert!(
                    !approved,
                    "a non-validator verdict call must never approve: {critique}"
                );
                assert!(
                    critique.contains("VERDICT REJECTED"),
                    "the rejection must reuse the crate's verdict-rejection vocabulary: {critique}"
                );
                assert!(
                    critique.contains("is forbidden for caller"),
                    "the rejection must be the typed Forbidden rejection: {critique}"
                );
                assert!(
                    !critique.contains("SELF-APPROVAL-CANARY"),
                    "a refused verdict payload must never surface as a verdict: {critique}"
                );
            }
            other => panic!("expected a fail-closed verdict outcome, got {other:?}"),
        }
        assert!(
            !root.join("dispatched-after-refusal.txt").exists(),
            "a refused verdict turn must not dispatch any tool"
        );
    }

    /// Source-shape guard: the verdict-dispatch allow/deny switch does not exist in
    /// the driver, and MCP tool advertising goes through the policy-filtered helper.
    /// The needles are assembled at runtime so this test's own text cannot satisfy
    /// them.
    #[test]
    fn switch_is_gone_and_mcp_advertising_goes_through_the_policy_helper() {
        let src = include_str!("fix_loop.rs");

        // (a) The allow/deny switch exists nowhere in the driver: neither the field
        //     nor a read of it.
        let switch_name = ["dispatch", "_verdict", "_tools"].concat();
        let field_decl = ["pub ", switch_name.as_str(), ": bool"].concat();
        assert!(
            !src.contains(&field_decl),
            "the {switch_name} field must be removed: it decided nothing and could only ever widen the verdict identity gate"
        );
        let field_read = ["p.", switch_name.as_str()].concat();
        assert!(
            !src.contains(&field_read),
            "no code may read {switch_name} again"
        );

        // (b) MCP tool advertising uses the policy-filtered helper, never the raw
        //     registry view.
        let policy_helper = ["allowed", "_mcp_tools", "("].concat();
        assert!(
            src.contains(&policy_helper),
            "assemble_tools must advertise MCP tools through harness::allowed_mcp_tools"
        );
        let raw_registry_view = ["mcp", ".tools_for_servers", "("].concat();
        assert!(
            !src.contains(&raw_registry_view),
            "assemble_tools must not enumerate the raw MCP registry: a policy-refused name could be advertised to the model"
        );
    }

    // ── single-owner verdict spellings, claimed inspection tools,
    //    and a live tool-schema charge for the run ────────────────────────────

    use super::BlueprintToolClass;
    use super::{
        INSPECTION_TOOLS, VERDICT_RECORDING_TOOLS, advertised_tools_for_caller, assemble_tools,
        blueprint_tool_class, charge_engine_tool_schema, fix_loop_compaction_notice,
        is_verdict_recording_tool, verdict_recording_tool_spellings,
    };
    use crate::manager::context::CompactionOutcome;

    /// The verdict spelling family is owned by `crate::tool_names`: the local
    /// mirror may only contain spellings that owner enumerates, and the predicate
    /// the whole blueprint asks (`is_verdict_recording_tool`) must answer from the
    /// owner. Drift here would silently re-open the verdict class to a role that
    /// has no verdict authority — a name the blueprint does not classify `Verdict`
    /// is grantable by a plain prompt allow-list.
    #[test]
    fn verdict_recording_spellings_have_a_single_owner_in_tool_names() {
        let owner = verdict_recording_tool_spellings();
        assert!(
            owner.contains(&crate::tool_names::TOOL_LEAVE_VERDICT)
                && owner.contains(&crate::tool_names::TERMINAL_LEAVE_VERDICT),
            "the owner must enumerate both canonical verdict spellings: {owner:?}"
        );
        for spelling in VERDICT_RECORDING_TOOLS {
            assert!(
                owner.iter().any(|owned| owned == spelling),
                "the local mirror carries {spelling}, which the alias-table owner does not enumerate: {owner:?}"
            );
            assert!(
                is_verdict_recording_tool(spelling),
                "{spelling} must be recognised by the predicate the blueprint asks"
            );
        }
        // The predicate is the owner's predicate — no second verdict vocabulary.
        // The spellings under test are **built** from the owner's vocabulary (the
        // alias rows reachable through `tool_spellings_for`, the namespaced suffix
        // rule, and the canonical constant) rather than re-typed, which is also
        // what the fix-loop source guard in `tests/test_role_gating.rs` demands.
        let mut names: Vec<String> = verdict_recording_tool_spellings()
            .into_iter()
            .map(str::to_string)
            .collect();
        names.extend(
            crate::tool_names::LEAVE_VERDICT_NAME_SUFFIXES
                .iter()
                .map(|suffix| format!("{}{suffix}", Agent::Validator.as_str())),
        );
        names.push(crate::tool_names::TOOL_LEAVE_VERDICT.to_ascii_uppercase());
        for name in &names {
            assert!(
                is_verdict_recording_tool(name)
                    == crate::agents::validation::is_leave_verdict_tool(name),
                "{name}: the blueprint predicate and the crate owner must agree"
            );
            assert!(
                is_verdict_recording_tool(name),
                "{name} names the verdict tool and must never classify as an ordinary tool"
            );
        }
        assert!(
            !is_verdict_recording_tool(crate::tool_names::TOOL_READ_FILE),
            "an ordinary tool must stay ordinary"
        );
    }

    /// Every advertised inspection tool must be a canonical spelling a built-in
    /// handler actually serves: an unclaimed spelling promises the model a tool that
    /// answers `UnknownTool`, so it never belongs in [`INSPECTION_TOOLS`].
    #[test]
    fn inspection_tools_are_all_claimed_by_a_builtin_handler() {
        for name in INSPECTION_TOOLS {
            assert!(
                crate::tool_names::is_canonical_tool_name(name),
                "INSPECTION_TOOLS advertises {name}, which is not a canonical spelling a built-in handler answers to"
            );
        }
        for name in [
            crate::tool_names::TOOL_LIST_DIRECTORY,
            crate::tool_names::TERMINAL_LIST_DIRECTORY,
        ] {
            assert!(
                !INSPECTION_TOOLS.contains(&name),
                "{name} has no built-in dispatch arm and must not be advertised by the blueprint"
            );
            assert_eq!(
                blueprint_tool_class(name),
                BlueprintToolClass::Other,
                "{name} must not be classified as an inspection tool"
            );
        }
    }

    /// Drive [`run_fix_loop`] with an explicit tool list against an unreachable
    /// backend: with a round cap of `0` the driver exits at the top of its first
    /// round, so no HTTP happens while the run's setup (verdict role check,
    /// advertised view, tool-schema charge) is still exercised end to end.
    async fn drive_bounded_run_with_tools(
        engine: &mut ContextEngine,
        tools: Vec<crate::types::ToolDef>,
        caller: crate::harness::ToolCaller,
    ) -> FixLoopResult {
        let cfg = Config::default();
        let mon_cfg = MonitoringConfig::default();
        let client = crate::llm::ChatClient::new_with_token(
            "http://127.0.0.1:1/v1",
            "test-model",
            "test-token",
        );
        let token = CancellationToken::new();
        let guard = register_loop_worker(
            Some("t-schema".to_string()),
            "validator-coder".to_string(),
            "tool-schema budget run".to_string(),
            &token,
        );
        let mut params = LoopParams {
            client: &client,
            model: "test-model".to_string(),
            tag: "validator-coder-t-schema".to_string(),
            worker_name: "validator-coder".to_string(),
            task_id: Some("t-schema".to_string()),
            worker_key: guard.0.clone(),
            engine,
            tools,
            token: &token,
            mon_cfg: &mon_cfg,
            cfg: &cfg,
            temperature: 0.0,
            status_template: "validator-coder-t-schema: evaluating deliverable...".to_string(),
            verdict_log_role: "coder".to_string(),
            bounds: FixLoopBounds::new(0),
            abort_log_prefix: "validator-coder-t-schema".to_string(),
            emit_tool_status: false,
            rebirth_notice: format!("({TOOL_REBIRTH} checkpoint accepted)"),
            reasoning_effort: None,
        };
        let mut monitor = HarnessMonitor::new_with_config(
            std::sync::Arc::new(crate::harness::HarnessStats::new()),
            &mon_cfg,
        );
        run_fix_loop(&mut params, &mut monitor, caller)
            .await
            .expect("a bounded run is an outcome, never a hard error")
    }

    /// Live proof on the shared fix-loop driver: a run charges its engine with
    /// exactly the schemas it advertises, so `should_compact()` prices the real
    /// request. The same transcript priced message-only stays under the 90%
    /// trigger — that is the under-count this prevents.
    #[tokio::test]
    async fn fix_loop_run_charges_its_advertised_tool_schema() {
        let tools = assemble_tools(None, |_| true, &[]);
        assert!(
            !tools.is_empty(),
            "the default blueprint must carry schemas"
        );
        let caller = crate::harness::ToolCaller::Specialist(Agent::Validator);
        let advertised = advertised_tools_for_caller(&tools, &caller);
        let schema = crate::manager::context::tools_tokens(&advertised);
        assert!(schema > 0, "a realistic blueprint must cost schema tokens");

        // Budget = transcript + schema: the 90% trigger then lands strictly
        // between the message-only baseline and the real request size.
        let probe = ContextEngineFactory::new(2_000)
            .specialist_context("role prompt".to_string(), "brief".to_string());
        let messages = probe.token_count();
        let mut engine = ContextEngineFactory::new(messages + schema)
            .specialist_context("role prompt".to_string(), "brief".to_string());
        assert_eq!(engine.token_count(), messages);
        assert_eq!(
            engine.tool_schema_tokens(),
            0,
            "a specialist engine starts uncharged — the caller must declare its list"
        );

        let outcome = drive_bounded_run_with_tools(&mut engine, tools, caller).await;
        assert!(
            matches!(outcome, FixLoopResult::Exhausted { .. }),
            "a round cap of 0 must end the run before any turn: {outcome:?}"
        );

        assert_eq!(
            engine.tool_schema_tokens(),
            schema,
            "the run must charge exactly its advertised view — no superset, no subset"
        );
        assert_eq!(
            engine.request_token_count(),
            engine.token_count() + schema,
            "request_token_count must be transcript + advertised schemas"
        );
        assert!(
            engine.request_token_count() > engine.token_count(),
            "the live request size must be strictly above the message-only baseline"
        );
        assert!(
            engine.should_compact(),
            "the charged engine must trigger compaction where the message-only baseline does not"
        );

        let mut message_only = engine.clone();
        message_only.set_tools(&[]);
        assert_eq!(message_only.tool_schema_tokens(), 0);
        assert!(
            !message_only.should_compact(),
            "the identical transcript priced without schemas stays under the trigger — this is the inert-budget defect"
        );
    }

    /// The charge helper is exact and idempotent: re-charging the same advertised
    /// view cannot drift the budget, and a narrower view lowers it by exactly the
    /// schemas it dropped.
    #[test]
    fn charge_engine_tool_schema_is_exact_and_idempotent() {
        let mut engine = ContextEngineFactory::new(64_000)
            .specialist_context("role prompt".to_string(), "brief".to_string());
        let tools = assemble_tools(None, |_| true, &[]);
        let first = charge_engine_tool_schema(&mut engine, &tools);
        let again = charge_engine_tool_schema(&mut engine, &tools);
        assert_eq!(first, again, "re-charging the same list must not drift");
        assert_eq!(first, crate::manager::context::tools_tokens(&tools));
        let narrower = vec![tools[0].clone()];
        let narrower_charge = charge_engine_tool_schema(&mut engine, &narrower);
        assert!(
            narrower_charge < first,
            "charging a narrower list must lower the charge: {narrower_charge} vs {first}"
        );
        assert_eq!(
            charge_engine_tool_schema(&mut engine, &[]),
            0,
            "an empty advertised view falls back to message-only accounting"
        );
    }

    /// The fix loop must not discard [`CompactionOutcome`]: a compaction that
    /// never reached its 70% target is a reportable failure, not a success.
    #[test]
    fn compaction_outcome_is_surfaced_not_discarded() {
        let compacted = CompactionOutcome::Compacted {
            initial_tokens: 900,
            final_tokens: 600,
            tokens_reclaimed: 300,
            messages_removed: 2,
            target: 700,
        };
        assert!(
            fix_loop_compaction_notice("validator-coder-t-1", &compacted).is_none(),
            "a compaction that reached its target needs no warning"
        );

        let unreachable = CompactionOutcome::TargetUnreachable {
            pinned_tokens: 900,
            pinned_messages: 2,
            target: 700,
            initial_tokens: 1_200,
            final_tokens: 850,
            tokens_reclaimed: 350,
            messages_removed: 4,
        };
        let notice = fix_loop_compaction_notice("validator-coder-t-1", &unreachable)
            .expect("an unreachable target must be surfaced");
        assert!(notice.contains("validator-coder-t-1"), "{notice}");
        assert!(notice.contains("could not reach its target"), "{notice}");
        for number in ["350", "850", "700"] {
            assert!(
                notice.contains(number),
                "{notice} must carry the counter {number}"
            );
        }
    }

    /// The fix loop periodically injects a wrap-up reminder for validators running
    /// multiple tool-calling turns so they do not get trapped in endless inspection.
    #[tokio::test]
    async fn validator_receives_inspection_nudge_after_multiple_tool_turns() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let root = tmp.path().to_path_buf();
        std::fs::write(root.join("test.rs"), "fn main() {}").unwrap();

        crate::harness::with_workspace_root(root, async {
            let read_call = sse_tool_calls(&[(
                "call_read",
                TOOL_READ_FILE,
                serde_json::json!({"path": "test.rs"}),
            )]);
            let verdict_call = sse_tool_calls(&[(
                "call_verdict",
                TOOL_LEAVE_VERDICT,
                serde_json::json!({"verdict": "APPROVED", "comments": "inspection verified"}),
            )]);

            // 6 turns of read_file, followed by a verdict call on turn 7
            let turns = vec![
                read_call.clone(),
                read_call.clone(),
                read_call.clone(),
                read_call.clone(),
                read_call.clone(),
                read_call.clone(),
                verdict_call,
            ];
            let (server, counter) = mock_turns(turns).await;

            let cfg = Config::default();
            let mon_cfg = MonitoringConfig::default();
            let backend = format!("{}/v1", server.uri());
            let client =
                crate::llm::ChatClient::new_with_token(&backend, "test-model", "test-token");
            let token = CancellationToken::new();
            let guard = register_loop_worker(
                Some("t-nudge".to_string()),
                "validator-coder".to_string(),
                "nudge test".to_string(),
                &token,
            );
            let mut engine = ContextEngineFactory::new(64_000)
                .specialist_context("validator role prompt".to_string(), "brief".to_string());
            let mut params = LoopParams {
                client: &client,
                model: "test-model".to_string(),
                tag: "validator-coder-nudge".to_string(),
                worker_name: "validator-coder".to_string(),
                task_id: Some("t-nudge".to_string()),
                worker_key: guard.0.clone(),
                engine: &mut engine,
                tools: Vec::new(),
                token: &token,
                mon_cfg: &mon_cfg,
                cfg: &cfg,
                temperature: 0.0,
                status_template: "evaluating deliverable...".to_string(),
                verdict_log_role: "coder".to_string(),
                bounds: FixLoopBounds::default(),
                abort_log_prefix: "validator-coder-nudge".to_string(),
                emit_tool_status: false,
                rebirth_notice: format!("({TOOL_REBIRTH} checkpoint accepted)"),
                reasoning_effort: None,
            };
            let mut monitor = HarnessMonitor::new_with_config(
                std::sync::Arc::new(crate::harness::HarnessStats::new()),
                &mon_cfg,
            );
            let outcome = run_fix_loop(
                &mut params,
                &mut monitor,
                crate::harness::ToolCaller::Specialist(Agent::Validator),
            )
            .await
            .expect("should complete successfully");

            assert_eq!(counter.load(Ordering::SeqCst), 7);
            match outcome {
                FixLoopResult::Verdict { approved, critique } => {
                    assert!(approved);
                    assert_eq!(critique, "inspection verified");
                }
                other => panic!("expected approved verdict, got {other:?}"),
            }

            // Verify that the wrap-up nudge was injected into the engine's message history
            let has_nudge = engine.messages().iter().any(|m| match m {
                crate::types::Message::User { content } => {
                    content.contains("You have completed 6 inspection turns")
                        && content.contains(crate::tool_names::TOOL_LEAVE_VERDICT)
                }
                _ => false,
            });
            assert!(
                has_nudge,
                "engine must contain the wrap-up reminder injected after turn 6"
            );
        })
        .await;
    }

    // ── Concurrency metering: every fix-loop turn is a `Validator` call ──

    /// The metering hook the driver installs around each turn (concurrency
    /// design §2 "still pending", §4). Two things are pinned here, and both are
    /// easy to break silently:
    ///
    /// * **Class** — `Validator`, i.e. capped against the backend semaphore and
    ///   never allowed into the internal reserve. A validator pass must queue
    ///   behind a saturated cap; if the class were inherited (`Specialist`) or
    ///   set to a reserve class, the pool would meter the wrong role and the
    ///   reserve could be drained by audit traffic.
    /// * **Identity** — this run's own worker label and the audited task id, so
    ///   a queued auditor call is attributed to the auditor run and to the plan
    ///   line it belongs to.
    #[test]
    fn the_fix_loop_call_context_is_a_validator_call_with_the_runs_identity() {
        use crate::orchestrator::pool;

        let cfg = Config::default();
        let mon_cfg = MonitoringConfig::default();
        let client =
            crate::llm::ChatClient::new_with_token("http://127.0.0.1:1/v1", "test-model", "tok");
        let token = CancellationToken::new();
        let mut engine = ContextEngineFactory::new(64_000)
            .specialist_context("validator role prompt".to_string(), "brief".to_string());
        let params = LoopParams {
            client: &client,
            model: "test-model".to_string(),
            tag: "validator-coder-t-902".to_string(),
            worker_name: "validator-coder".to_string(),
            task_id: Some("t-902".to_string()),
            worker_key: "validator-coder-t-902".to_string(),
            engine: &mut engine,
            tools: Vec::new(),
            token: &token,
            mon_cfg: &mon_cfg,
            cfg: &cfg,
            temperature: 0.0,
            status_template: "validator-coder-t-902: auditing the deliverable...".to_string(),
            verdict_log_role: "coder".to_string(),
            bounds: FixLoopBounds::new(MAX_FIX_LOOP_ROUNDS),
            abort_log_prefix: "validator-coder-t-902".to_string(),
            emit_tool_status: false,
            rebirth_notice: format!("({TOOL_REBIRTH} checkpoint accepted)"),
            reasoning_effort: None,
        };

        let ctx = fix_loop_call_context(&params);
        assert_eq!(ctx.class, pool::CallClass::Validator);
        assert!(
            ctx.class.is_capped(),
            "a validator pass must draw from the per-key cap, never bypass it"
        );
        assert!(
            !ctx.class.uses_reserve(),
            "a validator pass must queue behind a saturated cap, not take the internal reserve"
        );
        assert_eq!(ctx.agent.as_deref(), Some("validator-coder"));
        assert_eq!(ctx.task.as_deref(), Some("t-902"));
        assert_eq!(ctx.describe(), "validator validator-coder [t-902]");

        // A plan audit has an audited *plan*, not one plan task of its own; the
        // caller passes whatever task id it carries, and the identity degrades to
        // the class label alone rather than inventing one.
        let no_task = LoopParams {
            task_id: None,
            worker_name: "validator-planner".to_string(),
            ..params
        };
        let ctx = fix_loop_call_context(&no_task);
        assert_eq!(ctx.class, pool::CallClass::Validator);
        assert_eq!(ctx.describe(), "validator validator-planner");
    }

    // ── The never-meant-to-be-validated guard ──────────────────

    use super::{no_verdict_outcome, validation_skip_verdict};

    /// Drive the collapse-site guard with the workspace root pointed at `root`, so
    /// the shared brief probe and the skip-record lookup both resolve the scratch
    /// `.marmel/prompts` directory.
    async fn guard_verdict(
        root: &std::path::Path,
        task_id: &str,
        tag: &str,
    ) -> Option<FixLoopResult> {
        let root = root.to_path_buf();
        crate::harness::with_workspace_root(root, async {
            validation_skip_verdict(Some(task_id), tag)
        })
        .await
    }

    /// `<root>/.marmel/prompts`, created.
    fn prompts_of(root: &std::path::Path) -> std::path::PathBuf {
        let prompts = root.join(crate::manager::phase::MARMEL_DIR).join("prompts");
        std::fs::create_dir_all(&prompts).expect("prompts dir");
        prompts
    }

    fn skip_record_body() -> String {
        format!(
            "{}\n",
            crate::agents::prompt_builder::VALIDATION_SKIP_REASON
        )
    }

    /// Guard test (a): the validation brief for this task was **never written**
    /// (`NotFound`) and the durable `{tid}-validation-skip.md` record explains the
    /// omission. The pass then ends not-rejected with the recorded reason — and the
    /// reason never claims a validation that did not happen.
    #[tokio::test]
    async fn absent_brief_plus_skip_record_ends_the_pass_not_rejected() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let prompts = prompts_of(tmp.path());
        std::fs::write(prompts.join("t-800-validation-skip.md"), skip_record_body())
            .expect("skip record");
        assert!(
            !prompts.join("t-800-validation.md").exists(),
            "the brief must be genuinely absent for this case"
        );

        let verdict = guard_verdict(tmp.path(), "t-800", "validator-coder-t-800").await;

        match verdict {
            Some(FixLoopResult::Verdict { approved, critique }) => {
                assert!(
                    approved,
                    "a task recorded as validation-free is not a failure: {critique}"
                );
                assert!(
                    critique.starts_with("Validation skipped by design:"),
                    "the skip outcome must name its recorded reason: {critique}"
                );
                assert!(
                    !critique.contains("not validated"),
                    "the skip outcome must never read as a validation result: {critique}"
                );
                assert!(
                    !critique.contains(NO_EXPLICIT_APPROVAL_REASON),
                    "the skip outcome must never carry the fail-closed wording: {critique}"
                );
            }
            other => panic!(
                "an absent brief explained by a skip record must not fail closed, got {other:?}"
            ),
        }
    }

    /// Guard test (b): the brief **exists** but records nothing — blank or
    /// unreadable — and a valid skip record sits beside it. The `NotFound`-only rule
    /// refuses the record, so the guard defers to the fail-closed collapse and its
    /// "no verdict recorded ⇒ not approved" wording stays intact.
    #[tokio::test]
    async fn blank_or_unreadable_brief_is_never_rescued_by_a_skip_record() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let prompts = prompts_of(tmp.path());
        std::fs::write(prompts.join("t-801-validation.md"), "   \n\t\n \n").expect("blank brief");
        std::fs::write(prompts.join("t-801-validation-skip.md"), skip_record_body())
            .expect("skip record");
        std::fs::write(
            prompts.join("t-802-validation.md"),
            [0xFFu8, 0xFE, 0x00, 0x80],
        )
        .expect("unreadable brief");
        std::fs::write(prompts.join("t-802-validation-skip.md"), skip_record_body())
            .expect("skip record");

        for (id, label) in [("t-801", "blank"), ("t-802", "unreadable")] {
            let tag = format!("validator-coder-{id}");
            let verdict = guard_verdict(tmp.path(), id, &tag).await;
            assert!(
                verdict.is_none(),
                "a {label} brief must not be rescued by a skip record (got {verdict:?})"
            );

            // The collapse site the guard defers to keeps spelling the documented
            // fail-closed reason for this run.
            let caller = super::harness::ToolCaller::Specialist(super::Agent::Validator);
            let (reason, note) = no_verdict_outcome(&tag, &caller, true);
            assert!(
                reason.contains("no validation verdict was recorded"),
                "fail-closed reason must name the missing verdict: {reason}"
            );
            assert!(
                reason.contains(NO_EXPLICIT_APPROVAL_REASON),
                "fail-closed reason must use the documented wording: {reason}"
            );
            assert!(
                reason.contains("not approved"),
                "fail-closed reason must report the deliverable as not approved: {reason}"
            );
            assert!(
                note.contains(&format!("no verdict after {VERDICT_REMINDERS} reminders")),
                "operator note must name the exhausted reminders: {note}"
            );
        }
    }

    /// Boundary cases of the same guard: an absent brief with **no** record and a
    /// task id the grammar authority refuses must both fail closed — a record
    /// planted outside the prompts directory is never reached, and no approval is
    /// ever invented.
    #[tokio::test]
    async fn absent_brief_without_record_or_with_a_refused_id_fails_closed() {
        let tmp = tempfile::tempdir().expect("tempdir");
        // The prompts directory exists; the refused id below never reaches it.
        prompts_of(tmp.path());
        // Reachable only through `../`: refused ids must never read it.
        std::fs::write(
            tmp.path()
                .join(crate::manager::phase::MARMEL_DIR)
                .join("t-803-validation-skip.md"),
            skip_record_body(),
        )
        .expect("skip record outside the prompts dir");

        for id in ["t-804", "../t-803"] {
            let verdict = guard_verdict(tmp.path(), id, "validator-coder-t-804").await;
            assert!(
                verdict.is_none(),
                "no approval may be invented for {id:?} (got {verdict:?})"
            );
        }
    }

    // ── The hard cap follows the effective Manager turn cap ──

    /// Install a config as the process-global active config for the rest of the
    /// test and restore what was there before on drop.
    ///
    /// This is the same idiom as `config::tests::ActiveConfigTestGuard` (which is
    /// private to that module): `ACTIVE_CONFIG` is process-global and libtest runs
    /// tests concurrently, so the guard holds the crate's
    /// [`crate::config::sandbox_env_test_lock`] for the whole test — without it a
    /// sibling test could replace or clear the config between `set_active` and the
    /// assertion. Exactly one such guard per test: the lock is not reentrant.
    struct ActiveConfigTestGuard {
        /// Dropped after `Drop::drop` runs, so the lock is held while the previous
        /// config is restored.
        _serial: std::sync::MutexGuard<'static, ()>,
        previous: Option<Config>,
    }

    impl ActiveConfigTestGuard {
        fn install(cfg: Config) -> Self {
            let serial = crate::config::sandbox_env_test_lock();
            let previous = crate::config::get_active();
            crate::config::set_active(cfg);
            Self {
                _serial: serial,
                previous,
            }
        }
    }

    impl Drop for ActiveConfigTestGuard {
        fn drop(&mut self) {
            match self.previous.take() {
                Some(cfg) => crate::config::set_active(cfg),
                None => crate::config::clear_active(),
            }
        }
    }

    /// The resolver is pure and total, and its documented boundary table is the
    /// code's actual behaviour: it tracks the effective Manager cap, never reaches
    /// or exceeds it, and never returns `0`.
    #[test]
    fn resolve_fix_loop_hard_cap_secs_tracks_the_manager_cap_within_bounds() {
        // (effective Manager cap, resolved fix-loop hard cap) — the exact table
        // documented on `resolve_fix_loop_hard_cap_secs`.
        let table: [(u64, u64); 10] = [
            (0, 1),
            (1, 1),
            (2, 1),
            (599, 598),
            (600, 599),
            (1_800, 1_799),
            (10_800, FIX_LOOP_HARD_CAP_SECS),
            (43_200, 7_200),
            (604_800, 100_800),
            (u64::MAX, u64::MAX / 6),
        ];
        for (manager_cap, expected) in table {
            let resolved = resolve_fix_loop_hard_cap_secs(manager_cap);
            assert_eq!(
                resolved, expected,
                "a {manager_cap}s Manager cap must resolve to {expected}s, got {resolved}s"
            );
            assert!(
                resolved >= 1,
                "the resolver must be total and non-zero (input {manager_cap}s, got {resolved}s)"
            );
            if manager_cap >= 2 {
                assert!(
                    resolved < manager_cap,
                    "the fix loop must never outlive the turn that drives it \
                     ({resolved}s vs {manager_cap}s)"
                );
            }
        }
        // The default relationship is the whole point of the `1/6` ratio: an unset
        // `manager_turn_hard_cap_secs` keeps today's 30 minutes exactly.
        assert_eq!(
            resolve_fix_loop_hard_cap_secs(crate::config::DEFAULT_MANAGER_TURN_HARD_CAP_SECS),
            FIX_LOOP_HARD_CAP_SECS,
            "the default Manager cap must resolve to the unchanged 30-minute bound"
        );
        // A raised cap must lengthen the loop rather than truncate it at 30 min.
        assert!(
            resolve_fix_loop_hard_cap_secs(43_200) > FIX_LOOP_HARD_CAP_SECS,
            "a 12 h Manager cap must give the fix loop more than the old 30 minutes"
        );
    }

    /// `FixLoopBounds::new` reads the **effective** `manager_turn_hard_cap_secs`,
    /// while `FixLoopBounds::at` stays the injectable seam that ignores config.
    #[test]
    fn fix_loop_bounds_new_follows_the_configured_manager_turn_hard_cap() {
        {
            let _guard = ActiveConfigTestGuard::install(Config {
                manager_turn_hard_cap_secs: 43_200,
                ..Config::default()
            });
            let raised = FixLoopBounds::new(MAX_FIX_LOOP_ROUNDS);
            assert_eq!(
                raised.hard_limit(),
                Duration::from_secs(7_200),
                "a 12 h Manager cap must arm the fix loop with 12 h / 6 = 2 h"
            );
            assert_eq!(
                raised.hard_limit(),
                Duration::from_secs(resolve_fix_loop_hard_cap_secs(43_200)),
                "`new` must arm exactly what the resolver derives from the active config"
            );
            // The injected seam must not consult the process-global config.
            let injected = FixLoopBounds::at(
                Instant::now(),
                MAX_FIX_LOOP_ROUNDS,
                Duration::from_secs(FIX_LOOP_IDLE_LIMIT_SECS),
                Duration::from_secs(1_000),
            );
            assert_eq!(
                injected.hard_limit(),
                Duration::from_secs(1_000),
                "`at` is the test seam: it must keep the hard limit it was given"
            );
        }

        // A default config keeps today's exact relationship: 10800 / 6 = 1800.
        {
            let _guard = ActiveConfigTestGuard::install(Config::default());
            assert_eq!(
                FixLoopBounds::new(MAX_FIX_LOOP_ROUNDS).hard_limit(),
                Duration::from_secs(FIX_LOOP_HARD_CAP_SECS),
                "the default config must arm the fix loop with the documented 30 minutes"
            );
        }
    }
}
