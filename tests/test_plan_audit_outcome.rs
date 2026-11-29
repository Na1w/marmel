//! Regression test for the plan-audit outcome classification (`PlanAuditOutcome`).
//!
//! The Strategic Plan Auditor has three distinguishable outcomes, and the whole
//! point of [`PlanAuditOutcome`] is that "the pass ended without recording a
//! verdict" is **its own** state, never an auditor rejection:
//!
//! | loop result                                  | outcome        | what the planner is told |
//! |----------------------------------------------|----------------|--------------------------|
//! | `Verdict { approved: true, … }`               | `Approved`     | nothing (plan is written) |
//! | `Verdict { approved: false, … }`              | `Rejected`     | "rejected by Strategic Plan Auditor … Please revise …" |
//! | `Exhausted { reason }` (no `leave_verdict`)   | `Inconclusive` | "audit did not complete … not a judgement on the plan content" |
//! | `Aborted`                                     | `Err`          | the abort path |
//!
//! Two layers carry that rule:
//!
//! 1. **Mapping** — `agents::validation::plan_audit_outcome(FixLoopResult)` is the
//!    single site that turns a finished loop into an outcome. It is private, and
//!    it is pinned by its own unit test
//!    (`agents::validation::tests::test_plan_audit_outcome_maps_exhaustion_to_inconclusive`,
//!    which covers all four arms including `Aborted → Err`). That mapping is
//!    therefore **not** re-tested here — an integration test cannot even reach
//!    the function.
//! 2. **Rendering** — `harness::plan::write_plan_internal` turns the outcome into
//!    the message the planner model actually reads. That layer is only reachable
//!    end-to-end, through a real fix loop driven by a real backend, which is what
//!    this file covers.
//!
//! Everything below drives the **production** path: a throwaway `marmel.toml` on
//! disk loaded through [`marmennill::config::load`], a real `wiremock` socket, the
//! real `create_plan` dispatch entry point (`dispatch_for_async`, the shape the
//! specialist runner uses) and a `tempfile::tempdir()` workspace root
//! (`harness::with_workspace_root`). No test touches the real workspace, the
//! network or the user home.
//!
//! **Bounded and fast.** The audit pass is configured with the smallest possible
//! round budget (`max_fix_loop_rounds = 1`), so a turn that never calls
//! `leave_verdict` exhausts its bounds after exactly one backend round trip. That
//! count is asserted, which is what makes the two cases distinguishable: the
//! "no verdict" case must end on the **bound** (`Exhausted`, 1 request), not on
//! the three verdict reminders followed by the fail-closed `Verdict { approved:
//! false }` (4 requests) — the latter would render as a rejection and is exactly
//! the regression this file guards. No assertion depends on wall-clock time.

use std::sync::LazyLock;

use marmennill::agents::Agent;
use marmennill::config::{Config, get_active, load as load_config, set_active};
use marmennill::harness::{
    ToolCaller, ToolInvocation, ToolResult, dispatch_for_async, with_workspace_root,
};
use serde_json::json;
use tokio::sync::Mutex;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, Request, ResponseTemplate};

/// Where `create_plan` writes the plan, relative to the active workspace root.
const PLAN_FILE: &str = ".marmel/execution_plan.md";

/// The plan under audit. Both task ids are unique to this file, so nothing else
/// can satisfy an assertion about them.
const PLAN_MARKDOWN: &str = "# Execution Plan\n\n\
                             - [ ] [t-9101] Classify the plan-audit outcome (coder)\n\
                             - [ ] [t-9102] Render the inconclusive wording (coder)\n";
const PLAN_TASK_ID: &str = "t-9101";

/// The critique the mocked auditor records in the rejection case. Asserted
/// verbatim, so a renderer that drops or rewrites it fails here.
const REJECTION_CRITIQUE: &str =
    "t-9101 is a monolithic catch-all task; split it into atomic steps, one commit each.";

/// What a model that never calls `leave_verdict` emits instead: prose with no tool
/// call at all, which is what leaves the pass without a verdict.
const AUDITOR_PROSE: &str =
    "I reviewed the execution plan and its task granularity looks reasonable so far.";

/// The rejection wording `write_plan_internal` must render for `Rejected`.
const REJECTION_HEADLINE: &str = "Execution plan rejected by Strategic Plan Auditor";
/// The "revise and call create_plan again" sentence of that same rendering.
const REJECTION_REVISE_SENTENCE: &str = "Please revise the execution plan";

/// The inconclusive wording `write_plan_internal` must render for `Inconclusive`.
const INCONCLUSIVE_HEADLINE: &str = "Execution plan audit did not complete";
const INCONCLUSIVE_NO_VERDICT: &str = "without recording a verdict";
const INCONCLUSIVE_NOT_A_JUDGEMENT: &str = "not a judgement on the plan content";

/// Model advertised to the plan auditor, so the config file really reaches the wire.
const AUDITOR_MODEL: &str = "plan-audit-model";

/// The active config is a **process global** (`config::set_active`) and
/// `create_plan` reads it to resolve the audit backend, so the tests here
/// serialise themselves and restore what they found.
static ACTIVE_CONFIG_MUTEX: LazyLock<Mutex<()>> = LazyLock::new(|| Mutex::new(()));

// ------------------------------------------------------------------ wire fixtures

/// One canned SSE completion carrying plain assistant content and no tool call.
fn text_sse(text: &str) -> String {
    format!(
        "data: {}\n\ndata: [DONE]\n\n",
        serde_json::json!({
            "id": "chatcmpl-plan-audit",
            "choices": [{
                "delta": { "content": text },
                "finish_reason": "stop"
            }]
        })
    )
}

/// One canned SSE completion carrying a `leave_verdict` tool call — the only thing
/// that ends a plan-audit pass with a real verdict.
fn verdict_sse(verdict: &str, comments: &str) -> String {
    let args = serde_json::json!({ "verdict": verdict, "comments": comments }).to_string();
    format!(
        "data: {}\n\ndata: [DONE]\n\n",
        serde_json::json!({
            "id": "chatcmpl-plan-audit-verdict",
            "choices": [{
                "delta": {
                    "content": null,
                    "tool_calls": [{
                        "index": 0,
                        "id": "call_verdict_plan",
                        "type": "function",
                        "function": { "name": "leave_verdict", "arguments": args }
                    }]
                },
                "finish_reason": "tool_calls"
            }]
        })
    )
}

/// A mock backend that answers every turn with `sse`.
async fn backend_returning(sse: String) -> MockServer {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(move |_req: &Request| ResponseTemplate::new(200).set_body_string(sse.clone()))
        .mount(&server)
        .await;
    server
}

// ------------------------------------------------------------- config from disk

/// The throwaway `marmel.toml`: the mock backend, one auditor model, and the
/// smallest fix-loop round budget the audit can be given.
fn marmel_toml(backend_url: &str) -> String {
    format!(
        "backend_url = \"{backend_url}\"\n\
         model = \"{AUDITOR_MODEL}\"\n\
         enable_xml_rescue = false\n\
         \n\
         [orchestration.specialists.planner]\n\
         module = \"src/agents/planner.rs\"\n\
         enable_validator = true\n\
         max_fix_loop_rounds = 1\n"
    )
}

/// Write that file to disk and load it through the production config seam, so the
/// audit really runs on TOML → `Config` → wire.
///
/// The `backend_url` is re-pinned after the load because `config::load` lets
/// `MARMEL_BACKEND_URL` override the file: this test must never be able to reach a
/// real endpoint, whatever the host environment holds.
fn load_audit_config(backend_url: &str) -> Config {
    let dir = tempfile::tempdir().expect("temp dir for the throwaway marmel.toml");
    let config_path = dir.path().join("marmel.toml");
    std::fs::write(&config_path, marmel_toml(backend_url))
        .expect("the throwaway marmel.toml must be writable");
    let config_str = config_path
        .to_str()
        .expect("the temporary config path must be valid UTF-8");

    let mut cfg = load_config(Some(config_str)).expect("the throwaway marmel.toml must load");

    // The budget really came from the file, not from a default.
    assert_eq!(
        cfg.orchestration
            .specialists
            .get(Agent::Planner.as_str())
            .and_then(|sc| sc.max_fix_loop_rounds),
        Some(1),
        "the throwaway marmel.toml must be the config under test"
    );
    assert_eq!(
        cfg.orchestration
            .specialists
            .get(Agent::Planner.as_str())
            .and_then(|sc| sc.enable_validator),
        Some(true),
        "the plan audit must stay enabled, otherwise the pass never runs"
    );

    cfg.backend_url = backend_url.to_string();
    cfg
}

/// Install `cfg` as the active config and restore the previous one on drop.
struct ActivePlanAuditConfig {
    previous: Option<Config>,
}

impl ActivePlanAuditConfig {
    fn install(cfg: Config) -> Self {
        let previous = get_active();
        set_active(cfg);
        Self { previous }
    }
}

impl Drop for ActivePlanAuditConfig {
    fn drop(&mut self) {
        // `Config::default()` rather than leaving this test's planner section
        // behind for whatever runs next.
        set_active(self.previous.take().unwrap_or_default());
    }
}

// --------------------------------------------------------------------- helpers

fn create_plan_invocation() -> ToolInvocation {
    ToolInvocation {
        name: "create_plan".to_string(),
        arguments: json!({ "plan_markdown": PLAN_MARKDOWN }),
    }
}

/// Dispatch `create_plan` as the planner inside `workspace`, the way the specialist
/// runner does, and return the tool result the model would read.
async fn dispatch_create_plan(workspace: std::path::PathBuf) -> ToolResult {
    with_workspace_root(workspace, async {
        dispatch_for_async(
            &create_plan_invocation(),
            ToolCaller::Specialist(Agent::Planner),
        )
        .await
    })
    .await
    .expect("the planner must be admitted to `create_plan`")
}

/// The number of backend round trips the audit actually made.
async fn request_count(server: &MockServer) -> usize {
    server.received_requests().await.unwrap_or_default().len()
}

// ----------------------------------------------------------------------- tests

/// An auditor pass that ends **without** calling `leave_verdict` is inconclusive:
/// the planner is told the audit did not complete and that this is not a judgement
/// on the plan, and is never told the plan was rejected or must be revised.
///
/// The one-round budget is what makes this the *bound* path: the pass runs out of
/// rounds (1 request) instead of running out of verdict reminders, so the loop
/// returns `Exhausted` rather than the fail-closed `Verdict { approved: false }`.
#[tokio::test]
async fn plan_audit_that_records_no_verdict_is_inconclusive_not_a_rejection() {
    let _serial = ACTIVE_CONFIG_MUTEX.lock().await;
    let server = backend_returning(text_sse(AUDITOR_PROSE)).await;
    let _config =
        ActivePlanAuditConfig::install(load_audit_config(&format!("{}/v1", server.uri())));

    let tmp = tempfile::tempdir().expect("isolated temporary workspace root");
    let workspace = tmp.path().to_path_buf();
    let plan_path = workspace.join(PLAN_FILE);

    let res = dispatch_create_plan(workspace.clone()).await;

    assert!(
        res.is_error,
        "an audit that recorded no verdict must not be reported as an accepted plan: {}",
        res.content
    );
    assert!(
        res.content.contains(INCONCLUSIVE_HEADLINE),
        "the message must say the audit did not complete: {}",
        res.content
    );
    assert!(
        res.content.contains(INCONCLUSIVE_NO_VERDICT),
        "the message must say the pass ended without recording a verdict: {}",
        res.content
    );
    assert!(
        res.content.contains(INCONCLUSIVE_NOT_A_JUDGEMENT),
        "the message must say this is not a judgement on the plan content: {}",
        res.content
    );

    let lowered = res.content.to_ascii_lowercase();
    assert!(
        !lowered.contains(&REJECTION_HEADLINE.to_ascii_lowercase()),
        "an inconclusive audit must never render the auditor-rejection headline: {}",
        res.content
    );
    assert!(
        !lowered.contains(&REJECTION_REVISE_SENTENCE.to_ascii_lowercase()),
        "an inconclusive audit must never tell the planner to revise the plan: {}",
        res.content
    );

    assert_eq!(
        request_count(&server).await,
        1,
        "the pass must end on its round bound, not on the verdict reminders — \
         the reminder path fails closed with `Verdict {{ approved: false }}`, which \
         would render as a rejection"
    );

    assert!(
        !plan_path.exists(),
        "a plan whose audit recorded no verdict must never be persisted: {}",
        plan_path.display()
    );
}

/// The counterpart: an auditor turn that **does** record a rejection keeps the
/// rejection wording, carries the critique through verbatim, and still persists
/// nothing.
#[tokio::test]
async fn plan_audit_rejection_keeps_the_revision_wording_and_the_critique() {
    let _serial = ACTIVE_CONFIG_MUTEX.lock().await;
    let server = backend_returning(verdict_sse("REJECTED", REJECTION_CRITIQUE)).await;
    let _config =
        ActivePlanAuditConfig::install(load_audit_config(&format!("{}/v1", server.uri())));

    let tmp = tempfile::tempdir().expect("isolated temporary workspace root");
    let workspace = tmp.path().to_path_buf();
    let plan_path = workspace.join(PLAN_FILE);

    let res = dispatch_create_plan(workspace.clone()).await;

    assert!(
        res.is_error,
        "a rejected plan must not be reported as accepted: {}",
        res.content
    );
    assert!(
        res.content.contains(REJECTION_HEADLINE),
        "a recorded rejection must keep the auditor-rejection headline: {}",
        res.content
    );
    assert!(
        res.content.contains(REJECTION_CRITIQUE),
        "the auditor's critique must reach the planner verbatim: {}",
        res.content
    );
    assert!(
        res.content.contains(REJECTION_REVISE_SENTENCE),
        "a recorded rejection must ask for a revised plan: {}",
        res.content
    );

    assert!(
        !res.content.contains(INCONCLUSIVE_HEADLINE)
            && !res.content.contains(INCONCLUSIVE_NO_VERDICT),
        "a recorded rejection must never be rendered as an inconclusive audit: {}",
        res.content
    );

    assert_eq!(
        request_count(&server).await,
        1,
        "the verdict ends the pass on its first turn"
    );
    // The audited text really was the plan under test.
    let bodies: Vec<String> = server
        .received_requests()
        .await
        .unwrap_or_default()
        .iter()
        .map(|req| String::from_utf8_lossy(&req.body).into_owned())
        .collect();
    assert!(
        bodies.iter().any(|body| body.contains(PLAN_TASK_ID)),
        "the auditor must have been shown the plan under test: {bodies:?}"
    );

    assert!(
        !plan_path.exists(),
        "a rejected plan must never be persisted: {}",
        plan_path.display()
    );
}
