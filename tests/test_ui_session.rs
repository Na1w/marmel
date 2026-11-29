//! Regression guard for the interactive session loop: a session must never exit after
//! a single turn.
//!
//! Contract at the bottom of `run_session`: the loop must not treat a *non-blocking*
//! `renderer.poll_input()` (for the interactive TUI renderer `handle_events(false)` +
//! `rx.try_recv()`) that finds no complete input line as an end-of-session signal. An
//! interactive renderer blocks for the next steering line through `read_input()`.
//!
//! This test drives the real loop with:
//!   * a **mock renderer** whose `poll_input()` returns no line at the poll instant and
//!     whose `read_input()` returns a scripted sequence of lines; and
//!   * a **mock streaming adapter** (a wiremock backend that always yields a valid SSE
//!     reply) so every turn succeeds.
//!
//! The assertion encodes the required behaviour: keep looping, take the second steering
//! line ("steer2"), run a **second** turn (`backend_calls == 2`), and only then
//! terminate through an explicit `/abort` (`aborted()`).

use marmennill::config::Config;
use marmennill::ui::{Event, Renderer};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

static TEST_MUTEX: std::sync::LazyLock<tokio::sync::Mutex<()>> =
    std::sync::LazyLock::new(|| tokio::sync::Mutex::new(()));

/// A scripted mock renderer that reproduces the TUI's non-blocking poll.
///
/// * `poll_input()` is the non-blocking poll: it answers from its own script and
///   reports no line when that script is empty.
/// * `read_input()` draws from a scripted queue of lines: the first call is the
///   initial *goal*; later calls are the steering lines the loop bottom consumes
///   while blocking for input.
struct ScriptedRenderer {
    /// Lines returned by `read_input()`, consumed in order.
    read_script: Vec<String>,
    read_cursor: usize,
    /// Lines returned by `poll_input()`, consumed in order.
    poll_script: Vec<String>,
    poll_cursor: usize,
    /// Shared abort / user-exit flags (trait-default abort surface).
    input_state: marmennill::ui::InputState,
    subagents: Vec<marmennill::ui::SubagentDetail>,
    events: Vec<Event>,
}

impl ScriptedRenderer {
    fn new(read_script: Vec<String>) -> Self {
        Self {
            read_script,
            read_cursor: 0,
            poll_script: Vec::new(),
            poll_cursor: 0,
            input_state: marmennill::ui::InputState::default(),
            subagents: Vec::new(),
            events: Vec::new(),
        }
    }

    fn with_poll(read_script: Vec<String>, poll_script: Vec<String>) -> Self {
        Self {
            read_script,
            read_cursor: 0,
            poll_script,
            poll_cursor: 0,
            input_state: marmennill::ui::InputState::default(),
            subagents: Vec::new(),
            events: Vec::new(),
        }
    }
}

impl Renderer for ScriptedRenderer {
    fn init(&mut self) -> anyhow::Result<()> {
        Ok(())
    }
    fn on_event(&mut self, event: &Event) {
        self.events.push(event.clone());
    }
    fn set_subagents(&mut self, subagents: Vec<marmennill::ui::SubagentDetail>) {
        self.subagents = subagents;
    }
    fn flush(&mut self) -> anyhow::Result<()> {
        Ok(())
    }
    /// Non-blocking: returns scripted poll lines or `None`.
    fn poll_input(&mut self) -> Option<String> {
        if self.poll_cursor < self.poll_script.len() {
            let line = self.poll_script[self.poll_cursor].clone();
            self.poll_cursor += 1;
            if line.is_empty() { None } else { Some(line) }
        } else {
            None
        }
    }
    /// Blocking: returns the next scripted line, or `None` when exhausted.
    fn read_input(&mut self) -> Option<String> {
        let line = self.read_script.get(self.read_cursor).cloned();
        self.read_cursor += 1;
        line
    }
    // Abort-flag surface uses the trait defaults backed by `input_state`,
    // except `request_user_exit`, which also sets the user-exit flag.
    fn input_state(&mut self) -> &mut marmennill::ui::InputState {
        &mut self.input_state
    }
    fn input_state_shared(&self) -> &marmennill::ui::InputState {
        &self.input_state
    }
    fn request_user_exit(&mut self) {
        self.input_state.user_exit = true;
        self.input_state.aborted = true;
    }
    fn shutdown(&mut self) {}
}

/// Build a `Config` pointing at a mock backend that always yields a valid reply.
fn config_for_backend(backend: &str) -> Config {
    Config {
        backend_url: format!("{backend}/v1"),
        // Point at a real, loadable system prompt so `load_system_prompt` succeeds.
        system_prompt_path: PathBuf::from("prompts/system.md"),
        ui_mode: "tui".to_string(),
        ..Config::default()
    }
}

/// A `Config` whose Manager turn hard cap is `secs` and whose other keys keep
/// their defaults.
///
/// Set by struct update rather than through a TOML file so the caller cannot
/// depend on the config search path: `SessionBounds::from_config` reads the field
/// straight off the struct, which is exactly the value production resolves.
fn config_with_turn_hard_cap_secs(secs: u64) -> Config {
    Config {
        manager_turn_hard_cap_secs: secs,
        ..Config::default()
    }
}

/// A canned OpenAI-style SSE completion body (one valid assistant reply).
fn completion_sse(text: &str) -> String {
    format!(
        "data: {}\n\ndata: [DONE]\n\n",
        serde_json::json!({
            "id": "chatcmpl-1",
            "choices": [{
                "delta": { "content": text },
                "finish_reason": null
            }]
        })
    )
}

// ── Durable-state witnesses ─────────────────────────────────────────────────────
//
// The session bundle at `Plan::session_bundle_path()` is the ONLY durable session
// state, so every "still visible after the fact" witness in this file reads the
// bundle off disk — and pins that the legacy `.ui_transcript.json` journal is
// never written again.

/// The committed bundle's member list, read straight off disk (never from the
/// in-process commit cache), so these witnesses prove the bytes are there.
fn bundle_members(bundle: &std::path::Path) -> Vec<String> {
    let text = std::fs::read_to_string(bundle.join(marmennill::session::MANIFEST_FILE))
        .unwrap_or_else(|err| {
            panic!(
                "{} must exist after a committed session ({}): {err}",
                marmennill::session::MANIFEST_FILE,
                bundle.display()
            )
        });
    let manifest: serde_json::Value = serde_json::from_str(&text).expect("manifest.json is JSON");
    manifest["members"]
        .as_array()
        .cloned()
        .unwrap_or_default()
        .iter()
        .map(|member| member["rel_path"].as_str().unwrap_or_default().to_string())
        .collect()
}

/// One bundle member read as text.
fn bundle_member(bundle: &std::path::Path, rel: &str) -> String {
    std::fs::read_to_string(bundle.join(rel))
        .unwrap_or_else(|err| panic!("{rel} must exist in {}: {err}", bundle.display()))
}

/// Path of the legacy UI journal — the file the session SHALL NOT write again.
fn legacy_ui_journal(plan: &marmennill::manager::phase::Plan) -> std::path::PathBuf {
    plan.dir().join(".ui_transcript.json")
}

/// The single-turn regression test.
///
/// Asserts the required behaviour: the loop must NOT terminate after a single
/// turn. It takes a second steering line, runs a second turn, then stops via an
/// explicit `/abort`.
#[tokio::test]
async fn test_ui_run_session_continues_after_first_turn() {
    let _lock = TEST_MUTEX.lock().await;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    // Count how many turns actually reach the (mock) backend.
    let calls = Arc::new(AtomicUsize::new(0));

    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with({
            let calls = calls.clone();
            move |_req: &wiremock::Request| {
                let n = calls.fetch_add(1, Ordering::SeqCst);
                // Every turn yields a valid, non-empty assistant reply.
                let body = if n == 0 {
                    completion_sse("first reply")
                } else {
                    completion_sse("second reply")
                };
                ResponseTemplate::new(200).set_body_string(body)
            }
        })
        .mount(&server)
        .await;

    let cfg = config_for_backend(&server.uri());

    // Scripted interactive user input:
    //   1. "goal"        -> initial goal (read_input, before the loop).
    //   2. "steer2"      -> a steering line the loop-bottom should read (blocking)
    //                       after turn 1, causing a SECOND turn.
    //   3. "/abort"      -> explicit abort to terminate cleanly after turn 2.
    let mut renderer = ScriptedRenderer::new(vec![
        "goal".to_string(),
        "steer2".to_string(),
        "/abort".to_string(),
    ]);

    let tmp = tempfile::tempdir().expect("tempdir");
    let plan = marmennill::manager::Plan::at(tmp.path());
    let stats = std::sync::Arc::new(marmennill::harness::HarnessStats::new());
    let manager = std::sync::Arc::new(marmennill::orchestrator::OrchestratorManager::new(
        marmennill::llm::ChatClient::new(server.uri(), "marmel-manager"),
        plan,
        stats,
    ));

    marmennill::ui::run_session(&cfg, &mut renderer, None, Some(manager))
        .await
        .expect("run_session should complete without error");

    let backend_calls = calls.load(Ordering::SeqCst);

    // REQUIRED behaviour: the interactive loop must NOT stop after one turn. A
    // loop-bottom `poll_input()` that reports no line must not end the session; the
    // second steering line drives a second turn (backend_calls == 2).
    assert_eq!(
        backend_calls, 2,
        "loop must NOT terminate after a single turn: expected 2 backend calls \
         (a second turn from the 'steer2' line), but the loop exited after {} turn(s) \
         because the loop-bottom `poll_input()` returned `None` and set keep_going=false",
        backend_calls
    );

    // The session should have terminated via an explicit `/abort`, not by the
    // silent `keep_going = false` path.
    assert!(
        renderer.aborted(),
        "an interactive session must terminate via an explicit /abort, not by the \
         silent keep_going=false path triggered by a non-blocking poll_input()==None"
    );
}

/// Verify that when an active execution plan is incomplete, the session
/// automatically nudges the model (up to 5 times) to continue emitting tool calls,
/// and respects the 5-retry safeguard.
#[tokio::test]
async fn test_ui_run_session_auto_nudges_when_plan_incomplete_capped_at_5() {
    let _lock = TEST_MUTEX.lock().await;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    let calls = Arc::new(AtomicUsize::new(0));

    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with({
            let calls = calls.clone();
            move |_req: &wiremock::Request| {
                calls.fetch_add(1, Ordering::SeqCst);
                // Return plain text without tool calls
                let body = completion_sse("I am thinking about the task.");
                ResponseTemplate::new(200).set_body_string(body)
            }
        })
        .mount(&server)
        .await;

    let cfg = config_for_backend(&server.uri());

    let tmp = tempfile::tempdir().expect("tempdir");
    let plan = marmennill::manager::phase::Plan::at(tmp.path());
    plan.create("# Plan\n- [ ] [t-001] incomplete task\n")
        .expect("plan created");

    let manager = Arc::new(marmennill::orchestrator::OrchestratorManager::new(
        marmennill::llm::ChatClient::new(&cfg.backend_url, "test-model"),
        plan,
        Arc::new(marmennill::harness::HarnessStats::new()),
    ));

    let mut renderer = ScriptedRenderer::new(vec!["start".to_string(), "/abort".to_string()]);

    marmennill::ui::run_session(&cfg, &mut renderer, None, Some(manager))
        .await
        .expect("run_session should complete");

    let backend_calls = calls.load(Ordering::SeqCst);
    // 1 initial turn + 5 auto-nudges before hitting the 5-retry safeguard and yielding to read_input
    assert_eq!(
        backend_calls, 6,
        "expected 1 initial turn + 5 auto-nudge retries = 6 backend calls, but got {backend_calls}"
    );
}

/// The verbatim body the reported OpenAI-compatible backend answered with for
/// **every** chat request: HTTP 200, `Content-Type: text/event-stream`, one frame
/// whose delta is empty and whose `finish_reason` is the provider's filter marker,
/// then the `[DONE]` sentinel.
const CONTENT_FILTERED_SSE_BODY: &str =
    "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"content_filter\"}]}\n\ndata: [DONE]\n\n";

/// The reported scenario end to end, at the Manager seam: an **unfinished**
/// execution plan on disk plus a backend that answers every request with the
/// provider's filter marker.
///
/// Before the fix this turn was nudged `(1 + 3)` times by the stream channel and
/// then `(1 + 5)` times by the Manager's plan auto-nudge — 24 HTTP requests per
/// turn, no output, and a spinner that never stopped. Now the turn costs exactly
/// one request and returns to the user with the reason.
///
/// This lives in `tests/test_ui_session.rs` rather than `src/ui/session_tests.rs`
/// because the plan auto-nudge and the round loop are only reachable through a
/// real `run_session` over a `Plan` on disk: the harness here (`ScriptedRenderer`,
/// `TEST_MUTEX`, `Plan::at`, `tempfile`) is exactly the one the neighbouring
/// auto-nudge test uses, and the durable bundle is the only place the assembled
/// history can be read back from.
#[tokio::test]
async fn test_ui_session_stops_a_filtered_turn_after_one_request() {
    let _lock = TEST_MUTEX.lock().await;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    let calls = Arc::new(AtomicUsize::new(0));
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with({
            let calls = calls.clone();
            move |_req: &wiremock::Request| {
                calls.fetch_add(1, Ordering::SeqCst);
                // The reported body, for EVERY request.
                ResponseTemplate::new(200)
                    .insert_header("Content-Type", "text/event-stream")
                    .set_body_string(CONTENT_FILTERED_SSE_BODY)
            }
        })
        .mount(&server)
        .await;

    let cfg = config_for_backend(&server.uri());
    let tmp = tempfile::tempdir().expect("tempdir");
    let plan = marmennill::manager::phase::Plan::at(tmp.path());
    plan.create("# Plan\n- [ ] [t-001] incomplete task\n")
        .expect("plan created");

    // The plan file is the durable witness: a turn that planned, ticked, archived
    // or re-dispatched anything would rewrite these bytes.
    let plan_before = std::fs::read(plan.plan_path()).expect("plan bytes readable");

    let manager = Arc::new(marmennill::orchestrator::OrchestratorManager::new(
        marmennill::llm::ChatClient::new(&cfg.backend_url, "test-model"),
        plan.clone(),
        Arc::new(marmennill::harness::HarnessStats::new()),
    ));
    let mut renderer = ScriptedRenderer::new(vec!["start".to_string(), "/abort".to_string()]);

    marmennill::ui::run_session(&cfg, &mut renderer, None, Some(manager))
        .await
        .expect("a filtered reply is a reported failure, never a session failure");

    // 1. Exactly ONE chat request: no empty-production nudge, no plan auto-nudge.
    let backend_calls = calls.load(Ordering::SeqCst);
    assert_eq!(
        backend_calls, 1,
        "a filtered reply must stop the turn after one request (pre-fix: 24); \
         the Manager must not re-ask with the identical transcript"
    );

    // 2. The plan file is byte-identical: nothing was planned, ticked or archived.
    let plan_after = std::fs::read(plan.plan_path()).expect("plan still on disk");
    assert_eq!(
        plan_after, plan_before,
        "a filtered turn must leave the execution plan untouched"
    );

    // 3. No tool was dispatched.
    assert!(
        !renderer
            .events
            .iter()
            .any(|event| matches!(event, Event::ToolCall(_))),
        "a filtered turn must dispatch nothing; events: {:?}",
        renderer.events
    );

    // 4. The user is told why, and that the turn is no longer waiting.
    let status = renderer
        .events
        .iter()
        .filter_map(|event| match event {
            Event::Status(text) => Some(text.clone()),
            _ => None,
        })
        .find(|text| text.contains("content_filter") && text.contains("Ready"))
        .unwrap_or_else(|| {
            panic!(
                "the user must see the reason and a cleared spinner; events: {:?}",
                renderer.events
            )
        });
    assert_eq!(
        status, "LLM error: content_filter (Ready)",
        "the status line is the reason the backend reported, not a text-matched bucket"
    );

    // 5. The assembled history still carries its messages: nothing was appended by
    //    the filtered turn, nothing was compacted, reset or trimmed. The committed
    //    bundle member a `--resume` reads is the only place this transcript is
    //    observable after the turn, so it is the witness.
    let bundle = plan.session_bundle_path();
    let durable = bundle_member(&bundle, marmennill::session::MANAGER_FILE);
    let manager_file: serde_json::Value =
        serde_json::from_str(&durable).expect("manager.json is JSON");
    let messages = manager_file["section"]["messages"]
        .as_array()
        .unwrap_or_else(|| panic!("manager.json carries a messages array; got: {durable}"));
    assert_eq!(
        messages.len(),
        2,
        "the history is exactly [system prompt, user goal]: the filtered turn appended \
         nothing and nothing was compacted or reset; got: {durable}"
    );
    assert_eq!(messages[0]["role"], "system");
    assert_eq!(messages[1]["role"], "user");
    assert!(
        messages[1]["content"]
            .as_str()
            .unwrap_or_default()
            .contains("start"),
        "the user goal must still be the pinned second message; got: {durable}"
    );
}

#[tokio::test]
async fn rejected_model_pause_does_not_disable_plan_progress() {
    let _lock = TEST_MUTEX.lock().await;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    let calls = Arc::new(AtomicUsize::new(0));
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with({
            let calls = calls.clone();
            move |_req: &wiremock::Request| {
                let turn = calls.fetch_add(1, Ordering::SeqCst);
                let body = if turn == 0 {
                    tool_call_sse(
                        "pause-1",
                        "pause_execution",
                        r#"{"reason":"Ask for input"}"#,
                    )
                } else {
                    completion_sse("Continuing the task.")
                };
                ResponseTemplate::new(200).set_body_string(body)
            }
        })
        .mount(&server)
        .await;

    let cfg = config_for_backend(&server.uri());
    let tmp = tempfile::tempdir().unwrap();
    let plan = marmennill::manager::phase::Plan::at(tmp.path());
    plan.create("# Plan\n- [ ] [t-001] incomplete task\n")
        .unwrap();
    let manager = Arc::new(marmennill::orchestrator::OrchestratorManager::new(
        marmennill::llm::ChatClient::new(&cfg.backend_url, "test-model"),
        plan,
        Arc::new(marmennill::harness::HarnessStats::new()),
    ));
    let mut renderer = ScriptedRenderer::new(vec!["start".to_string(), "/abort".to_string()]);
    marmennill::ui::run_session(&cfg, &mut renderer, None, Some(manager))
        .await
        .unwrap();
    assert!(
        calls.load(Ordering::SeqCst) >= 3,
        "a rejected pause must not suppress auto-nudges"
    );
    assert!(
        renderer
            .events
            .iter()
            .any(|event| { matches!(event, Event::Status(text) if text.contains("Auto-nudge")) })
    );
}

fn tool_call_sse(id: &str, name: &str, args: &str) -> String {
    format!(
        "data: {}\n\ndata: [DONE]\n\n",
        serde_json::json!({
            "id": "chatcmpl-1",
            "choices": [{
                "delta": {
                    "tool_calls": [{
                        "index": 0,
                        "id": id,
                        "type": "function",
                        "function": {
                            "name": name,
                            "arguments": args
                        }
                    }]
                },
                "finish_reason": null
            }]
        })
    )
}

/// Verify that when mid-flight steering arbitration decides `AbortImmediately`,
/// the session aborts the current turn, clears the abort flag, injects the steering
/// redirection into context, and stays alive for the subsequent turn instead of exiting.
#[tokio::test]
async fn test_ui_session_steer_abort_redirection_resets_abort_and_continues() {
    let _lock = TEST_MUTEX.lock().await;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    let assistant_turns = Arc::new(AtomicUsize::new(0));
    let arbitrator_calls = Arc::new(AtomicUsize::new(0));

    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with({
            let assistant_turns = assistant_turns.clone();
            let arbitrator_calls = arbitrator_calls.clone();
            move |req: &wiremock::Request| {
                let body_str = String::from_utf8_lossy(&req.body);
                if body_str.contains("Steer Arbitrator") || body_str.contains("Arbitrate the user")
                {
                    arbitrator_calls.fetch_add(1, Ordering::SeqCst);
                    let body =
                        completion_sse(r#"{"decision": "AbortImmediately", "response": null}"#);
                    ResponseTemplate::new(200).set_body_string(body)
                } else {
                    let n = assistant_turns.fetch_add(1, Ordering::SeqCst);
                    let body = if n == 0 {
                        tool_call_sse("call_1", "read_file", r#"{"path": "Cargo.toml"}"#)
                    } else {
                        completion_sse("Second turn response redirected to user instruction.")
                    };
                    ResponseTemplate::new(200).set_body_string(body)
                }
            }
        })
        .mount(&server)
        .await;

    let cfg = config_for_backend(&server.uri());

    // Scripted input:
    // Initial goal: "start long task"
    // Mid-flight poll input: "" (before turn 1), then "stop and list files instead" during tool execution
    // After turn 2: "/abort" to finish
    let mut renderer = ScriptedRenderer::with_poll(
        vec!["start long task".to_string(), "/abort".to_string()],
        vec![String::new(), "stop and list files instead".to_string()],
    );

    let tmp = tempfile::tempdir().expect("tempdir");
    let plan = marmennill::manager::Plan::at(tmp.path());
    let stats = std::sync::Arc::new(marmennill::harness::HarnessStats::new());
    let manager = std::sync::Arc::new(marmennill::orchestrator::OrchestratorManager::new(
        marmennill::llm::ChatClient::new(server.uri(), "marmel-manager"),
        plan,
        stats,
    ));

    marmennill::ui::run_session(&cfg, &mut renderer, None, Some(manager))
        .await
        .expect("run_session should complete without error");

    let total_assistant_turns = assistant_turns.load(Ordering::SeqCst);
    assert!(
        total_assistant_turns >= 2,
        "expected at least 2 assistant turns (turn 1 aborted + turn 2 redirection), but got {total_assistant_turns}"
    );

    assert!(renderer.aborted(), "session should end via final /abort");
}

/// Verify that when user inputs a question mid-stream during LLM generation,
/// the active stream pauses immediately, the steer arbitrator answers with RespondDirectly,
/// and the stream seamlessly resumes with assistant prefix continuation, delivering the full answer.
#[tokio::test]
async fn test_ui_session_stream_pause_and_resume_on_user_question() {
    let _lock = TEST_MUTEX.lock().await;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    let assistant_requests = Arc::new(AtomicUsize::new(0));
    let arbitrator_calls = Arc::new(AtomicUsize::new(0));

    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with({
            let assistant_requests = assistant_requests.clone();
            let arbitrator_calls = arbitrator_calls.clone();
            move |req: &wiremock::Request| {
                let body_str = String::from_utf8_lossy(&req.body);
                if body_str.contains("Steer Arbitrator") || body_str.contains("Arbitrate the user")
                {
                    arbitrator_calls.fetch_add(1, Ordering::SeqCst);
                    let body = completion_sse(
                        r#"{"decision": "RespondDirectly", "response": "I am currently analyzing your project files."}"#,
                    );
                    ResponseTemplate::new(200).set_body_string(body)
                } else {
                    let n = assistant_requests.fetch_add(1, Ordering::SeqCst);
                    let body = if n == 0 {
                        // Part 1 before pause
                        completion_sse("First part of generation...")
                    } else {
                        // Part 2 continuation after resume
                        completion_sse(" and second part after resume.")
                    };
                    ResponseTemplate::new(200).set_body_string(body)
                }
            }
        })
        .mount(&server)
        .await;

    let cfg = config_for_backend(&server.uri());

    // Scripted input:
    // Initial goal: "start generation task"
    // Mid-flight poll input: "what are you doing?"
    // After turn: "/abort" to finish session
    let mut renderer = ScriptedRenderer::with_poll(
        vec!["start generation task".to_string(), "/abort".to_string()],
        vec![
            String::new(),
            String::new(),
            String::new(),
            "what are you doing?".to_string(),
        ],
    );

    let tmp = tempfile::tempdir().expect("tempdir");
    let plan = marmennill::manager::Plan::at(tmp.path());
    let stats = std::sync::Arc::new(marmennill::harness::HarnessStats::new());
    let manager = std::sync::Arc::new(marmennill::orchestrator::OrchestratorManager::new(
        marmennill::llm::ChatClient::new(server.uri(), "marmel-manager"),
        plan,
        stats,
    ));

    marmennill::ui::run_session(&cfg, &mut renderer, None, Some(manager))
        .await
        .expect("run_session should complete without error");

    let arb = arbitrator_calls.load(Ordering::SeqCst);
    assert_eq!(
        arb, 1,
        "steer arbitrator should have been invoked exactly once"
    );

    let reqs = assistant_requests.load(Ordering::SeqCst);
    assert_eq!(
        reqs, 2,
        "expected initial stream + continuation stream = 2 assistant requests"
    );

    assert!(renderer.aborted(), "session should end via final /abort");
}

/// Verify that a running specialist stream on a shared model can be preempted
/// by the Steer Arbitrator, yielding its GPU/model slot, and subsequently
/// resumed seamlessly via Assistant Prefill continuation.
#[tokio::test]
async fn test_specialist_stream_preemption_and_resumption_on_shared_model() {
    let _lock = TEST_MUTEX.lock().await;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();

    let (first_chunk_sent_tx, first_chunk_sent_rx) = tokio::sync::oneshot::channel();
    let (preempt_done_tx, preempt_done_rx) = tokio::sync::oneshot::channel();

    tokio::spawn(async move {
        // First connection: initial specialist stream
        let (mut stream, _) = listener.accept().await.unwrap();
        let mut buf = [0u8; 1024];
        let _ = stream.read(&mut buf).await;

        let headers = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\n\r\n";
        stream.write_all(headers.as_bytes()).await.unwrap();

        let chunk1_data =
            "data: {\"choices\":[{\"delta\":{\"content\":\"Specialist part 1...\"}}]}\n\n";
        let chunk1 = format!("{:x}\r\n{}\r\n", chunk1_data.len(), chunk1_data);
        stream.write_all(chunk1.as_bytes()).await.unwrap();

        // Give client time to read and parse chunk 1
        tokio::time::sleep(std::time::Duration::from_millis(30)).await;

        let _ = first_chunk_sent_tx.send(());

        // Wait until steer preemption has been registered
        let _ = preempt_done_rx.await;

        // Send chunk 2 to trigger poll_control inside on_chunk_with_sink
        let chunk2_data = "data: {\"choices\":[{\"delta\":{\"content\":\" (cutting)\"}}]}\n\n";
        let chunk2 = format!("{:x}\r\n{}\r\n", chunk2_data.len(), chunk2_data);
        let _ = stream.write_all(chunk2.as_bytes()).await;

        // Client drops stream when paused.
        // Second connection: continuation stream after resume
        if let Ok((mut stream2, _)) = listener.accept().await {
            let mut buf2 = [0u8; 1024];
            let _ = stream2.read(&mut buf2).await;
            let headers2 = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\n\r\n";
            stream2.write_all(headers2.as_bytes()).await.unwrap();

            let chunk_cont_data = "data: {\"choices\":[{\"delta\":{\"content\":\" and specialist part 2 completed.\"}}]}\n\n";
            let chunk_cont = format!("{:x}\r\n{}\r\n", chunk_cont_data.len(), chunk_cont_data);
            stream2.write_all(chunk_cont.as_bytes()).await.unwrap();

            let done_data = "data: [DONE]\n\n";
            let done_chunk = format!("{:x}\r\n{}\r\n0\r\n\r\n", done_data.len(), done_data);
            stream2.write_all(done_chunk.as_bytes()).await.unwrap();
        }
    });

    let client = marmennill::llm::ChatClient::new(format!("http://{addr}/v1"), "shared-model");
    let req = marmennill::types::ChatRequest {
        model: "shared-model".to_string(),
        messages: vec![marmennill::types::Message::User {
            content: "write code".to_string(),
        }],
        temperature: None,
        top_p: None,
        frequency_penalty: None,
        presence_penalty: None,
        stream: Some(true),
        enable_thinking: None,
        reasoning_effort: None,
        tools: None,
    };

    let mut rep_detector = marmennill::harness::monitor::RepetitionDetector::new(3, 5);
    let mut sink =
        marmennill::orchestrator::PreemptibleStreamSink::register("coder", "shared-model");

    // Spawn specialist stream in background
    let specialist_task = tokio::spawn(async move {
        marmennill::llm::chat_stream_resumable(
            &client,
            &req,
            &mut sink,
            512,
            16384,
            &mut rep_detector,
            false,
            None,
        )
        .await
    });

    // Wait until specialist received first chunk
    first_chunk_sent_rx.await.unwrap();

    // Now preempt the active stream for the Steer Arbitrator
    let preempt_fut =
        marmennill::orchestrator::preempt_conflicting_stream("shared-model", "what is happening?");

    // Unblock the mock server to deliver chunk 2 so the client polls control and pauses
    let _ = preempt_done_tx.send(());

    let handle = preempt_fut.await;
    assert!(
        matches!(handle, marmennill::orchestrator::PreemptHandle::Active(_)),
        "expected an active preempt handle for conflicting shared-model stream"
    );

    // Arbitrator finishes and grants resumption
    handle.complete_all(marmennill::llm::PauseAction::Resume);

    let stream_out = specialist_task
        .await
        .expect("specialist task join")
        .expect("stream resumable result");

    assert!(
        stream_out.reply.content.contains("Specialist part 1..."),
        "result should contain pre-pause content"
    );
    assert!(
        stream_out
            .reply
            .content
            .contains("and specialist part 2 completed."),
        "result should contain post-resumption content"
    );
}

#[tokio::test]
async fn test_steering_conversation_history_accumulates_and_passes_to_arbitrator() {
    let _lock = TEST_MUTEX.lock().await;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    let server = MockServer::start().await;
    let received_bodies = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let rb = received_bodies.clone();

    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(move |req: &wiremock::Request| {
            let body = String::from_utf8_lossy(&req.body).to_string();
            rb.lock().unwrap().push(body.clone());
            if body.contains("How many are left?") {
                ResponseTemplate::new(200).set_body_string(
                    "data: {\"id\":\"c2\",\"choices\":[{\"delta\":{\"content\":\"{\\\"decision\\\": \\\"RespondDirectly\\\", \\\"response\\\": \\\"There are 2 tests remaining.\\\"}\"},\"finish_reason\":null}]}\n\ndata: [DONE]\n\n"
                )
            } else {
                ResponseTemplate::new(200).set_body_string(
                    "data: {\"id\":\"c1\",\"choices\":[{\"delta\":{\"content\":\"{\\\"decision\\\": \\\"RespondDirectly\\\", \\\"response\\\": \\\"Running tests right now.\\\"}\"},\"finish_reason\":null}]}\n\ndata: [DONE]\n\n"
                )
            }
        })
        .mount(&server)
        .await;

    let client =
        marmennill::llm::ChatClient::new(format!("{}/v1", server.uri()), "test".to_string());
    let stats = Arc::new(marmennill::harness::HarnessStats::new());
    let (arb_tx, mut arb_rx) = tokio::sync::mpsc::unbounded_channel();
    let mut renderer = ScriptedRenderer::new(vec![]);
    let steering_history = Arc::new(std::sync::RwLock::new(Vec::<(String, String)>::new()));

    // Turn 1: user asks "What are you doing now?"
    marmennill::ui::bridge::spawn_steer_arbitration(
        &client,
        stats.clone(),
        "build system",
        &[],
        "What are you doing now?".to_string(),
        &arb_tx,
        &mut renderer,
        Some(Arc::clone(&steering_history)),
    );

    loop {
        if let Some(event) = arb_rx.recv().await
            && matches!(
                event,
                marmennill::ui::bridge::SteerArbEvent::Finished { .. }
            )
        {
            break;
        }
    }

    {
        let hist = steering_history.read().unwrap();
        assert_eq!(hist.len(), 1);
        assert_eq!(hist[0].0, "What are you doing now?");
        assert!(hist[0].1.contains("Running tests right now."));
    }

    // Turn 2: user asks "How many are left?"
    marmennill::ui::bridge::spawn_steer_arbitration(
        &client,
        stats.clone(),
        "build system",
        &[],
        "How many are left?".to_string(),
        &arb_tx,
        &mut renderer,
        Some(Arc::clone(&steering_history)),
    );

    loop {
        if let Some(event) = arb_rx.recv().await
            && matches!(
                event,
                marmennill::ui::bridge::SteerArbEvent::Finished { .. }
            )
        {
            break;
        }
    }

    {
        let hist = steering_history.read().unwrap();
        assert_eq!(hist.len(), 2);
        assert_eq!(hist[1].0, "How many are left?");
        assert!(hist[1].1.contains("There are 2 tests remaining."));
    }

    let bodies = received_bodies.lock().unwrap();
    assert!(bodies.len() >= 2);
    let second_req = &bodies[1];
    assert!(
        second_req.contains("What are you doing now?")
            && second_req.contains("Running tests right now."),
        "Second request must contain the accumulated conversation history, got: {second_req}"
    );
}

#[tokio::test]
async fn test_steering_conversation_history_accumulates_worker_reply_to_arbitrator() {
    let _lock = TEST_MUTEX.lock().await;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    let server = MockServer::start().await;
    let received_bodies = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let rb = received_bodies.clone();

    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(move |req: &wiremock::Request| {
            let body = String::from_utf8_lossy(&req.body).to_string();
            rb.lock().unwrap().push(body.clone());
            if body.contains("Original User Inquiry") {
                // Evaluation of worker reply
                ResponseTemplate::new(200).set_body_string(
                    "data: {\"id\":\"c_eval\",\"choices\":[{\"delta\":{\"content\":\"{\\\"decision\\\": \\\"SynthesizeResponse\\\", \\\"response\\\": \\\"The coder removed the jit_invalidate_all() calls and ctest passes 7/7.\\\"}\"},\"finish_reason\":null}]}\n\ndata: [DONE]\n\n"
                )
            } else if body.contains("How did the test go?") {
                // Turn 2: user asks follow-up
                ResponseTemplate::new(200).set_body_string(
                    "data: {\"id\":\"c2\",\"choices\":[{\"delta\":{\"content\":\"{\\\"decision\\\": \\\"RespondDirectly\\\", \\\"response\\\": \\\"The test went fine.\\\"}\"},\"finish_reason\":null}]}\n\ndata: [DONE]\n\n"
                )
            } else {
                // Turn 1: user asks "How is the coder doing?" -> ForwardToWorker
                ResponseTemplate::new(200).set_body_string(
                    "data: {\"id\":\"c1\",\"choices\":[{\"delta\":{\"content\":\"{\\\"decision\\\": \\\"ForwardToWorker\\\", \\\"subtasks\\\": [{\\\"tool_call_id\\\": \\\"call_1\\\", \\\"action\\\": \\\"ForwardNotice\\\", \\\"agent_name\\\": \\\"coder\\\", \\\"message\\\": \\\"How is the coder doing?\\\"}]}\"},\"finish_reason\":null}]}\n\ndata: [DONE]\n\n"
                )
            }
        })
        .mount(&server)
        .await;

    let client =
        marmennill::llm::ChatClient::new(format!("{}/v1", server.uri()), "test".to_string());
    let cfg = marmennill::config::Config {
        backend_url: format!("{}/v1", server.uri()),
        ..Default::default()
    };
    marmennill::config::set_active(cfg);

    let stats = Arc::new(marmennill::harness::HarnessStats::new());
    let (arb_tx, mut arb_rx) = tokio::sync::mpsc::unbounded_channel();
    let (event_tx, _event_rx) = tokio::sync::mpsc::unbounded_channel();
    marmennill::orchestrator::set_event_sender(event_tx);

    // **The notice has to land where a live worker drains it.** The arbitrator addresses the
    // `ForwardNotice` with `agent_name: "coder"` and a `tool_call_id` that is *not* a registry
    // task id (`call_1`, an OpenAI-style id). The bridge must resolve that to the effective key
    // of a live worker — filing it under `call_1` would create an inbox nobody drains, leave the
    // history entry pending for the whole 10-minute TTL and get the worker's correct reply back
    // as `worker-mismatch`.
    let worker = marmennill::orchestrator::register_active_worker_with_token(
        Some("t-ui-1".to_string()),
        "coder".to_string(),
        "build PPC JIT".to_string(),
        Some(tokio_util::sync::CancellationToken::new()),
    );
    let worker_key = worker.0.clone();

    let mut renderer = ScriptedRenderer::new(vec![]);
    let steering_history = Arc::new(std::sync::RwLock::new(Vec::<(String, String)>::new()));
    marmennill::orchestrator::set_steering_history(Arc::clone(&steering_history));

    // Turn 1: user asks "How is the coder doing?"
    marmennill::ui::bridge::spawn_steer_arbitration(
        &client,
        stats.clone(),
        "build PPC JIT",
        &[],
        "How is the coder doing?".to_string(),
        &arb_tx,
        &mut renderer,
        Some(Arc::clone(&steering_history)),
    );

    loop {
        if let Some(event) = arb_rx.recv().await
            && matches!(
                event,
                marmennill::ui::bridge::SteerArbEvent::Finished { .. }
            )
        {
            break;
        }
    }

    // Verify history recorded initial pending status
    let notice_id = {
        let hist = steering_history.read().unwrap();
        assert_eq!(hist.len(), 1);
        assert_eq!(hist[0].0, "How is the coder doing?");
        assert!(hist[0].1.contains("awaiting specialist reply"));
        // Extract notice id from recorded text (e.g. "Forwarded notice notice-1 to coder...")
        let text = &hist[0].1;
        let start = text.find("notice-").unwrap();
        let end = text[start..]
            .find(' ')
            .map(|i| start + i)
            .unwrap_or(text.len());
        text[start..end].to_string()
    };

    // The recorded entry names the worker that was really addressed, and exactly one
    // copy of that notice is queued for it.
    {
        let hist = steering_history.read().unwrap();
        assert!(
            hist[0].1.contains(&worker_key),
            "the history entry must name the effective key the notice was filed under \
             ({worker_key}), got: {}",
            hist[0].1
        );
    }
    let queued = marmennill::orchestrator::notice::peek_worker_inbox(&worker_key);
    assert_eq!(
        queued.len(),
        1,
        "exactly one notice may be queued for the addressed worker, got {queued:?}"
    );
    assert_eq!(queued[0].notice_id, notice_id);
    assert_eq!(queued[0].target_worker, worker_key);
    assert!(
        !marmennill::orchestrator::notice::has_worker_inbox("call_1"),
        "an unresolved tool-call id must never become an inbox key no worker drains"
    );

    // Specialist worker replies via handle_reply_to_arbitrator_async
    let args = serde_json::json!({
        "notice_id": notice_id,
        "message": "Status: removed the two jit_invalidate_all() calls and ctest passes 7/7."
    });
    let reply_res = marmennill::harness::handle_reply_to_arbitrator_async("coder", &args).await;
    assert!(
        reply_res.is_ok(),
        "the addressed worker's reply must be accepted, got {reply_res:?}"
    );
    assert!(marmennill::orchestrator::get_pending_notice(&notice_id).is_none());
    assert!(
        marmennill::orchestrator::notice::peek_worker_inbox(&worker_key).is_empty(),
        "the queued copy must be retired once the notice is answered"
    );

    // Verify history was UPDATED with worker reply and synthesized response
    {
        let hist = steering_history.read().unwrap();
        assert_eq!(hist.len(), 1);
        assert_eq!(hist[0].0, "How is the coder doing?");
        assert!(
            hist[0]
                .1
                .contains("The coder removed the jit_invalidate_all() calls and ctest passes 7/7.")
        );
        assert!(hist[0].1.contains("[Specialist coder]:"));
        assert!(!hist[0].1.contains("awaiting specialist reply"));
    }

    // Turn 2: user asks "How did the test go?"
    marmennill::ui::bridge::spawn_steer_arbitration(
        &client,
        stats.clone(),
        "build PPC JIT",
        &[],
        "How did the test go?".to_string(),
        &arb_tx,
        &mut renderer,
        Some(Arc::clone(&steering_history)),
    );

    loop {
        if let Some(event) = arb_rx.recv().await
            && matches!(
                event,
                marmennill::ui::bridge::SteerArbEvent::Finished { .. }
            )
        {
            break;
        }
    }

    let bodies = received_bodies.lock().unwrap();
    let turn2_req = bodies
        .iter()
        .find(|b| b.contains("How did the test go?"))
        .expect("Turn 2 request must exist");
    assert!(
        turn2_req
            .contains("The coder removed the jit_invalidate_all() calls and ctest passes 7/7."),
        "Turn 2 request must contain the specialist reply from steering history! Request was: {turn2_req}"
    );
}

/// Contract guard for the **notice → reply → answer** loop at the bridge edge.
///
/// Three assertions the earlier tests only reached indirectly:
/// 1. **One steer decision, one notice.** A `ForwardNotice` subtask must file exactly one copy,
///    and only for the addressed worker — no second copy under the subtask's `tool_call_id`, the
///    bare role name, or a broadcast key.
/// 2. **The rewrite travels, not the raw user line.** The arbitrator rewrites the instruction
///    when it forwards it. The queued copy, the pending copy and the arbitrator turn that is
///    later built from that copy must all carry the rewrite; the raw user line belongs to the
///    steer request only.
/// 3. **One worker reply, one answer.** An accepted reply costs exactly one arbitrator turn and
///    emits exactly one `Event::SteerResponse`. The `already-replied` rejection may appear only
///    for a genuine duplicate — never for the first reply, and a refused duplicate must not cost
///    a second turn or a second answer.
#[tokio::test]
async fn test_steering_one_notice_per_steer_carries_the_rewrite_and_exactly_one_answer() {
    let _lock = TEST_MUTEX.lock().await;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    // Deliberately unlike each other: a copy of the raw user line must never pass as the rewrite.
    const RAW_USER_LINE: &str = "yo is the parser stuff finished";
    const ARBITRATOR_REWRITE: &str =
        "Report the current state of the parser refactor and the suite result.";
    const WORKER_ANSWER: &str = "Refactor is done, suite green at 214/214.";
    const ARBITRATOR_REPLY: &str =
        "The coder finished the parser refactor; the suite passes 214 of 214.";

    // Arbitrator turn of a worker-reply evaluation vs. the steer arbitration request, told apart
    // by the reply-evaluation prompt (`evaluate_worker_reply` renders "Original User Inquiry:").
    const STEER_SSE: &str = "data: {\"id\":\"c_steer\",\"choices\":[{\"delta\":{\"content\":\"{\\\"decision\\\": \\\"ForwardToWorker\\\", \\\"subtasks\\\": [{\\\"tool_call_id\\\": \\\"call_ui_c\\\", \\\"action\\\": \\\"ForwardNotice\\\", \\\"agent_name\\\": \\\"coder\\\", \\\"message\\\": \\\"__REWRITE__\\\"}]}\"},\"finish_reason\":null}]}\n\ndata: [DONE]\n\n";
    const EVAL_SSE: &str = "data: {\"id\":\"c_eval\",\"choices\":[{\"delta\":{\"content\":\"{\\\"decision\\\": \\\"SynthesizeResponse\\\", \\\"response\\\": \\\"__ANSWER__\\\"}\"},\"finish_reason\":null}]}\n\ndata: [DONE]\n\n";

    let server = MockServer::start().await;
    let received_bodies = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let rb = received_bodies.clone();

    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(move |req: &wiremock::Request| {
            let body = String::from_utf8_lossy(&req.body).to_string();
            rb.lock().unwrap().push(body.clone());
            if body.contains("Original User Inquiry") {
                ResponseTemplate::new(200)
                    .set_body_string(EVAL_SSE.replace("__ANSWER__", ARBITRATOR_REPLY))
            } else {
                ResponseTemplate::new(200)
                    .set_body_string(STEER_SSE.replace("__REWRITE__", ARBITRATOR_REWRITE))
            }
        })
        .mount(&server)
        .await;

    let client =
        marmennill::llm::ChatClient::new(format!("{}/v1", server.uri()), "test".to_string());
    marmennill::config::set_active(Config {
        backend_url: format!("{}/v1", server.uri()),
        ..Default::default()
    });

    let stats = Arc::new(marmennill::harness::HarnessStats::new());
    let (arb_tx, mut arb_rx) = tokio::sync::mpsc::unbounded_channel();
    let (event_tx, mut event_rx) = tokio::sync::mpsc::unbounded_channel();
    marmennill::orchestrator::set_event_sender(event_tx);

    let worker_token = tokio_util::sync::CancellationToken::new();
    let worker = marmennill::orchestrator::register_active_worker_with_token(
        Some("t-ui-7".to_string()),
        "coder".to_string(),
        "build PPC JIT".to_string(),
        Some(worker_token.clone()),
    );
    let worker_key = worker.0.clone();

    let steering_history = Arc::new(std::sync::RwLock::new(Vec::<(String, String)>::new()));
    marmennill::orchestrator::set_steering_history(Arc::clone(&steering_history));
    let mut renderer = ScriptedRenderer::new(vec![]);

    // ---- Steer decision: ForwardNotice with the arbitrator's rewrite -------------------
    marmennill::ui::bridge::spawn_steer_arbitration(
        &client,
        stats.clone(),
        "build PPC JIT",
        &[],
        RAW_USER_LINE.to_string(),
        &arb_tx,
        &mut renderer,
        Some(Arc::clone(&steering_history)),
    );

    let forwarded = loop {
        let event = arb_rx.recv().await.expect("arbitration channel open");
        if let marmennill::ui::bridge::SteerArbEvent::Finished {
            forwarded: posted, ..
        } = event
        {
            break posted;
        }
    };
    assert_eq!(
        forwarded.len(),
        1,
        "one ForwardNotice subtask must file exactly one notice, got {forwarded:?}"
    );
    assert_eq!(forwarded[0].1, worker_key.to_ascii_lowercase());
    let notice_id = forwarded[0].0.clone();

    // Exactly one queued copy, and it sits in the addressed worker's inbox only.
    let mut aliases = vec![
        worker_key.clone(),
        "coder".to_string(),
        "t-ui-7".to_string(),
        "call_ui_c".to_string(),
        "worker".to_string(),
        "*".to_string(),
    ];
    aliases.sort();
    aliases.dedup();
    let copies: Vec<(String, usize)> = aliases
        .iter()
        .map(|key| {
            (
                key.clone(),
                marmennill::orchestrator::notice::worker_inbox_len(key),
            )
        })
        .filter(|(_, queued)| *queued > 0)
        .collect();
    assert_eq!(
        copies,
        vec![(worker_key.to_ascii_lowercase(), 1)],
        "a steer decision must file exactly one notice copy, for the addressed worker only"
    );
    assert!(
        !marmennill::orchestrator::notice::has_worker_inbox("call_ui_c"),
        "the subtask's tool-call id must never become an inbox key"
    );

    // What the worker is handed is the **rewrite**, and it carries the id to echo back.
    let queued = marmennill::orchestrator::notice::peek_worker_inbox(&worker_key);
    assert_eq!(queued.len(), 1);
    assert_eq!(
        queued[0].user_inquiry, ARBITRATOR_REWRITE,
        "the delivered notice must carry the arbitrator's rewrite"
    );
    assert_ne!(
        queued[0].user_inquiry, RAW_USER_LINE,
        "the raw user line must not be what is forwarded"
    );
    assert_eq!(queued[0].notice_id, notice_id);
    let rendered = marmennill::orchestrator::render_notice_for_worker(&queued[0]);
    assert!(rendered.contains(ARBITRATOR_REWRITE) && rendered.contains(&notice_id));
    assert_eq!(
        marmennill::orchestrator::get_pending_notice(&notice_id)
            .expect("the forwarded notice must be pending")
            .user_inquiry,
        ARBITRATOR_REWRITE
    );

    // The steer turn itself must not have answered anything yet.
    let mut turn_one_status: Vec<String> = Vec::new();
    while let Ok(event) = event_rx.try_recv() {
        if let Event::SteerResponse(text) = event {
            turn_one_status.push(text);
        }
    }
    for status in &turn_one_status {
        assert!(
            !status.contains(ARBITRATOR_REPLY),
            "the steer turn must not answer the user with the worker's reply: {status}"
        );
    }

    // ---- Worker reply through the real tool surface ------------------------------------
    let invocation = marmennill::harness::ToolInvocation {
        name: marmennill::tool_names::TOOL_REPLY_TO_ARBITRATOR.to_string(),
        arguments: serde_json::json!({
            "notice_id": notice_id,
            "message": WORKER_ANSWER,
        }),
    };
    let reply = marmennill::orchestrator::CURRENT_WORKER_TOKEN
        .scope(
            worker_token.clone(),
            marmennill::harness::dispatch_for_async(
                &invocation,
                marmennill::harness::ToolCaller::Specialist(marmennill::agents::Agent::Coder),
            ),
        )
        .await;
    let reply = match reply {
        Ok(result) => {
            assert!(
                !result.is_error,
                "the first reply must never be refused, and never as already-replied: {}",
                result.content
            );
            result
        }
        Err(err) => panic!("the addressed worker's reply must be accepted, got {err}"),
    };
    assert!(reply.content.contains("recorded successfully"));

    // One accepted reply = exactly one arbitrator turn, built from the **rewrite**.
    let eval_bodies: Vec<String> = received_bodies
        .lock()
        .unwrap()
        .iter()
        .filter(|body| body.contains("Original User Inquiry"))
        .cloned()
        .collect();
    assert_eq!(
        eval_bodies.len(),
        1,
        "one accepted reply must cost exactly one arbitrator turn"
    );
    assert!(
        eval_bodies[0].contains(ARBITRATOR_REWRITE),
        "the arbitrator turn must see the rewritten inquiry it forwarded"
    );
    assert!(
        !eval_bodies[0].contains(RAW_USER_LINE),
        "the arbitrator turn must not be rebuilt from the raw user line"
    );
    assert!(eval_bodies[0].contains(WORKER_ANSWER));

    // …and exactly one user-visible answer.
    let mut answers: Vec<String> = Vec::new();
    while let Ok(event) = event_rx.try_recv() {
        if let Event::SteerResponse(text) = event {
            answers.push(text);
        }
    }
    assert_eq!(
        answers.len(),
        1,
        "one worker reply must produce exactly one arbitrator answer, got {answers:?}"
    );
    assert!(answers[0].contains(ARBITRATOR_REPLY));

    // The notice is resolved once: pending gone, inbox copy retired, reply recorded.
    assert!(marmennill::orchestrator::get_pending_notice(&notice_id).is_none());
    assert!(marmennill::orchestrator::notice::peek_worker_inbox(&worker_key).is_empty());
    let recorded = marmennill::orchestrator::get_worker_reply(&notice_id)
        .expect("the accepted reply must be recorded");
    assert_eq!(recorded.reply_message, WORKER_ANSWER);
    assert_eq!(recorded.worker_tag, worker_key);

    // A genuine duplicate is the only thing allowed to be told `already-replied` — and refusing
    // it must cost neither a second arbitrator turn nor a second answer.
    let duplicate = marmennill::orchestrator::CURRENT_WORKER_TOKEN
        .scope(
            worker_token.clone(),
            marmennill::harness::dispatch_for_async(
                &invocation,
                marmennill::harness::ToolCaller::Specialist(marmennill::agents::Agent::Coder),
            ),
        )
        .await;
    let detail = match duplicate {
        Err(err) => err.to_string(),
        Ok(ok) => panic!(
            "a second reply for an already resolved notice must be refused, got ok: {:?}",
            ok.content
        ),
    };
    assert!(
        detail.contains("already-replied"),
        "the duplicate must be refused as already-replied, got {detail}"
    );
    assert_eq!(
        received_bodies
            .lock()
            .unwrap()
            .iter()
            .filter(|body| body.contains("Original User Inquiry"))
            .count(),
        1,
        "a refused duplicate must not start a second arbitrator turn"
    );
    let mut extra: Vec<String> = Vec::new();
    while let Ok(event) = event_rx.try_recv() {
        if let Event::SteerResponse(text) = event {
            extra.push(text);
        }
    }
    assert!(
        extra.is_empty(),
        "a refused duplicate must emit no answer, got {extra:?}"
    );

    // One dialogue, one resolved steering-history entry.
    let history = steering_history.read().unwrap();
    assert_eq!(history.len(), 1, "one dialogue, one entry: {history:?}");
    assert_eq!(history[0].0, RAW_USER_LINE);
    assert!(history[0].1.contains(ARBITRATOR_REPLY));
    assert!(
        !history[0].1.contains("awaiting specialist reply"),
        "the pending placeholder must be resolved by the answer, got {}",
        history[0].1
    );
    drop(history);

    drop(worker);
}

/// Root cause 2, end-to-end: a `ForwardNotice` the arbitrator addresses at something **no live
/// worker drains** must be refused **observably** — never filed into a dead inbox.
///
/// The old bridge fell back to `agent_name.unwrap_or(tool_call_id)`, so with no `agent_name`
/// the notice was stored under `call_1`: no worker identity ever drained that key, the
/// steering history sat "awaiting specialist reply" for the whole 10-minute TTL, and the
/// instruction was lost. Here the arbitrator addresses a `ForwardNotice` at an OpenAI-style
/// call id while an unrelated coder worker is live.
#[tokio::test]
async fn test_steering_forward_notice_with_an_unroutable_target_is_refused_visibly() {
    let _lock = TEST_MUTEX.lock().await;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    let server = MockServer::start().await;
    let received_bodies = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let rb = received_bodies.clone();
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(move |req: &wiremock::Request| {
            let body = String::from_utf8_lossy(&req.body).to_string();
            rb.lock().unwrap().push(body.clone());
            // No `agent_name`: only `tool_call_id: "call_dead"` names a target.
            ResponseTemplate::new(200).set_body_string(
                "data: {\"id\":\"c_unroutable\",\"choices\":[{\"delta\":{\"content\":\"{\\\"decision\\\": \\\"ForwardToWorker\\\", \\\"subtasks\\\": [{\\\"tool_call_id\\\": \\\"call_dead\\\", \\\"action\\\": \\\"ForwardNotice\\\", \\\"message\\\": \\\"switch to postgres\\\"}]}\"},\"finish_reason\":null}]}\n\ndata: [DONE]\n\n"
            )
        })
        .mount(&server)
        .await;

    let client =
        marmennill::llm::ChatClient::new(format!("{}/v1", server.uri()), "test".to_string());
    let cfg = marmennill::config::Config {
        backend_url: format!("{}/v1", server.uri()),
        ..Default::default()
    };
    marmennill::config::set_active(cfg);

    let stats = Arc::new(marmennill::harness::HarnessStats::new());
    let (arb_tx, mut arb_rx) = tokio::sync::mpsc::unbounded_channel();
    let (event_tx, _event_rx) = tokio::sync::mpsc::unbounded_channel();
    marmennill::orchestrator::set_event_sender(event_tx);

    // A live worker exists; it simply is not the one the arbitrator addressed.
    let worker = marmennill::orchestrator::register_active_worker_with_token(
        Some("t-ui-2".to_string()),
        "coder".to_string(),
        "build PPC JIT".to_string(),
        Some(tokio_util::sync::CancellationToken::new()),
    );
    let worker_key = worker.0.clone();

    let mut renderer = ScriptedRenderer::new(vec![]);
    let steering_history = Arc::new(std::sync::RwLock::new(Vec::<(String, String)>::new()));
    marmennill::orchestrator::set_steering_history(Arc::clone(&steering_history));

    marmennill::ui::bridge::spawn_steer_arbitration(
        &client,
        stats.clone(),
        "build PPC JIT",
        &[],
        "tell the worker to switch to postgres".to_string(),
        &arb_tx,
        &mut renderer,
        Some(Arc::clone(&steering_history)),
    );

    let mut deltas: Vec<String> = Vec::new();
    loop {
        let Some(event) = arb_rx.recv().await else {
            break;
        };
        if let marmennill::ui::bridge::SteerArbEvent::Delta(text) = &event {
            deltas.push(text.clone());
        }
        if matches!(
            event,
            marmennill::ui::bridge::SteerArbEvent::Finished { .. }
        ) {
            break;
        }
    }

    // **Nothing was filed** — not under the dead token, not onto an unrelated live worker.
    assert!(
        !marmennill::orchestrator::notice::has_worker_inbox("call_dead"),
        "an unroutable token must never become a worker inbox key"
    );
    assert!(
        marmennill::orchestrator::notice::peek_worker_inbox(&worker_key).is_empty(),
        "an unroutable instruction must not be dumped on an unrelated live worker"
    );

    // **It is visible**: named in the streamed arbitrator output and in the recorded entry,
    // and the entry does not pretend a specialist reply is outstanding.
    assert!(
        deltas
            .iter()
            .any(|d| d.contains("no active specialist is addressed by 'call_dead'")),
        "the arbitrator output must name the refused target, got {deltas:?}"
    );
    {
        let hist = steering_history.read().unwrap();
        assert_eq!(hist.len(), 1);
        assert_eq!(hist[0].0, "tell the worker to switch to postgres");
        assert!(
            hist[0].1.contains("not forwarded") && hist[0].1.contains("call_dead"),
            "the recorded entry must report the refused forwarding, got {}",
            hist[0].1
        );
        assert!(
            !hist[0].1.contains("awaiting specialist reply"),
            "a steer that posted no notice must not leave a pending history entry, got {}",
            hist[0].1
        );
    }

    drop(worker);
}

#[tokio::test]
async fn test_stream_preemption_on_synchronous_bridge() {
    let _lock = TEST_MUTEX.lock().await;
    use marmennill::llm::{PauseAction, StreamControl, StreamSink};
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_string(
            "data: {\"id\":\"c1\",\"choices\":[{\"delta\":{\"content\":\"{\\\"decision\\\": \\\"RespondDirectly\\\", \\\"response\\\": \\\"Pausing and answering.\\\"}\"},\"finish_reason\":null}]}\n\ndata: [DONE]\n\n"
        ))
        .mount(&server)
        .await;

    let client = marmennill::llm::ChatClient::new(
        format!("{}/v1", server.uri()),
        "test-shared-model".to_string(),
    );
    let stats = Arc::new(marmennill::harness::HarnessStats::new());

    // Register an active specialist stream using the same model
    let mut specialist_sink =
        marmennill::orchestrator::PreemptibleStreamSink::register("coder", "test-shared-model");

    let mut renderer = ScriptedRenderer::new(vec![]);
    let mut steer_queue = Vec::new();
    let mut steer_abort = false;
    let (arb_tx, _arb_rx) = tokio::sync::mpsc::unbounded_channel();
    let (_arb_tx2, mut arb_rx2) = tokio::sync::mpsc::unbounded_channel();
    let steering_history = Arc::new(std::sync::RwLock::new(Vec::new()));
    let mut panel_rows = Vec::new();

    let mut bridge = marmennill::ui::bridge::RendererSink {
        renderer: &mut renderer,
        steer_queue: &mut steer_queue,
        steer_abort_requested: &mut steer_abort,
        arb_tx: &arb_tx,
        arb_rx: &mut arb_rx2,
        client: &client,
        stats,
        goal: "test goal",
        subagents: &mut panel_rows,
        plan: None,
        ctx: None,
        steering_history: Some(steering_history),
    };

    // Run on_pause concurrently with specialist stream yielding its slot
    let pause_fut = bridge.on_pause("What is the status?");
    let specialist_fut = async {
        // Specialist polls control, sees pause signal, and awaits on_pause action
        let mut attempts = 0;
        loop {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            if matches!(specialist_sink.poll_control(), StreamControl::Pause { .. }) {
                break;
            }
            attempts += 1;
            if attempts > 50 {
                panic!("Specialist did not receive Pause signal in time");
            }
        }
        specialist_sink.on_pause("").await
    };

    let (bridge_action, specialist_action) = tokio::join!(pause_fut, specialist_fut);
    assert_eq!(bridge_action, PauseAction::Resume);
    assert_eq!(specialist_action, PauseAction::Resume);
}

#[tokio::test]
async fn test_steering_arbitrator_sleep_re_invokes_after_delay() {
    let _lock = TEST_MUTEX.lock().await;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, Request, ResponseTemplate};

    let server = MockServer::start().await;
    let req_counter = Arc::new(AtomicUsize::new(0));
    let counter_clone = Arc::clone(&req_counter);

    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(move |_: &Request| {
            let count = counter_clone.fetch_add(1, Ordering::SeqCst);
            if count == 0 {
                // Call 1: Arbitrator decides to Sleep for 1 second
                ResponseTemplate::new(200).set_body_string(
                    "data: {\"id\":\"c1\",\"choices\":[{\"delta\":{\"content\":\"{\\\"decision\\\": \\\"Sleep\\\", \\\"sleep_seconds\\\": 1, \\\"response\\\": \\\"Waiting 1s for tests...\\\"}\"},\"finish_reason\":null}]}\n\ndata: [DONE]\n\n"
                )
            } else {
                // Call 2: After waking up from sleep, Arbitrator is re-invoked and responds directly!
                ResponseTemplate::new(200).set_body_string(
                    "data: {\"id\":\"c2\",\"choices\":[{\"delta\":{\"content\":\"{\\\"decision\\\": \\\"RespondDirectly\\\", \\\"response\\\": \\\"Tests have now completed without errors.\\\"}\"},\"finish_reason\":null}]}\n\ndata: [DONE]\n\n"
                )
            }
        })
        .mount(&server)
        .await;

    let client =
        marmennill::llm::ChatClient::new(format!("{}/v1", server.uri()), "test".to_string());
    let stats = Arc::new(marmennill::harness::HarnessStats::new());
    let (arb_tx, mut arb_rx) = tokio::sync::mpsc::unbounded_channel();
    let mut renderer = ScriptedRenderer::new(vec![]);
    let steering_history = Arc::new(std::sync::RwLock::new(Vec::<(String, String)>::new()));

    marmennill::ui::bridge::spawn_steer_arbitration(
        &client,
        stats.clone(),
        "run tests",
        &[],
        "Wait for tests and report".to_string(),
        &arb_tx,
        &mut renderer,
        Some(Arc::clone(&steering_history)),
    );

    let mut finished_decision = None;
    let mut received_deltas = Vec::new();

    while let Some(event) = arb_rx.recv().await {
        match event {
            marmennill::ui::bridge::SteerArbEvent::Delta(d) => received_deltas.push(d),
            marmennill::ui::bridge::SteerArbEvent::Finished { decision, .. } => {
                finished_decision = decision;
                break;
            }
            _ => {}
        }
    }

    // Verify that the arbitrator was called twice: once for Sleep, and once re-invoked after waking up!
    assert_eq!(req_counter.load(Ordering::SeqCst), 2);

    // Verify deltas include sleep and wake-up notifications
    let all_deltas = received_deltas.join("");
    assert!(all_deltas.contains("sleeping for 1s"));
    assert!(all_deltas.contains("woke up after 1s"));

    // Verify the final decision was RespondDirectly with the re-evaluated answer
    let dec = finished_decision.expect("must have finished decision");
    assert_eq!(dec.decision, "RespondDirectly");
    assert_eq!(
        dec.response.as_deref(),
        Some("Tests have now completed without errors.")
    );

    let hist = steering_history.read().unwrap();
    assert_eq!(hist.len(), 2);
    assert!(hist[0].1.contains("slept for 1s"));
    assert!(
        hist[1]
            .1
            .contains("Tests have now completed without errors.")
    );
}

/// Verify that an interactive session persists what the user saw in the ONE durable
/// session format: the bundle at `Plan::session_bundle_path()`.
///
/// Both records of the visible turn — the user goal and the assistant reply — are
/// pinned in the member a `--resume` reads (`manager.json`), the manifest must list
/// both mandatory members, and the legacy `.ui_transcript.json` journal must not be
/// written again on the way out.
#[tokio::test]
async fn test_ui_session_persists_the_visible_turn_to_the_bundle() {
    let _lock = TEST_MUTEX.lock().await;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(
            ResponseTemplate::new(200).set_body_string(completion_sse("First assistant reply.")),
        )
        .mount(&server)
        .await;

    let tmp = tempfile::tempdir().unwrap();
    let plan = marmennill::manager::phase::Plan::at(tmp.path());
    let cfg = Config {
        backend_url: format!("{}/v1", server.uri()),
        system_prompt_path: PathBuf::from("prompts/system.md"),
        ui_mode: "tui".to_string(),
        ..Config::default()
    };

    // Run one turn with the goal "First goal", then end the session with "/abort".
    let mgr = Arc::new(marmennill::orchestrator::OrchestratorManager::new(
        marmennill::llm::ChatClient::from_config(&cfg),
        plan.clone(),
        Arc::new(marmennill::harness::HarnessStats::new()),
    ));
    let mut renderer = ScriptedRenderer::new(vec!["First goal".to_string(), "/abort".to_string()]);
    marmennill::harness::with_workspace_root(tmp.path(), async {
        marmennill::ui::run_session(&cfg, &mut renderer, None, Some(mgr)).await
    })
    .await
    .expect("session succeeds");

    let bundle = plan.session_bundle_path();
    let members = bundle_members(&bundle);
    assert!(
        members.contains(&marmennill::session::MANAGER_FILE.to_string()),
        "the aborted session must commit a bundle carrying the member a --resume \
         reads; members: {members:?}"
    );
    assert!(
        members.contains(&marmennill::session::UI_FILE.to_string()),
        "the aborted session must commit a bundle carrying the ui member; \
         members: {members:?}"
    );

    let durable = bundle_member(&bundle, marmennill::session::MANAGER_FILE);
    assert!(
        durable.contains("First goal"),
        "the user goal of the visible turn must be in the durable bundle member; \
         got: {durable}"
    );
    assert!(
        durable.contains("First assistant reply."),
        "the assistant reply of the visible turn must be in the durable bundle member; \
         got: {durable}"
    );

    // The legacy journal stays legacy: nothing in the session loop may re-create it.
    assert!(
        !legacy_ui_journal(&plan).exists(),
        "the session must not write the superseded `.ui_transcript.json` again"
    );
}

/// Verify that every session starts from a clean slate and still leaves durable
/// state:
/// 1. Startup loads no prior on-disk state — the scripted line becomes the goal, and
///    that goal is what the committed bundle carries.
/// 2. A stale `.ui_transcript.json` left on disk by an older release is NOT carried
///    into the session's durable state.
/// 3. Nothing rewrites that stale file either: the committed bundle is the sole
///    persistence owner, so the leftover bytes stay exactly as found.
#[tokio::test]
async fn test_ui_session_starts_fresh_and_persists_a_bundle_not_the_legacy_journal() {
    let _lock = TEST_MUTEX.lock().await;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(
            ResponseTemplate::new(200).set_body_string(completion_sse("Fresh session reply.")),
        )
        .mount(&server)
        .await;

    let tmp = tempfile::tempdir().unwrap();
    let plan = marmennill::manager::phase::Plan::at(tmp.path());
    plan.create("# Plan\n- [ ] [t-001] old pending task\n")
        .expect("plan created");

    // Pre-create a stale UI transcript of the kind an older release left behind.
    // Nothing in this crate writes that file, so the fixture spells the stale bytes by
    // hand — that IS the leftover case the session has to live with.
    let stale_journal = legacy_ui_journal(&plan);
    let stale_bytes =
        br#"{"records":[{"type":"User","text":"Old user goal from yesterday"}]}"#.to_vec();
    std::fs::write(&stale_journal, &stale_bytes).expect("stale legacy journal written");

    let cfg = Config {
        backend_url: format!("{}/v1", server.uri()),
        system_prompt_path: PathBuf::from("prompts/system.md"),
        ui_mode: "tui".to_string(),
        ..Config::default()
    };

    let mgr = Arc::new(marmennill::orchestrator::OrchestratorManager::new(
        marmennill::llm::ChatClient::from_config(&cfg),
        plan.clone(),
        Arc::new(marmennill::harness::HarnessStats::new()),
    ));

    // The user provides a brand new goal; it becomes the goal of this session.
    let mut renderer =
        ScriptedRenderer::new(vec!["Brand new goal".to_string(), "/abort".to_string()]);

    marmennill::ui::run_session(&cfg, &mut renderer, None, Some(mgr))
        .await
        .expect("session runs cleanly");

    // 1. A new session leaves durable state of its OWN: the bundle it commits on the
    //    way out carries this run's goal in the member a `--resume` reads.
    let bundle = plan.session_bundle_path();
    let members = bundle_members(&bundle);
    assert!(
        members.contains(&marmennill::session::MANAGER_FILE.to_string()),
        "the aborted session must commit a bundle carrying the member a --resume \
         reads; members: {members:?}"
    );
    let durable = bundle_member(&bundle, marmennill::session::MANAGER_FILE);
    assert!(
        durable.contains("Brand new goal"),
        "a new session must persist its own goal to the bundle; got: {durable}"
    );

    // 2. The stale journal from the older release is not carried over into the
    //    session's durable state.
    assert!(
        !durable.contains("Old user goal from yesterday"),
        "a new session must start from an empty journal, not from the stale \
         `.ui_transcript.json` on disk; got: {durable}"
    );

    // 3. And nothing rewrites that stale file: the committed bundle is the sole
    //    persistence owner, so the bytes the fixture left behind are still on disk.
    let still_on_disk = std::fs::read(&stale_journal).expect("stale legacy journal still there");
    assert_eq!(
        still_on_disk, stale_bytes,
        "the superseded `.ui_transcript.json` is swept or named, never written again"
    );
}

// Hard errors on the live executor: in-flight round work must be cancelled, never
// detached. Every parallel tool batch (`all_parallel && tool_calls.len() > 1`) is
// fanned out into `tokio::task::spawn_blocking` handles and joined one by one, and every
// *abort* exit of that join loop calls `crate::orchestrator::cancel_all()` first — the
// global cancellation token in-flight PTY command loops poll
// (`teardown()` -> `kill_and_reap()` -> `kill_process_group`) plus every registered
// worker token through `cancel_all_active_workers()`. A *hard error* raised inside the
// round (here: the renderer write failure raised by `renderer.flush()?` in
// `run_session_with_bounds`) takes that same route instead of propagating out of
// `run_session` and detaching the remaining handles. The test is hermetic: no `openpty`,
// no real specialist — in-flight work is modelled the way `OrchestratorManager::delegate`
// models it.

/// SSE body with TWO read-only tool calls -> forces the parallel fan-out branch.
fn two_parallel_tool_calls_sse() -> String {
    format!(
        "data: {}\n\ndata: [DONE]\n\n",
        serde_json::json!({
            "id": "chatcmpl-h2",
            "choices": [{
                "delta": {
                    "tool_calls": [
                        {
                            "index": 0,
                            "id": "call_a",
                            "type": "function",
                            "function": { "name": "read_file", "arguments": "{\"path\": \"Cargo.toml\"}" }
                        },
                        {
                            "index": 1,
                            "id": "call_b",
                            "type": "function",
                            "function": { "name": "read_file", "arguments": "{\"path\": \"AGENTS.md\"}" }
                        }
                    ]
                },
                "finish_reason": null
            }]
        })
    )
}

/// Scripted renderer that raises a hard write error at the exact instant the
/// parallel round has been fanned out but not yet joined.
struct RoundHardErrorRenderer {
    read_script: Vec<String>,
    read_cursor: usize,
    input_state: marmennill::ui::InputState,
    tool_call_events: usize,
    fired: bool,
    /// `is_globally_cancelled()` observed at the instant the hard error was raised.
    cancelled_when_raised: Option<bool>,
    /// Stands in for the round's in-flight delegated work: a live registry entry
    /// plus the cancellation token the worker itself would hold.
    inflight: Option<(
        marmennill::orchestrator::ActiveWorkerGuard,
        tokio_util::sync::CancellationToken,
    )>,
}

impl Renderer for RoundHardErrorRenderer {
    fn init(&mut self) -> anyhow::Result<()> {
        Ok(())
    }
    fn on_event(&mut self, event: &Event) {
        if matches!(event, Event::ToolCall(_)) {
            self.tool_call_events += 1;
        }
    }
    fn set_subagents(&mut self, _subagents: Vec<marmennill::ui::SubagentDetail>) {}
    fn flush(&mut self) -> anyhow::Result<()> {
        // The fan-out loop emits one `ToolCall` event per parallel call and then
        // flushes once every handle has been spawned (`run_session_with_bounds`).
        if self.tool_call_events >= 2 && !self.fired {
            self.fired = true;
            self.cancelled_when_raised = Some(marmennill::orchestrator::is_globally_cancelled());
            let token = marmennill::orchestrator::global_cancellation_token().child_token();
            let guard = marmennill::orchestrator::register_active_worker_with_token(
                Some("t-h2leak".to_string()),
                "coder".to_string(),
                "in-flight round work".to_string(),
                Some(token.clone()),
            );
            self.inflight = Some((guard, token));
            return Err(anyhow::anyhow!("simulated renderer write failure (EPIPE)"));
        }
        Ok(())
    }
    fn read_input(&mut self) -> Option<String> {
        let line = self.read_script.get(self.read_cursor).cloned();
        self.read_cursor += 1;
        line
    }
    fn input_state(&mut self) -> &mut marmennill::ui::InputState {
        &mut self.input_state
    }
    fn input_state_shared(&self) -> &marmennill::ui::InputState {
        &self.input_state
    }
    fn shutdown(&mut self) {}
}

#[tokio::test]
async fn test_ui_session_hard_error_mid_round_cancels_inflight_work() {
    let _lock = TEST_MUTEX.lock().await;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_string(two_parallel_tool_calls_sse()))
        .mount(&server)
        .await;

    let cfg = config_for_backend(&server.uri());

    let tmp = tempfile::tempdir().expect("tempdir");
    let plan = marmennill::manager::phase::Plan::at(tmp.path());
    let manager = Arc::new(marmennill::orchestrator::OrchestratorManager::new(
        marmennill::llm::ChatClient::new(server.uri(), "marmel-manager"),
        plan,
        Arc::new(marmennill::harness::HarnessStats::new()),
    ));

    let mut renderer = RoundHardErrorRenderer {
        read_script: vec!["goal: fan out two read calls".to_string()],
        read_cursor: 0,
        input_state: marmennill::ui::InputState::default(),
        tool_call_events: 0,
        fired: false,
        cancelled_when_raised: None,
        inflight: None,
    };

    let result = marmennill::ui::run_session(&cfg, &mut renderer, None, Some(manager)).await;

    // The hard error must still surface (we are not swallowing it).
    assert!(
        result.is_err(),
        "a renderer write failure inside the round must propagate as a hard error"
    );

    let (_, token) = renderer
        .inflight
        .as_ref()
        .expect("the round must have been fanned out before the hard error");

    assert_eq!(
        renderer.cancelled_when_raised,
        Some(false),
        "precondition: nothing was cancelled at the instant the round hit the hard error"
    );

    // The round's in-flight work must be cancelled, not detached.
    assert!(
        token.is_cancelled(),
        "H2 leak: the hard error returned out of run_session while the round still \
         had in-flight work registered in the worker registry; that work must be \
         cancelled (cancel_all -> cancel_all_active_workers), otherwise delegated \
         specialists keep writing files/running commands after the session aborted"
    );
    assert!(
        marmennill::orchestrator::is_globally_cancelled(),
        "H2 leak: the global cancellation token must be cancelled on the hard-error \
         path so in-flight PTY command loops tear down their process groups \
         (src/harness/pty.rs polls is_current_or_global_cancelled -> kill_process_group)"
    );
}

// Execution bounds: no failure budget and no wall-clock bound is tolerated.
//
// The live session loop is bounded by more than a turn counter (`MAX_TURNS`): a turn
// that hangs, or a task that fails the same way forever, must end the session and stop
// in-flight specialist work. These tests drive the *real* loop (no openpty, wiremock
// backend only) with small injected bounds to prove the wall-clock bound and the
// repeated-failure budget actually fire.

/// Renderer standing in for a session that has in-flight delegated work.
///
/// * `init()` registers a live worker plus the cancellation token that worker
///   would poll — the same shape `register_active_worker_with_token` gives a real
///   delegated specialist.
/// * `flush()` records the cancellation state at the first flush after the
///   bound has been rendered, i.e. the moment the loop tears the turn down.
struct BoundProbeRenderer {
    read_script: Vec<String>,
    read_cursor: usize,
    input_state: marmennill::ui::InputState,
    events: Vec<Event>,
    inflight: Option<(
        marmennill::orchestrator::ActiveWorkerGuard,
        tokio_util::sync::CancellationToken,
    )>,
    /// `(globally_cancelled, worker_token_cancelled)` at the bound flush.
    observed: Option<(bool, bool)>,
}

impl BoundProbeRenderer {
    fn new(read_script: Vec<String>) -> Self {
        Self {
            read_script,
            read_cursor: 0,
            input_state: marmennill::ui::InputState::default(),
            events: Vec::new(),
            inflight: None,
            observed: None,
        }
    }
}

impl Renderer for BoundProbeRenderer {
    fn init(&mut self) -> anyhow::Result<()> {
        let token = marmennill::orchestrator::global_cancellation_token().child_token();
        let guard = marmennill::orchestrator::register_active_worker_with_token(
            Some("t-h5bound".to_string()),
            "coder".to_string(),
            "in-flight specialist work".to_string(),
            Some(token.clone()),
        );
        self.inflight = Some((guard, token));
        Ok(())
    }
    fn on_event(&mut self, event: &Event) {
        self.events.push(event.clone());
    }
    fn set_subagents(&mut self, _subagents: Vec<marmennill::ui::SubagentDetail>) {}
    fn flush(&mut self) -> anyhow::Result<()> {
        let bound_reported = self.events.iter().any(
            |e| matches!(e, Event::Message(text) if text.contains("in-flight work cancelled")),
        );
        if bound_reported && self.observed.is_none() {
            let worker_cancelled = self
                .inflight
                .as_ref()
                .map(|(_, token)| token.is_cancelled())
                .unwrap_or(false);
            self.observed = Some((
                marmennill::orchestrator::is_globally_cancelled(),
                worker_cancelled,
            ));
        }
        Ok(())
    }
    fn read_input(&mut self) -> Option<String> {
        let line = self.read_script.get(self.read_cursor).cloned();
        self.read_cursor += 1;
        line
    }
    fn input_state(&mut self) -> &mut marmennill::ui::InputState {
        &mut self.input_state
    }
    fn input_state_shared(&self) -> &marmennill::ui::InputState {
        &self.input_state
    }
    fn request_user_exit(&mut self) {
        self.input_state.user_exit = true;
        self.input_state.aborted = true;
    }
    fn shutdown(&mut self) {}
}

/// A turn that blows its wall-clock bound is terminated with a user-visible reason
/// **and** its in-flight work is cancelled.
#[tokio::test]
async fn test_ui_session_wall_clock_bound_terminates_runaway_turn() {
    let _lock = TEST_MUTEX.lock().await;
    use std::time::{Duration, Instant};
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    let server = MockServer::start().await;
    // A backend that answers, but only after the injected hard cap has expired.
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_string(completion_sse("still thinking, and thinking, and ..."))
                .set_delay(Duration::from_millis(1_500)),
        )
        .mount(&server)
        .await;

    let cfg = config_for_backend(&server.uri());

    let tmp = tempfile::tempdir().expect("tempdir");
    let plan = marmennill::manager::phase::Plan::at(tmp.path());
    let manager = Arc::new(marmennill::orchestrator::OrchestratorManager::new(
        marmennill::llm::ChatClient::new(server.uri(), "marmel-manager"),
        plan,
        Arc::new(marmennill::harness::HarnessStats::new()),
    ));

    let mut renderer = BoundProbeRenderer::new(vec!["goal: keep going forever".to_string()]);

    // Idle bound deliberately far above the hard cap, so the *absolute* per-turn
    // bound is what fires.
    let bounds = marmennill::ui::session::SessionBounds {
        turn_idle: Duration::from_secs(30),
        turn_hard_cap: Duration::from_millis(300),
        failure_threshold: 2,
    };

    let started = Instant::now();
    let result = marmennill::ui::session::run_session_with_bounds(
        &cfg,
        &mut renderer,
        None,
        Some(manager),
        bounds,
    )
    .await;
    let took = started.elapsed();

    assert!(
        result.is_ok(),
        "a wall-clock bound is an orderly stop, not a hard error: {result:?}"
    );

    // (1) The reason must be user-visible, and must say it was a bound that also
    //     cancelled in-flight work — not a silent break out of the loop.
    let bound_lines: Vec<String> = renderer
        .events
        .iter()
        .filter_map(|e| match e {
            Event::Message(text)
                if text.contains("wall-clock bound") || text.contains("turn watchdog") =>
            {
                Some(text.clone())
            }
            _ => None,
        })
        .collect();
    assert!(
        !bound_lines.is_empty(),
        "the turn bound must be reported to the user; events: {:?}",
        renderer.events.len()
    );
    assert!(
        bound_lines
            .iter()
            .any(|text| text.contains("in-flight work cancelled")),
        "the reported reason must state that in-flight work was cancelled: {bound_lines:?}"
    );

    // (2) In-flight work must actually have been cancelled at that instant.
    let (global_cancelled, worker_cancelled) = renderer
        .observed
        .expect("the bound must be reported to the user before the session ends");
    assert!(
        worker_cancelled,
        "H5 leak: the bounded turn ended while a registered specialist worker was \
         still active and uncancelled"
    );
    assert!(
        global_cancelled,
        "H5 leak: the global cancellation token must be cancelled so PTY command \
         loops tear down their process groups"
    );
    let (_, token) = renderer
        .inflight
        .as_ref()
        .expect("the probe worker must have been registered");
    assert!(
        token.is_cancelled(),
        "the worker token must stay cancelled after the session ends"
    );

    // (3) It was the bound that ended the turn, not the backend answering.
    assert!(
        took < Duration::from_millis(1_400),
        "the per-turn hard cap must cut the turn off before the 1.5 s backend \
         response arrives (session took {took:?})"
    );
}

/// Renderer for the repeated-failure budget: it records what the loop reported
/// and asks for an orderly exit once the loop refuses to retry.
struct FailureBudgetRenderer {
    read_script: Vec<String>,
    read_cursor: usize,
    input_state: marmennill::ui::InputState,
    events: Vec<Event>,
}

impl FailureBudgetRenderer {
    fn new(read_script: Vec<String>) -> Self {
        Self {
            read_script,
            read_cursor: 0,
            input_state: marmennill::ui::InputState::default(),
            events: Vec::new(),
        }
    }
    fn tool_results(&self) -> Vec<String> {
        self.events
            .iter()
            .filter_map(|e| match e {
                Event::ToolResult(text) => Some(text.clone()),
                _ => None,
            })
            .collect()
    }
    fn statuses(&self) -> Vec<String> {
        self.events
            .iter()
            .filter_map(|e| match e {
                Event::Status(text) => Some(text.clone()),
                _ => None,
            })
            .collect()
    }
}

impl Renderer for FailureBudgetRenderer {
    fn init(&mut self) -> anyhow::Result<()> {
        Ok(())
    }
    fn on_event(&mut self, event: &Event) {
        if let Event::ToolResult(text) = event
            && text.contains("failure budget exhausted")
        {
            // The escalation worked: stop the session instead of watching the
            // model retry the same failing call for `MAX_TURNS` turns.
            self.request_user_exit();
        }
        self.events.push(event.clone());
    }
    fn set_subagents(&mut self, _subagents: Vec<marmennill::ui::SubagentDetail>) {}
    fn flush(&mut self) -> anyhow::Result<()> {
        Ok(())
    }
    fn read_input(&mut self) -> Option<String> {
        let line = self.read_script.get(self.read_cursor).cloned();
        self.read_cursor += 1;
        line
    }
    fn input_state(&mut self) -> &mut marmennill::ui::InputState {
        &mut self.input_state
    }
    fn input_state_shared(&self) -> &marmennill::ui::InputState {
        &self.input_state
    }
    fn request_user_exit(&mut self) {
        self.input_state.user_exit = true;
        self.input_state.aborted = true;
    }
    fn shutdown(&mut self) {}
}

/// The same failing task/tool call must escalate after a small threshold instead of
/// being retried blindly for the whole session.
#[tokio::test]
async fn test_ui_session_repeated_failure_escalates_instead_of_retrying_forever() {
    let _lock = TEST_MUTEX.lock().await;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    // Every backend turn returns the *identical* failing call: a read of a file
    // that does not exist. Stable arguments => stable failure identity.
    let failing_args = "{\"path\": \"definitely-missing-9f3a.txt\"}";
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_string(tool_call_sse(
            "call_fail",
            marmennill::tool_names::TOOL_READ_FILE,
            failing_args,
        )))
        .mount(&server)
        .await;

    let cfg = config_for_backend(&server.uri());

    let tmp = tempfile::tempdir().expect("tempdir");
    let plan = marmennill::manager::phase::Plan::at(tmp.path());
    let manager = Arc::new(marmennill::orchestrator::OrchestratorManager::new(
        marmennill::llm::ChatClient::new(server.uri(), "marmel-manager"),
        plan,
        Arc::new(marmennill::harness::HarnessStats::new()),
    ));

    let mut renderer = FailureBudgetRenderer::new(vec!["goal: read the missing file".to_string()]);

    let bounds = marmennill::ui::session::SessionBounds {
        turn_idle: std::time::Duration::from_secs(30),
        turn_hard_cap: std::time::Duration::from_secs(300),
        failure_threshold: 2,
    };

    let result = marmennill::ui::session::run_session_with_bounds(
        &cfg,
        &mut renderer,
        None,
        Some(manager),
        bounds,
    )
    .await;
    assert!(result.is_ok(), "session should stop orderly: {result:?}");

    let results = renderer.tool_results();
    let real_failures: Vec<&String> = results
        .iter()
        .filter(|text| !text.contains("failure budget exhausted"))
        .collect();
    let refusals: Vec<&String> = results
        .iter()
        .filter(|text| text.contains("failure budget exhausted"))
        .collect();

    // (1) The failing call is dispatched exactly `threshold` times, never more.
    assert_eq!(
        real_failures.len(),
        2,
        "the same failing call must be attempted exactly `failure_threshold` times; \
         tool results: {results:?}"
    );

    // (2) After the threshold the loop refuses to re-dispatch it and says why.
    assert!(
        !refusals.is_empty(),
        "the failure budget must refuse a third unchanged attempt; got: {results:?}"
    );

    // (3) The escalation is surfaced to the user, not just counted internally.
    let statuses = renderer.statuses();
    let escalations: Vec<&String> = statuses
        .iter()
        .filter(|text| text.contains("repeated failure"))
        .collect();
    assert!(
        !escalations.is_empty(),
        "repeated failures must be escalated visibly; statuses: {statuses:?}"
    );

    // (4) No runaway retry loop: the session stopped after a handful of turns
    //     instead of grinding through `MAX_TURNS` (100).
    let backend_calls = server
        .received_requests()
        .await
        .expect("wiremock request log")
        .len();
    assert!(
        backend_calls <= 4,
        "the session must stop once the failure budget is spent, not keep asking \
         the backend for another attempt (backend calls: {backend_calls})"
    );
}

/// The *stalled* half of the wall-clock bound.
///
/// A tool call that produces no observable progress must not be able to hold the
/// turn open indefinitely: the watchdog tears the turn down, cancels everything
/// in flight (the running tool polls the same global token), and says so.
#[tokio::test]
async fn test_ui_session_stalled_turn_watchdog_cancels_inflight_tool_call() {
    let _lock = TEST_MUTEX.lock().await;
    use std::time::{Duration, Instant};
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    // A 60 s sleep is far longer than the injected idle bound and produces no
    // progress events, which is exactly the stalled-turn shape.
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_string(tool_call_sse(
            "call_sleep",
            marmennill::tool_names::TOOL_SLEEP,
            "{\"seconds\": 60}",
        )))
        .mount(&server)
        .await;

    let cfg = config_for_backend(&server.uri());

    let tmp = tempfile::tempdir().expect("tempdir");
    let plan = marmennill::manager::phase::Plan::at(tmp.path());
    let manager = Arc::new(marmennill::orchestrator::OrchestratorManager::new(
        marmennill::llm::ChatClient::new(server.uri(), "marmel-manager"),
        plan,
        Arc::new(marmennill::harness::HarnessStats::new()),
    ));

    let mut renderer = BoundProbeRenderer::new(vec!["goal: wait around for an hour".to_string()]);

    // Idle bound far *below* the hard cap, so the stalled watchdog is what fires.
    let bounds = marmennill::ui::session::SessionBounds {
        turn_idle: Duration::from_millis(400),
        turn_hard_cap: Duration::from_secs(600),
        failure_threshold: 2,
    };

    let started = Instant::now();
    let result = marmennill::ui::session::run_session_with_bounds(
        &cfg,
        &mut renderer,
        None,
        Some(manager),
        bounds,
    )
    .await;
    let took = started.elapsed();

    assert!(
        result.is_ok(),
        "an orderly bound stop must not be a hard error: {result:?}"
    );

    let watchdog_lines: Vec<String> = renderer
        .events
        .iter()
        .filter_map(|e| match e {
            Event::Message(text) if text.contains("turn watchdog") => Some(text.clone()),
            _ => None,
        })
        .collect();
    assert!(
        !watchdog_lines.is_empty(),
        "a turn with no observable progress must be stopped by the watchdog and \
         reported; events: {:?}",
        renderer.events.len()
    );
    assert!(
        watchdog_lines
            .iter()
            .any(|text| text.contains("in-flight work cancelled")),
        "the stalled reason must state that in-flight work was cancelled: {watchdog_lines:?}"
    );

    let (global_cancelled, worker_cancelled) = renderer
        .observed
        .expect("the stalled bound must be reported before the session ends");
    assert!(
        global_cancelled,
        "the stalled watchdog must cancel the global token so in-flight tools and \
         PTY process groups tear down"
    );
    assert!(
        worker_cancelled,
        "the stalled watchdog must cancel registered in-flight workers"
    );

    // The 60 s call was cancelled instead of being waited on.
    assert!(
        took < Duration::from_secs(10),
        "a 60 s in-flight call must be cancelled by the 400 ms idle bound, not \
         waited out (session took {took:?})"
    );
}

// A fail-closed plan verdict must reach the *user*, not only the prompt.

/// Guard for the UNKNOWN-plan surfacing path wired into `run_session_with_bounds`.
/// Setup: a temp workspace root (`harness::with_workspace_root`) whose `.marmel/` plan
/// **exists but holds no parseable `- [ ] [t-xxx]` task line**; its body carries a
/// `SENTINEL` proving that body never reached the system prompt as an active plan. A
/// parse failure stands in for a permission failure (`chmod` is not reproducible for
/// every CI user; both produce the same `PlanGate::Unknown` warning). Required: the
/// `Event::Status` carrying the plan-state warning is the FIRST status surfaced, before
/// the first assistant turn, and every backend prompt declares the plan UNKNOWN.
#[tokio::test]
async fn test_ui_session_unknown_plan_state_surfaces_status() {
    let _lock = TEST_MUTEX.lock().await;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    let tmp = tempfile::tempdir().expect("tempdir");
    let marmel_dir = tmp.path().join(".marmel");
    std::fs::create_dir_all(&marmel_dir).expect("create temp .marmel dir");
    // Non-empty plan text with zero task lines => the plan cannot be parsed.
    std::fs::write(
        marmel_dir.join("execution_plan.md"),
        "# Execution Plan\n\nAll work finished, nothing pending.\nSENTINEL-UNPARSEABLE-PLAN-BODY\n",
    )
    .expect("write unparseable plan");

    // Capture the request bodies: the system prompt is what the backend saw.
    let bodies: Arc<std::sync::Mutex<Vec<String>>> = Arc::new(std::sync::Mutex::new(Vec::new()));

    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with({
            let bodies = Arc::clone(&bodies);
            move |req: &wiremock::Request| {
                bodies
                    .lock()
                    .expect("bodies lock")
                    .push(String::from_utf8_lossy(&req.body).to_string());
                ResponseTemplate::new(200).set_body_string(completion_sse("noted"))
            }
        })
        .mount(&server)
        .await;

    let cfg = config_for_backend(&server.uri());
    let plan = marmennill::manager::phase::Plan::at(&marmel_dir);
    let manager = Arc::new(marmennill::orchestrator::OrchestratorManager::new(
        marmennill::llm::ChatClient::new(&cfg.backend_url, "test-model"),
        plan.clone(),
        Arc::new(marmennill::harness::HarnessStats::new()),
    ));

    let mut renderer = ScriptedRenderer::new(vec!["goal".to_string(), "/abort".to_string()]);

    // Scope the workspace root so nothing in the session can resolve the
    // repository's real `.marmel/` even by accident.
    marmennill::harness::with_workspace_root(tmp.path(), async {
        marmennill::ui::run_session(&cfg, &mut renderer, None, Some(manager)).await
    })
    .await
    .expect("run_session should complete");

    // (1) A renderer `Status` event carries the plan-state warning, and it is emitted
    //     at **session start** — before any assistant output. The end-of-turn plan
    //     check surfaces the same text; this ordering pins the prompt-load surfacing at
    //     the top of `run_session_with_bounds`.
    let status_events: Vec<String> = renderer
        .events
        .iter()
        .filter_map(|event| match event {
            marmennill::ui::Event::Status(text) => Some(text.clone()),
            _ => None,
        })
        .collect();
    let warning_pos = renderer
        .events
        .iter()
        .position(|event| {
            matches!(
                event,
                marmennill::ui::Event::Status(text) if text.contains("plan state is UNKNOWN")
            )
        })
        .unwrap_or_else(|| {
            panic!(
                "an unparseable plan must be surfaced as a renderer Status event; \
                 Status events seen: {status_events:?}"
            )
        });
    let warning = &status_events[status_events
        .iter()
        .position(|text| text.contains("plan state is UNKNOWN"))
        .expect("the plan warning counted above")];
    assert!(
        warning.contains("could not be parsed")
            && warning.contains(marmennill::manager::phase::PLAN_FILE),
        "the Status event must name the failing plan file and why it is unknown, got: {warning}"
    );
    if let Some(first_output_pos) = renderer.events.iter().position(|event| {
        matches!(
            event,
            marmennill::ui::Event::Message(_) | marmennill::ui::Event::Done
        )
    }) {
        assert!(
            warning_pos < first_output_pos,
            "the plan-state warning must be surfaced at session start, before the first \
             assistant output — not only by the end-of-turn plan gate (warning at event \
             index {warning_pos}, first assistant output at index {first_output_pos})"
        );
    }

    // (2) The warning is a **session-start** surfacing: it is the FIRST `Status` line
    //     the session hands the renderer, and the durable trace of this session is its
    //     committed bundle and nothing else.
    let first_status = status_events
        .first()
        .unwrap_or_else(|| panic!("the session must surface at least one Status line"));
    assert!(
        first_status.contains("plan state is UNKNOWN"),
        "the plan-state warning must be the first Status line of the session — it is \
         surfaced when the prompt loads, not only by the end-of-turn plan gate; \
         Status lines in order: {status_events:?}"
    );
    let bundle = plan.session_bundle_path();
    assert!(
        bundle_members(&bundle).contains(&marmennill::session::MANAGER_FILE.to_string()),
        "the session's durable state is its committed bundle (manifest + members)"
    );
    assert!(
        !legacy_ui_journal(&plan).exists(),
        "the superseded `.ui_transcript.json` must not be written again"
    );

    // (3) Every prompt sent to the backend is fail-closed about the plan.
    let bodies = bodies.lock().expect("bodies lock");
    assert!(
        !bodies.is_empty(),
        "the session must have issued at least one chat completion request"
    );
    assert!(
        bodies
            .iter()
            .any(|body| body.contains("Execution Plan State: UNKNOWN")),
        "the system prompt must state the plan state is UNKNOWN instead of leaving \
         the plan out (which reads as 'no work pending / all complete')"
    );
    for body in bodies.iter() {
        assert!(
            !body.contains("SENTINEL-UNPARSEABLE-PLAN-BODY"),
            "an unparseable plan body must never be replayed to the model as an active plan"
        );
        assert!(
            !body.contains("## Active Execution Plan"),
            "the prompt must not present an unparseable plan as an active execution plan"
        );
    }
}

// The assistant `tool_calls` <-> `role:"tool"` pairing invariant must hold on the
// **live** abort/bound path, not only inside `compact()` — which runs only above 90%
// utilization and sits *after* the `bound_stop_reason` / `user_exit_requested` breaks
// that end a turn. A round cut off in the middle would otherwise leave the transcript
// holding the assistant with **all** its `tool_calls` and no `role:"tool"` result for the
// skipped tail, and that transcript is exactly what the next turn re-sends (built from
// `ctx.messages()`) — a provider 400. These tests drive the *real* session loop:
// pty-free, the repository's real `.marmel/` unreachable.

/// SSE body whose assistant turn carries **three** tool calls: a long `sleep`
/// followed by two reads. The mixed names force the *sequential* dispatch branch
/// of the round, and the slow first call is what lets an execution bound or a
/// user exit cut the tail of the round off after the assistant carrying all three
/// calls was already appended to the transcript.
fn three_tool_calls_sse(sleep_secs: u64) -> String {
    format!(
        "data: {}\n\ndata: [DONE]\n\n",
        serde_json::json!({
            "id": "chatcmpl-t063",
            "choices": [{
                "delta": {
                    "tool_calls": [
                        {
                            "index": 0,
                            "id": "call_slow",
                            "type": "function",
                            "function": {
                                "name": marmennill::tool_names::TOOL_SLEEP,
                                "arguments": format!("{{\"seconds\": {sleep_secs}}}")
                            }
                        },
                        {
                            "index": 1,
                            "id": "call_b",
                            "type": "function",
                            "function": {
                                "name": marmennill::tool_names::TOOL_READ_FILE,
                                "arguments": "{\"path\": \"notes.txt\"}"
                            }
                        },
                        {
                            "index": 2,
                            "id": "call_c",
                            "type": "function",
                            "function": {
                                "name": marmennill::tool_names::TOOL_READ_FILE,
                                "arguments": "{\"path\": \"AGENTS.md\"}"
                            }
                        }
                    ]
                },
                "finish_reason": null
            }]
        })
    )
}

/// The `id` of every `tool_calls` entry in a message array (a captured chat
/// request's `messages`, or a saved transcript file — both serialize with a
/// `role` tag).
fn tool_call_ids(messages: &serde_json::Value) -> Vec<String> {
    messages
        .as_array()
        .cloned()
        .unwrap_or_default()
        .iter()
        .filter_map(|m| m.get("tool_calls").and_then(|c| c.as_array()).cloned())
        .flatten()
        .filter_map(|c| c.get("id").and_then(|i| i.as_str()).map(str::to_string))
        .collect()
}

/// The `tool_call_id` of every `role:"tool"` message in a message array.
fn tool_result_ids(messages: &serde_json::Value) -> Vec<String> {
    messages
        .as_array()
        .cloned()
        .unwrap_or_default()
        .iter()
        .filter(|m| m.get("role").and_then(|r| r.as_str()) == Some("tool"))
        .filter_map(|m| {
            m.get("tool_call_id")
                .and_then(|i| i.as_str())
                .map(str::to_string)
        })
        .collect()
}

/// Every violation of the pairing invariant in a message array: a `tool_calls` entry
/// with **no** result, one with duplicate results, or a result whose id belongs to
/// no surviving `tool_calls` entry. Empty means the array is a valid
/// OpenAI-compatible chat sequence.
fn pairing_defects(messages: &serde_json::Value) -> Vec<String> {
    let calls = tool_call_ids(messages);
    let results = tool_result_ids(messages);
    let mut defects = Vec::new();
    for id in calls.iter() {
        let n = results.iter().filter(|r| *r == id).count();
        if n == 0 {
            defects.push(format!("tool_call {id} has no tool result"));
        } else if n > 1 {
            defects.push(format!("tool_call {id} has {n} tool results"));
        }
    }
    for id in results.iter() {
        if !calls.contains(id) {
            defects.push(format!("tool result {id} has no parent tool_call"));
        }
    }
    defects
}

/// The content of the `role:"tool"` message answering `id` in a message array.
fn tool_result_content(messages: &serde_json::Value, id: &str) -> Option<String> {
    messages
        .as_array()
        .cloned()
        .unwrap_or_default()
        .iter()
        .find(|m| {
            m.get("role").and_then(|r| r.as_str()) == Some("tool")
                && m.get("tool_call_id").and_then(|i| i.as_str()) == Some(id)
        })
        .and_then(|m| m.get("content").and_then(|c| c.as_str()))
        .map(str::to_string)
}

/// When the wall-clock bound cuts a round off, the calls in the skipped tail still
/// need a result — the **next** request the session builds must be a valid chat
/// sequence, not an assistant `tool_calls` list with holes in it.
#[tokio::test]
async fn test_ui_session_bound_mid_round_repairs_pairing_for_next_request() {
    let _lock = TEST_MUTEX.lock().await;
    use std::time::Duration;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    let server = MockServer::start().await;
    let requests: Arc<std::sync::Mutex<Vec<serde_json::Value>>> =
        Arc::new(std::sync::Mutex::new(Vec::new()));
    let first_turn = Arc::new(AtomicUsize::new(0));

    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with({
            let requests = Arc::clone(&requests);
            let first_turn = Arc::clone(&first_turn);
            move |req: &wiremock::Request| {
                requests
                    .lock()
                    .expect("request capture lock")
                    .push(serde_json::from_slice(&req.body).expect("chat request body is JSON"));
                let body = if first_turn.fetch_add(1, Ordering::SeqCst) == 0 {
                    three_tool_calls_sse(30)
                } else {
                    completion_sse("Reporting the blocker instead of repeating the call.")
                };
                ResponseTemplate::new(200).set_body_string(body)
            }
        })
        .mount(&server)
        .await;

    let cfg = config_for_backend(&server.uri());

    let tmp = tempfile::tempdir().expect("tempdir");
    std::fs::write(tmp.path().join("notes.txt"), "note\n").expect("write notes.txt");
    let plan = marmennill::manager::phase::Plan::at(tmp.path());
    let manager = Arc::new(marmennill::orchestrator::OrchestratorManager::new(
        marmennill::llm::ChatClient::new(server.uri(), "marmel-manager"),
        plan,
        Arc::new(marmennill::harness::HarnessStats::new()),
    ));

    // read #1 is the goal; read #2 is the line the user types after the bound
    // ended turn 1 — it is what makes a **second** request leave the session with
    // the torn-off transcript attached.
    let mut renderer = ScriptedRenderer::new(vec![
        "goal: run the slow call, then read the files".to_string(),
        "keep going, then report".to_string(),
        "/abort".to_string(),
    ]);

    // Idle bound far below the 30 s call, hard cap far above it: the *stalled*
    // half of the bound is what tears the round down.
    let bounds = marmennill::ui::session::SessionBounds {
        turn_idle: Duration::from_millis(300),
        turn_hard_cap: Duration::from_secs(120),
        failure_threshold: 5,
    };

    marmennill::harness::with_workspace_root(tmp.path(), async {
        marmennill::ui::session::run_session_with_bounds(
            &cfg,
            &mut renderer,
            None,
            Some(manager),
            bounds,
        )
        .await
    })
    .await
    .expect("an execution bound is an orderly stop, not a hard error");

    // (1) The bound fired mid-round, and turn 2 really did put the torn transcript
    //     back on the wire.
    let captured = requests.lock().expect("request capture lock").clone();
    assert!(
        captured.len() >= 2,
        "a bound must end the turn, not the session: the loop has to build a second \
         request out of the transcript the round left behind (requests seen: {})",
        captured.len()
    );
    let second = captured[1]
        .get("messages")
        .cloned()
        .unwrap_or_else(|| serde_json::Value::Array(Vec::new()));
    assert_eq!(
        tool_call_ids(&second),
        vec![
            "call_slow".to_string(),
            "call_b".to_string(),
            "call_c".to_string()
        ],
        "precondition: the assistant carrying all three tool calls of the aborted \
         round must be part of the next request"
    );

    // (2) The invariant: every one of those three calls is answered — an unanswered
    //     `call_b`/`call_c` is precisely what the provider rejects.
    let defects = pairing_defects(&second);
    assert!(
        defects.is_empty(),
        "every tool_call_id of the aborted round must have exactly one tool result \
         in the next request; defects: {defects:?}; tool results present: \
         {:?}; full request: {:#}",
        tool_result_ids(&second),
        captured[1]
    );

    // (3) The calls that were never dispatched get the engine's placeholder, the
    //     joined one keeps its real (bound) error.
    assert_eq!(
        tool_result_content(&second, "call_b").as_deref(),
        Some(marmennill::manager::context::ABORTED_TOOL_RESULT),
        "a tool call that was skipped by the bound must be answered with the \
         `{}` placeholder",
        marmennill::manager::context::ABORTED_TOOL_RESULT
    );
    assert_eq!(
        tool_result_content(&second, "call_c").as_deref(),
        Some(marmennill::manager::context::ABORTED_TOOL_RESULT),
        "a tool call that was skipped by the bound must be answered with the \
         `{}` placeholder",
        marmennill::manager::context::ABORTED_TOOL_RESULT
    );
    assert!(
        tool_result_content(&second, "call_slow")
            .map(|c| c.contains("turn watchdog"))
            .unwrap_or(false),
        "the call that was actually torn down must keep its bound error as its result"
    );

    // (4) The repair is not confined to the in-memory copy that built the request:
    //     the manager section the session **captured** at the round boundary is what
    //     a rehydration would install.
    let captured = marmennill::session::manager_capture::last_capture()
        .expect("the session must capture its manager section at the round boundary");
    let persisted = serde_json::to_value(&captured.messages).expect("captured records serialize");
    let persisted_defects = pairing_defects(&persisted);
    assert!(
        persisted_defects.is_empty(),
        "the manager section captured after an aborted round must itself satisfy the \
         pairing invariant; defects: {persisted_defects:?}"
    );
    assert!(
        !tmp.path()
            .join(".marmel")
            .join(".session_transcript.json")
            .exists(),
        "the superseded manager journal must no longer be written (A §1 D2)"
    );

    // (5) The repair is not silent: it goes through the session's status channel.
    let statuses: Vec<String> = renderer
        .events
        .iter()
        .filter_map(|e| match e {
            Event::Status(text) => Some(text.clone()),
            _ => None,
        })
        .collect();
    assert!(
        statuses.iter().any(|s| s.contains("pairing repaired")),
        "a repaired tool-call pairing must be surfaced on the status line; \
         statuses: {statuses:?}"
    );
}

/// Renderer that exits the session **inside the round**: it requests the user
/// exit the instant the first `ToolCall` event is rendered, i.e. while that call
/// is still in flight. That is the deterministic shape of "the user typed
/// `/abort` mid-round" — the still-undispatched tail of the round is skipped by
/// the `renderer.aborted() || renderer.user_exit_requested()` break, and the
/// in-flight call is torn down through `cancel_all()`.
struct ExitOnFirstToolCallRenderer {
    read_script: Vec<String>,
    read_cursor: usize,
    input_state: marmennill::ui::InputState,
    events: Vec<Event>,
    exit_fired: bool,
}

impl ExitOnFirstToolCallRenderer {
    fn new(read_script: Vec<String>) -> Self {
        Self {
            read_script,
            read_cursor: 0,
            input_state: marmennill::ui::InputState::default(),
            events: Vec::new(),
            exit_fired: false,
        }
    }
}

impl Renderer for ExitOnFirstToolCallRenderer {
    fn init(&mut self) -> anyhow::Result<()> {
        Ok(())
    }
    fn on_event(&mut self, event: &Event) {
        self.events.push(event.clone());
        if !self.exit_fired && matches!(event, Event::ToolCall(_)) {
            self.exit_fired = true;
            self.request_user_exit();
        }
    }
    fn set_subagents(&mut self, _subagents: Vec<marmennill::ui::SubagentDetail>) {}
    fn flush(&mut self) -> anyhow::Result<()> {
        Ok(())
    }
    fn read_input(&mut self) -> Option<String> {
        let line = self.read_script.get(self.read_cursor).cloned();
        self.read_cursor += 1;
        line
    }
    fn input_state(&mut self) -> &mut marmennill::ui::InputState {
        &mut self.input_state
    }
    fn input_state_shared(&self) -> &marmennill::ui::InputState {
        &self.input_state
    }
    fn shutdown(&mut self) {}
}

/// A **user exit** in the middle of a round ends the session, so there is no next
/// request to inspect — but the transcript the session leaves behind (and would
/// rehydrate) must still satisfy the pairing invariant, with a placeholder for every
/// call that was never dispatched.
#[tokio::test]
async fn test_ui_session_user_exit_mid_round_persists_paired_transcript() {
    let _lock = TEST_MUTEX.lock().await;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    let server = MockServer::start().await;
    let requests: Arc<std::sync::Mutex<Vec<serde_json::Value>>> =
        Arc::new(std::sync::Mutex::new(Vec::new()));
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with({
            let requests = Arc::clone(&requests);
            move |req: &wiremock::Request| {
                requests
                    .lock()
                    .expect("request capture lock")
                    .push(serde_json::from_slice(&req.body).expect("chat request body is JSON"));
                ResponseTemplate::new(200).set_body_string(three_tool_calls_sse(5))
            }
        })
        .mount(&server)
        .await;

    let cfg = config_for_backend(&server.uri());

    let tmp = tempfile::tempdir().expect("tempdir");
    std::fs::write(tmp.path().join("notes.txt"), "note\n").expect("write notes.txt");
    let plan = marmennill::manager::phase::Plan::at(tmp.path());
    let manager = Arc::new(marmennill::orchestrator::OrchestratorManager::new(
        marmennill::llm::ChatClient::new(server.uri(), "marmel-manager"),
        plan,
        Arc::new(marmennill::harness::HarnessStats::new()),
    ));

    // The exit is raised by the renderer itself, at the instant the first call of
    // the round is announced — mid-round, with two calls of the round never
    // dispatched.
    let mut renderer = ExitOnFirstToolCallRenderer::new(vec![
        "goal: run the slow call, then read the files".to_string(),
    ]);

    marmennill::harness::with_workspace_root(tmp.path(), async {
        marmennill::ui::run_session(&cfg, &mut renderer, None, Some(manager)).await
    })
    .await
    .expect("a user exit is an orderly stop, not a hard error");

    let captured = requests.lock().expect("request capture lock").clone();
    assert_eq!(
        captured.len(),
        1,
        "precondition: the user exit must have ended the session inside the first \
         round (requests seen: {})",
        captured.len()
    );

    // What an exited round must leave behind is the pairing witness the session
    // captured in memory at the boundary — exactly what a rehydration would install.
    let captured = marmennill::session::manager_capture::last_capture()
        .expect("the session must capture its manager section on the user-exit boundary");
    let on_disk = serde_json::to_value(&captured.messages).expect("captured records serialize");
    assert!(
        !tmp.path()
            .join(".marmel")
            .join(".session_transcript.json")
            .exists(),
        "the duplicate manager journal must no longer be written (A §1 D2)"
    );

    assert_eq!(
        tool_call_ids(&on_disk),
        vec![
            "call_slow".to_string(),
            "call_b".to_string(),
            "call_c".to_string()
        ],
        "precondition: the transcript must still carry the assistant with all three \
         tool calls of the exited round"
    );
    let defects = pairing_defects(&on_disk);
    assert!(
        defects.is_empty(),
        "an exited round must not leave dangling tool_calls in the transcript; \
         defects: {defects:?}; results: {:?}",
        tool_result_ids(&on_disk)
    );
    let placeholders = ["call_b", "call_c"]
        .iter()
        .filter(|id| {
            tool_result_content(&on_disk, id).as_deref()
                == Some(marmennill::manager::context::ABORTED_TOOL_RESULT)
        })
        .count();
    assert_eq!(
        placeholders,
        2,
        "both never-dispatched calls must be answered with the `{}` placeholder",
        marmennill::manager::context::ABORTED_TOOL_RESULT
    );

    let statuses: Vec<String> = renderer
        .events
        .iter()
        .filter_map(|e| match e {
            Event::Status(text) => Some(text.clone()),
            _ => None,
        })
        .collect();
    assert!(
        statuses.iter().any(|s| s.contains("pairing repaired")),
        "a repaired tool-call pairing must be surfaced on the status line even when \
         the session is exiting; statuses: {statuses:?}"
    );
}

/// `CompactionOutcome` must not be discarded on the live path. When the 70% target is
/// unreachable (the pinned prefix alone is over budget) the session has to say so
/// through its status channel instead of reporting "context compacted".
#[tokio::test]
async fn test_ui_session_surfaces_unreachable_compaction() {
    let _lock = TEST_MUTEX.lock().await;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_string(completion_sse("all good")))
        .mount(&server)
        .await;

    let mut cfg = config_for_backend(&server.uri());
    // A budget far below the size of the pinned system prompt: the target is
    // unreachable by construction, so `compact()` returns
    // `CompactionOutcome::TargetUnreachable` on every pass.
    cfg.max_context_tokens = 64;

    let tmp = tempfile::tempdir().expect("tempdir");
    let plan = marmennill::manager::phase::Plan::at(tmp.path());
    let manager = Arc::new(marmennill::orchestrator::OrchestratorManager::new(
        marmennill::llm::ChatClient::new(server.uri(), "marmel-manager"),
        plan.clone(),
        Arc::new(marmennill::harness::HarnessStats::new()),
    ));

    let mut renderer = ScriptedRenderer::new(vec![
        "goal: tiny budget session".to_string(),
        "/abort".to_string(),
    ]);

    marmennill::harness::with_workspace_root(tmp.path(), async {
        marmennill::ui::run_session(&cfg, &mut renderer, None, Some(manager)).await
    })
    .await
    .expect("run_session should complete");

    let statuses: Vec<String> = renderer
        .events
        .iter()
        .filter_map(|e| match e {
            Event::Status(text) => Some(text.clone()),
            _ => None,
        })
        .collect();
    let failures: Vec<&String> = statuses
        .iter()
        .filter(|s| s.contains("compaction") && s.contains("could not reach its target"))
        .collect();
    assert!(
        !failures.is_empty(),
        "a compaction that could not reach its target must be surfaced as a status \
         warning; statuses: {statuses:?}"
    );
    assert!(
        !statuses.iter().any(|s| s == "context compacted"),
        "the session must not claim a compaction it did not achieve; statuses: {statuses:?}"
    );
    assert!(
        failures[0].contains("64") || failures[0].contains("target"),
        "the warning must name the budget it failed against; got: {:?}",
        failures[0]
    );

    // The warning itself is live-only by design: the ONE durable artefact this session
    // leaves is its committed bundle. An unreachable compaction has to be loud, and it
    // must never damage the state the bundle keeps.
    let bundle = plan.session_bundle_path();
    let members = bundle_members(&bundle);
    assert!(
        members.contains(&marmennill::session::MANAGER_FILE.to_string())
            && members.contains(&marmennill::session::UI_FILE.to_string()),
        "the session's durable state is its bundle, which must carry both mandatory \
         members; members: {members:?}"
    );
    let durable = bundle_member(&bundle, marmennill::session::MANAGER_FILE);
    assert!(
        durable.contains("goal: tiny budget session"),
        "a compaction that could not reach its target must not drop the session's own \
         goal from the durable transcript; got: {durable}"
    );
    assert!(
        !legacy_ui_journal(&plan).exists(),
        "the superseded `.ui_transcript.json` must not be written again"
    );
}

// ── The Manager turn-cap exit must be observable ────────────────────────────────

/// One `read_file` tool call on a **distinct** path per turn.
///
/// Distinct arguments are required: [`crate::harness::monitor::ToolRepetitionDetector`]
/// blocks the third *semantically identical* call, which would end the turn
/// through the repetition/ failure-budget machinery long before the turn budget
/// is reached. Varying the path keeps every one of the `MAX_TURNS` turns a
/// legitimate, successful round, so the **only** thing that can stop the loop is
/// the turn budget itself.
fn read_file_call_sse(turn: usize) -> String {
    tool_call_sse(
        &format!("call_t074_{turn:03}"),
        marmennill::tool_names::TOOL_READ_FILE,
        &format!("{{\"path\": \"notes-{turn:03}.txt\"}}"),
    )
}

/// Does this user-visible line name the turn budget?
fn names_turn_cap(text: &str) -> bool {
    let lower = text.to_lowercase();
    (lower.contains("turn budget") || lower.contains("turn cap") || lower.contains("max turns"))
        && lower.contains(&marmennill::manager::MAX_TURNS.to_string())
}

/// The session loop breaks its turn loop when `turn_count > MAX_TURNS`, and that exit
/// must not be **silent**: with no status line and no recorded status the operator (or
/// the caller) cannot tell a turn-budget cut-off from a clean finish.
///
/// Required behaviour, through the SAME channel every other session exit uses
/// (renderer `Message`/`Status` event + a `Status` record in the transcript): the exit
/// must be reported, must name the real limit and the turn count, and must leave the
/// captured transcript pair-consistent (the `tool_calls` pairing invariant).
#[tokio::test]
async fn test_ui_session_turn_cap_surfaces_observable_stop_reason() {
    let _lock = TEST_MUTEX.lock().await;
    use std::time::Duration;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    let server = MockServer::start().await;
    let requests: Arc<std::sync::Mutex<Vec<serde_json::Value>>> =
        Arc::new(std::sync::Mutex::new(Vec::new()));
    let turn = Arc::new(AtomicUsize::new(0));

    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with({
            let requests = Arc::clone(&requests);
            let turn = Arc::clone(&turn);
            move |req: &wiremock::Request| {
                requests
                    .lock()
                    .expect("request capture lock")
                    .push(serde_json::from_slice(&req.body).expect("chat request body is JSON"));
                let n = turn.fetch_add(1, Ordering::SeqCst);
                ResponseTemplate::new(200).set_body_string(read_file_call_sse(n))
            }
        })
        .mount(&server)
        .await;

    let mut cfg = config_for_backend(&server.uri());
    // Far above anything this session produces: compaction must never fire, so
    // the turn budget is the only bound in play.
    cfg.max_context_tokens = 200_000;

    let tmp = tempfile::tempdir().expect("tempdir");
    for n in 0..=marmennill::manager::MAX_TURNS + 2 {
        std::fs::write(
            tmp.path().join(format!("notes-{n:03}.txt")),
            format!("note {n}\n"),
        )
        .expect("write notes file");
    }
    let plan = marmennill::manager::phase::Plan::at(tmp.path());
    let manager = Arc::new(marmennill::orchestrator::OrchestratorManager::new(
        marmennill::llm::ChatClient::new(server.uri(), "marmel-manager"),
        plan.clone(),
        Arc::new(marmennill::harness::HarnessStats::new()),
    ));

    let mut renderer = ScriptedRenderer::new(vec![
        "goal: keep reading until the session runs out of turns".to_string(),
    ]);

    // Wall-clock bounds far above anything this session can do (a stalled turn
    // and a hard-cap teardown must never be what stops it), and a failure budget
    // that cannot be reached: every tool call below succeeds.
    let bounds = marmennill::ui::session::SessionBounds {
        turn_idle: Duration::from_secs(3_600),
        turn_hard_cap: Duration::from_secs(3_600),
        failure_threshold: 10_000,
    };

    let report = marmennill::harness::with_workspace_root(tmp.path(), async {
        marmennill::ui::session::run_session_with_bounds_report(
            &cfg,
            &mut renderer,
            None,
            Some(manager),
            bounds,
        )
        .await
    })
    .await
    .expect("hitting the turn budget is an orderly stop, not a hard error");

    // (1) The turn budget really is what ended the loop — exactly `MAX_TURNS`
    //     successful rounds ran, and the next one was refused.
    let captured = requests.lock().expect("request capture lock").clone();
    assert_eq!(
        captured.len(),
        marmennill::manager::MAX_TURNS,
        "precondition: the session must run exactly `MAX_TURNS` backend turns and \
         refuse the next one (requests seen: {})",
        captured.len()
    );

    // (2) The caller-visible machine-readable reason: the session reports the budget
    //     exit instead of returning a bare `Ok` that looks like a clean finish.
    assert!(
        report.turn_cap_reached(),
        "the caller must be able to tell a turn-cap stop from a clean finish; \
         report: {report:?}"
    );
    assert_eq!(
        report.codes(),
        vec!["turn_cap"],
        "the turn budget must be the only bound hit in this session, reported with \
         its stable machine-readable code; report: {report:?}"
    );
    let cap = report
        .stops
        .iter()
        .find_map(|stop| match stop {
            marmennill::ui::session::BoundStopReason::TurnCap { limit, turn } => {
                Some((*limit, *turn))
            }
            _ => None,
        })
        .expect("a turn-cap stop must be recorded");
    assert_eq!(
        cap,
        (
            marmennill::manager::MAX_TURNS,
            marmennill::manager::MAX_TURNS + 1
        ),
        "the recorded cap must carry the real limit and the refused turn number \
         (`{}` turns ran, turn {} refused)",
        marmennill::manager::MAX_TURNS,
        marmennill::manager::MAX_TURNS + 1
    );

    // (3) The exit must be observable: a user-visible line naming the cap.
    let cap_lines: Vec<String> = renderer
        .events
        .iter()
        .filter_map(|e| match e {
            Event::Status(text) | Event::Message(text) => Some(text.clone()),
            _ => None,
        })
        .filter(|text| names_turn_cap(text))
        .collect();
    assert!(
        !cap_lines.is_empty(),
        "the turn-cap exit must be reported to the operator through the session's \
         status channel, naming the limit ({}) and the turn count; it must never be \
         indistinguishable from a clean end-of-turn finish. Status/Message lines that \
         mention the cap: {cap_lines:?}; distinct statuses seen: {:?}",
        marmennill::manager::MAX_TURNS,
        {
            let mut distinct: Vec<String> = renderer
                .events
                .iter()
                .filter_map(|e| match e {
                    Event::Status(text) => Some(text.clone()),
                    _ => None,
                })
                .collect();
            distinct.sort();
            distinct.dedup();
            distinct
        }
    );

    // (4) The line the operator was shown must be machine-readable as well as
    //     human-readable: the session's surfacing helper hands the SAME text to the
    //     renderer and to the (in-memory) journal, so the stable code the report
    //     carries has to sit inside the line itself — a session summary may classify
    //     the exit without parsing prose.
    assert!(
        cap_lines.iter().all(|text| text.contains("turn_cap")),
        "the turn-cap line surfaced to the operator must carry the stable \
         machine-readable code (`turn_cap`) that `SessionStopReport` reports; \
         cap lines: {cap_lines:?}"
    );
    // (4b) And the durable trace of a capped session is its bundle — never the legacy
    //      `.ui_transcript.json` journal.
    let bundle = plan.session_bundle_path();
    let members = bundle_members(&bundle);
    assert!(
        members.contains(&marmennill::session::MANAGER_FILE.to_string()),
        "the turn-cap exit must leave a committed bundle carrying the member a --resume \
         reads; members: {members:?}"
    );
    assert!(
        !legacy_ui_journal(&plan).exists(),
        "the superseded `.ui_transcript.json` must not be written again"
    );

    // (5) The pairing invariant still holds at this exit: the manager state the session
    //     captured is a valid chat sequence — every assistant `tool_calls` entry has
    //     exactly one matching tool result.
    let captured = marmennill::session::manager_capture::last_capture()
        .expect("the session must capture its manager section at the turn-cap exit");
    let on_disk = serde_json::to_value(&captured.messages).expect("captured records serialize");
    let defects = pairing_defects(&on_disk);
    assert!(
        defects.is_empty(),
        "the transcript left on disk after the turn-cap exit must satisfy the \
         tool-call pairing invariant; defects: {defects:?}"
    );
}

/// The other half of the distinction the turn-cap report has to provide: a session
/// that stops **without** hitting a bound must not report one. Without this the
/// machine-readable reason would be meaningless (a report that always says
/// "turn cap" is as blind as a report that says nothing).
#[tokio::test]
async fn test_ui_session_clean_finish_reports_no_stop_reason() {
    let _lock = TEST_MUTEX.lock().await;
    use std::time::Duration;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    let server = MockServer::start().await;
    let calls = Arc::new(AtomicUsize::new(0));
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with({
            let calls = Arc::clone(&calls);
            move |_req: &wiremock::Request| {
                let n = calls.fetch_add(1, Ordering::SeqCst);
                // A plain reply with no tool calls: the turn ends on its own.
                ResponseTemplate::new(200).set_body_string(completion_sse(&format!("reply {n}")))
            }
        })
        .mount(&server)
        .await;

    let cfg = config_for_backend(&server.uri());
    let tmp = tempfile::tempdir().expect("tempdir");
    let plan = marmennill::manager::phase::Plan::at(tmp.path());
    let manager = Arc::new(marmennill::orchestrator::OrchestratorManager::new(
        marmennill::llm::ChatClient::new(server.uri(), "marmel-manager"),
        plan.clone(),
        Arc::new(marmennill::harness::HarnessStats::new()),
    ));

    let mut renderer = ScriptedRenderer::new(vec![
        "goal: answer once and stop".to_string(),
        "/abort".to_string(),
    ]);

    let report = marmennill::harness::with_workspace_root(tmp.path(), async {
        marmennill::ui::session::run_session_with_bounds_report(
            &cfg,
            &mut renderer,
            None,
            Some(manager),
            marmennill::ui::session::SessionBounds {
                turn_idle: Duration::from_secs(30),
                turn_hard_cap: Duration::from_secs(30),
                failure_threshold: 5,
            },
        )
        .await
    })
    .await
    .expect("a clean finish is not an error");

    assert!(
        !report.turn_cap_reached(),
        "a session that ended on its own must not report a turn-cap stop; report: {report:?}"
    );
    assert!(
        report.codes().is_empty(),
        "no execution bound fired, so no machine-readable stop reason may be recorded; \
         report: {report:?}"
    );
    // And nothing turn-cap-shaped reached the operator either.
    assert!(
        !renderer.events.iter().any(|e| match e {
            Event::Status(text) | Event::Message(text) => names_turn_cap(text),
            _ => false,
        }),
        "a clean finish must not claim a turn-cap exit; events: {:?}",
        renderer.events
    );
}

// ── The configured Manager turn hard cap ────────────────────────────────────────
//
// `manager_turn_hard_cap_secs` is the only user-facing half of `SessionBounds`.
// The guards below pin both ends of the path such a value travels:
//
//   * `SessionBounds::from_config` derives the bound the live loop applies (and
//     `run_session` really passes that, pinned by the source guard), and
//   * `DeadlineKind::HardCap::describe` names *that* bound in the reason the
//     operator is shown, under the unchanged machine-readable stop code.
//
// All of it is hermetic — a `Config` value in, a rendered reason out: no backend,
// no home directory and no wall-clock wait. The real teardown at a configured cap
// cannot be exercised here at all: the clamp floor is 600 s, so an end-to-end
// version of these assertions would have to sit idle for ten minutes.

/// A configured cap is the bound the live loop applies, and the reason the
/// operator is shown names *that* bound — not the 10800 s default.
#[test]
fn test_configured_turn_hard_cap_reaches_the_deadline_reason() {
    use std::time::Duration;

    let cfg = config_with_turn_hard_cap_secs(7_200);
    let bounds = marmennill::ui::session::SessionBounds::from_config(&cfg);

    assert_eq!(
        bounds.turn_hard_cap,
        Duration::from_secs(7_200),
        "`manager_turn_hard_cap_secs = 7200` must be the hard cap the session runs on"
    );
    assert_eq!(
        bounds.turn_idle,
        Duration::from_secs(600),
        "the idle watchdog is deliberately not configurable: a configured hard cap \
         must leave it at 600 s"
    );

    let kind = marmennill::manager::r#loop::DeadlineKind::HardCap;
    let reason = kind.describe(bounds.turn_idle, bounds.turn_hard_cap);

    assert!(
        reason.contains("7200s"),
        "the deadline reason must name the configured bound (7200s): {reason:?}"
    );
    assert!(
        !reason.contains("10800s"),
        "the deadline reason must not name the 10800 s default when the config says \
         7200: {reason:?}"
    );
    assert!(
        reason.contains("in-flight work cancelled"),
        "the configured-cap reason must still say the in-flight work was cancelled: \
         {reason:?}"
    );
    assert!(
        reason.contains("manager_turn_hard_cap_secs"),
        "the reason must name the key that raises the bound: {reason:?}"
    );

    // The stable machine-readable code does not move with the wording: a caller or
    // a journaled line can still classify the exit without parsing prose.
    let stop = marmennill::ui::session::BoundStopReason::Deadline {
        kind,
        text: reason.clone(),
    };
    assert_eq!(
        stop.code(),
        "turn_hard_cap",
        "a hard-cap stop must keep the `turn_hard_cap` code regardless of the \
         configured bound (stop: {stop:?})"
    );
}

/// An out-of-range cap is clamped on the live path, never applied literally: a
/// 0 s bound would abort every turn before it could make any progress.
#[test]
fn test_zero_turn_hard_cap_clamps_through_the_live_path() {
    use std::time::Duration;

    let bounds =
        marmennill::ui::session::SessionBounds::from_config(&config_with_turn_hard_cap_secs(0));

    assert_eq!(
        bounds.turn_hard_cap,
        Duration::from_secs(600),
        "a 0 s cap must clamp up to the documented 600 s minimum, never be applied as 0"
    );
    assert_ne!(
        bounds.turn_hard_cap,
        Duration::ZERO,
        "a zero hard cap would kill every turn instantly"
    );
    assert_eq!(
        bounds.turn_hard_cap,
        Duration::from_secs(marmennill::config::MIN_MANAGER_TURN_HARD_CAP_SECS),
        "the clamp floor must be the documented minimum"
    );
    assert_ne!(
        bounds.turn_hard_cap,
        Duration::from_secs(marmennill::config::DEFAULT_MANAGER_TURN_HARD_CAP_SECS),
        "an out-of-range value clamps to the minimum, not to the default"
    );

    // The clamped bound — not the raw configured 0 — is what the operator is told.
    let reason = marmennill::manager::r#loop::DeadlineKind::HardCap
        .describe(bounds.turn_idle, bounds.turn_hard_cap);
    assert!(
        reason.contains("600s"),
        "the reason must name the clamped bound (600s): {reason:?}"
    );
    assert!(
        !reason.contains("10800s"),
        "a clamped value must not fall back to the 10800 s default: {reason:?}"
    );
}

/// Wiring guard for the production entry point: `run_session` must apply the
/// bounds derived from `cfg` (never the constant `SessionBounds::default()`),
/// and the injectable `run_session_with_bounds` seam must survive — it is the
/// only way the wall-clock bounds are exercised at millisecond scale in this
/// file.
///
/// The scanned text is sliced from the `run_session` signature to the next
/// `pub async fn`, so the assertion cannot pass on a `from_config` call that
/// lives somewhere else in the file (in `run_session_with_bounds` itself, or in
/// the unit tests at the bottom of `src/ui/session.rs`).
#[test]
fn test_run_session_applies_the_bounds_derived_from_config() {
    let src = std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/src/ui/session.rs"))
        .expect("src/ui/session.rs must be readable");

    let signature = "pub async fn run_session(";
    let start = src
        .find(signature)
        .expect("the production `run_session` entry point must exist in src/ui/session.rs");
    let tail = &src[start + signature.len()..];
    let next = tail.find("pub async fn ").expect(
        "the production `run_session` must be followed by the injectable \
         `run_session_with_bounds` seam",
    );
    let body = &tail[..next];
    let after = &tail[next..];
    let excerpt: String = body.chars().take(300).collect();
    let next_entry: String = after.chars().take(60).collect();

    assert!(
        body.contains("SessionBounds::from_config(cfg)"),
        "`run_session` must apply the bounds derived from `cfg`, so a configured \
         `manager_turn_hard_cap_secs` reaches the live loop; body starts: {excerpt:?}"
    );
    assert!(
        !body.contains("SessionBounds::default()"),
        "`run_session` must not run on the constant baseline — that silently drops \
         the configured cap; body starts: {excerpt:?}"
    );
    assert!(
        after.starts_with("pub async fn run_session_with_bounds("),
        "the scanned slice must end exactly at the next entry point, so the \
         assertions above cover the whole `run_session` body and nothing else; \
         next entry point: {next_entry:?}"
    );
    assert!(
        src.contains("pub async fn run_session_with_bounds("),
        "the injectable bounds seam must stay public: the millisecond-sized \
         wall-clock tests in this file drive the real loop through it"
    );
}
