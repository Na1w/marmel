//! Integration regression test for the `create_plan` dispatch policy.
//!
//! The dispatch layer used to refuse `create_plan` unconditionally for **every**
//! specialist caller (`ToolError::Forbidden { tool: "create_plan", … }`), so the
//! planner — the one role whose registry entry names the tool — could never write
//! the execution plan through its own tool call. The policy now follows the
//! registry-gated planner authority (`harness::may_author_plan`): the planner is
//! admitted, every other specialist (including the wildcard `generalist`) and the
//! Manager-only worker controls (`pause_subagent` / `resume_subagent`) keep the
//! refusal they had before.
//!
//! Everything here drives the **real** dispatch entry points — `dispatch_for`
//! (synchronous, the shape `test_role_gating.rs` uses) and `dispatch_for_async`
//! (the shape the specialist runner uses) — and never a re-implementation of the
//! gate. Both entry points carry their own copy of the specialist policy
//! (`dispatch_specialist` / `dispatch_specialist_async`), so a fix applied to only
//! one of them must fail here.
//!
//! Every test runs inside its own `tempfile::tempdir()` workspace root
//! (`harness::with_workspace_root`), so the plan the planner writes lands in the
//! temporary directory: no test touches the real workspace, the network or the
//! user home.

use std::collections::BTreeMap;
use std::sync::LazyLock;

use marmennill::agents::Agent;
use marmennill::config::{Config, OrchestrationConfig, SpecialistConfig, get_active, set_active};
use marmennill::harness::{
    ToolCaller, ToolError, ToolInvocation, ToolResult, dispatch_for, dispatch_for_async,
    with_workspace_root,
};
use serde_json::json;
use tokio::sync::Mutex;

const CREATE_PLAN_TOOL: &str = "create_plan";

/// The exact tool error the admitted-but-unargumented call must report.
const CREATE_PLAN_ARG_ERROR: &str =
    "create_plan requires a `plan_markdown` or `plan` string argument";

/// Where `create_plan` writes the plan, relative to the active workspace root.
const PLAN_FILE: &str = ".marmel/execution_plan.md";

/// A plan whose task id is unique to this file, so the on-disk assertion cannot be
/// satisfied by a plan left behind by anything else.
const PLAN_MARKDOWN: &str =
    "# Execution Plan\n\n- [ ] [t-9017] Pin the planner create_plan admission (coder)\n";
const PLAN_TASK_ID: &str = "t-9017";

/// The active config is a **process global** (`config::set_active`), and
/// `create_plan` reads it to decide whether the Strategic Plan Auditor runs, so the
/// tests that write a plan serialise themselves and restore what they found.
static ACTIVE_CONFIG_MUTEX: LazyLock<Mutex<()>> = LazyLock::new(|| Mutex::new(()));

/// Install a config whose planner section disables the Strategic Plan Auditor, and
/// restore the previous active config on drop.
///
/// The auditor is a model round trip: with it enabled the outcome of an admitted
/// `create_plan` depends on whatever backend the host happens to have configured,
/// and a failing audit skips the write. Disabling it pins the deterministic write
/// path, which is exactly the "the call reached the handler" evidence this test is
/// about — the audit's own behaviour is covered by its unit tests.
struct NoPlanAuditConfig {
    previous: Option<Config>,
}

impl NoPlanAuditConfig {
    fn install() -> Self {
        let previous = get_active();
        let mut specialists = BTreeMap::new();
        specialists.insert(
            Agent::Planner.as_str().to_string(),
            SpecialistConfig {
                enable_validator: Some(false),
                ..Default::default()
            },
        );
        set_active(Config {
            orchestration: OrchestrationConfig {
                specialists,
                ..Default::default()
            },
            ..Default::default()
        });
        Self { previous }
    }
}

impl Drop for NoPlanAuditConfig {
    fn drop(&mut self) {
        // `None` restores the unconfigured default rather than leaving this test's
        // planner section behind for whatever runs next.
        set_active(self.previous.take().unwrap_or_default());
    }
}

fn invocation(name: &str, arguments: serde_json::Value) -> ToolInvocation {
    ToolInvocation {
        name: name.to_string(),
        arguments,
    }
}

/// Assert the dispatch answered with the policy refusal, naming the tool and the
/// caller verbatim.
fn assert_forbidden(result: Result<ToolResult, ToolError>, tool: &str, caller: &str) {
    match result {
        Err(ToolError::Forbidden {
            tool: got_tool,
            caller: got_caller,
        }) => {
            assert_eq!(got_tool, tool, "the refusal must name the refused tool");
            assert_eq!(
                got_caller, caller,
                "the refusal must name the caller verbatim"
            );
        }
        other => panic!("`{tool}` must stay forbidden for `{caller}`, got {other:?}"),
    }
}

/// `create_plan` with a `plan_markdown` argument is admitted for the planner: the
/// call reaches the handler and the plan is written under the temporary workspace
/// root.
#[tokio::test]
async fn planner_create_plan_with_plan_markdown_reaches_the_handler() {
    let _serial = ACTIVE_CONFIG_MUTEX.lock().await;
    let _config = NoPlanAuditConfig::install();

    let tmp = tempfile::tempdir().expect("isolated temporary workspace root");
    let root = tmp.path().to_path_buf();
    let plan_path = root.join(PLAN_FILE);

    let res = with_workspace_root(root, async {
        dispatch_for_async(
            &invocation(CREATE_PLAN_TOOL, json!({ "plan_markdown": PLAN_MARKDOWN })),
            ToolCaller::Specialist(Agent::Planner),
        )
        .await
    })
    .await
    .unwrap_or_else(|e| {
        panic!("the planner must be admitted to `create_plan`, got a policy refusal: {e}")
    });

    assert!(
        !res.is_error,
        "the admitted planner call must reach the plan handler: {}",
        res.content
    );
    assert!(
        res.content
            .contains("Execution plan written to .marmel/execution_plan.md"),
        "the handler's write confirmation is missing: {}",
        res.content
    );

    let written = std::fs::read_to_string(&plan_path)
        .unwrap_or_else(|e| panic!("the plan must be written to {}: {e}", plan_path.display()));
    assert!(
        written.contains(PLAN_TASK_ID),
        "the written plan must be the markdown that was dispatched: {written}"
    );
}

/// The documented `plan` alias is admitted exactly like `plan_markdown`: the planner
/// must not be refused just because its model used the other spelling.
#[tokio::test]
async fn planner_create_plan_with_plan_alias_reaches_the_handler() {
    let _serial = ACTIVE_CONFIG_MUTEX.lock().await;
    let _config = NoPlanAuditConfig::install();

    let tmp = tempfile::tempdir().expect("isolated temporary workspace root");
    let root = tmp.path().to_path_buf();
    let plan_path = root.join(PLAN_FILE);

    let res = with_workspace_root(root, async {
        dispatch_for_async(
            &invocation(CREATE_PLAN_TOOL, json!({ "plan": PLAN_MARKDOWN })),
            ToolCaller::Specialist(Agent::Planner),
        )
        .await
    })
    .await
    .unwrap_or_else(|e| {
        panic!("the planner must be admitted to `create_plan` via the `plan` alias: {e}")
    });

    assert!(
        !res.is_error,
        "the admitted planner call must reach the plan handler: {}",
        res.content
    );
    let written = std::fs::read_to_string(&plan_path)
        .unwrap_or_else(|e| panic!("the plan must be written to {}: {e}", plan_path.display()));
    assert!(
        written.contains(PLAN_TASK_ID),
        "the written plan must be the markdown that was dispatched: {written}"
    );
}

/// With no plan text at all the planner gets the ordinary argument error — the
/// refusal it used to get was `Forbidden`, which told the model nothing about how to
/// fix the call.
#[test]
fn planner_create_plan_without_plan_text_reports_the_argument_error() {
    match dispatch_for(
        &invocation(CREATE_PLAN_TOOL, json!({})),
        ToolCaller::Specialist(Agent::Planner),
    ) {
        Ok(res) => {
            assert!(
                res.is_error,
                "a `create_plan` call without plan text must report a tool error: {}",
                res.content
            );
            assert!(
                res.content.contains(CREATE_PLAN_ARG_ERROR),
                "the planner must get the argument error, not a policy refusal: {}",
                res.content
            );
        }
        Err(ToolError::Forbidden { caller, .. }) => panic!(
            "the planner must never be refused by the policy gate (caller `{caller}`): the \
             missing plan text is an argument error, not a permission problem"
        ),
        Err(other) => {
            panic!("the planner's `create_plan` must reach the handler, got a hard error: {other}")
        }
    }
}

/// Admission is the planner's alone: every other specialist — including the
/// wildcard `generalist`, whose registry namespace is `*` — is refused with
/// `Forbidden`, and the refusal names the role. Both specialist dispatch paths are
/// asserted, because each carries its own copy of the policy.
#[tokio::test]
async fn every_other_specialist_stays_forbidden_from_create_plan() {
    for agent in [
        Agent::Coder,
        Agent::Researcher,
        Agent::Debugger,
        Agent::Validator,
        Agent::Generalist,
    ] {
        // A perfectly valid plan is supplied on purpose: the refusal must come from
        // the role policy, never from the argument check.
        let tool = invocation(CREATE_PLAN_TOOL, json!({ "plan_markdown": PLAN_MARKDOWN }));
        let caller = agent.as_str();

        assert_forbidden(
            dispatch_for(&tool, ToolCaller::Specialist(agent)),
            CREATE_PLAN_TOOL,
            caller,
        );
        assert_forbidden(
            dispatch_for_async(&tool, ToolCaller::Specialist(agent)).await,
            CREATE_PLAN_TOOL,
            caller,
        );
    }
}

/// The change must not have widened worker control: `pause_subagent` and
/// `resume_subagent` stay Manager-only for every specialist, the planner included.
#[test]
fn planner_stays_forbidden_from_worker_control() {
    for name in ["pause_subagent", "resume_subagent"] {
        let tool = invocation(name, json!({ "worker_key": "coder-t-9017" }));
        assert_forbidden(
            dispatch_for(&tool, ToolCaller::Specialist(Agent::Planner)),
            name,
            Agent::Planner.as_str(),
        );
    }
}
