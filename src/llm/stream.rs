//! Shared stream channel for both Manager and specialist turns.
//!
//! One terminal state is never retried, nudged or continued here: a reply the
//! provider reported as **filtered** ([`ReplyOutcome::Filtered`], classified
//! from `finish_reason: "content_filter"` in [`super::client`]). Re-sending the
//! identical transcript can only be filtered again, so every driver in this
//! module reports a filtered reply on the error channel
//! ([`ChatError::Filtered`]) instead of treating it as an empty production to
//! nudge. An ordinary empty reply (a genuine `stop` with no content and no tool
//! calls) keeps nudging exactly as before.

use crate::types::{ChatRequest, Message};
use anyhow::Result;
use std::future::Future;

use super::client::{ChatClient, ChatError, ReplyOutcome, StreamedReply, TerminalCause};
use super::thinking::{
    DeltaKind, NudgePolicy, RecoveryAdjustment, ThinkingDemuxer, apply_recovery,
};

/// A single demuxed stream event routed to the shared channel.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StreamEvent {
    /// A chunk of visible assistant content.
    Content(String),
    /// A chunk of reasoning / thinking-channel content.
    Thinking(String),
    /// A status note (retry, nudge, context compaction, …).
    Status(String),
}

/// Control signal polled from a `StreamSink` on delta boundaries.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StreamControl {
    /// Continue streaming chunks.
    Continue,
    /// Abort the stream completely.
    Abort,
    /// Pause the active stream immediately to handle mid-flight user steering.
    Pause { user_input: String },
}

/// Action to take after handling a paused stream.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PauseAction {
    /// Resume the interrupted stream from where it was paused.
    Resume,
    /// Abort the turn and do not resume.
    Abort,
}

/// The shared stream sink that both Manager and specialist turns write demuxed events into.
#[async_trait::async_trait]
pub trait StreamSink: Send {
    /// Deliver one demuxed stream event to the channel.
    fn emit(&mut self, event: StreamEvent);

    /// Query whether the consumer has requested an early abort.
    fn is_aborted(&mut self) -> bool {
        false
    }

    /// Query stream control state on delta boundaries.
    fn poll_control(&mut self) -> StreamControl {
        if self.is_aborted() {
            StreamControl::Abort
        } else {
            StreamControl::Continue
        }
    }

    /// Callback invoked when a stream was paused due to `StreamControl::Pause`.
    /// Returns whether to resume the stream or abort.
    async fn on_pause(&mut self, user_input: &str) -> PauseAction {
        let _ = user_input;
        PauseAction::Resume
    }
}

/// A sink that discards every event.
#[derive(Debug, Default, Clone)]
pub struct NullSink;

#[async_trait::async_trait]
impl StreamSink for NullSink {
    fn emit(&mut self, _event: StreamEvent) {}
}

/// A sink that buffers every event, for tests and transcript inspection.
#[derive(Debug, Default, Clone)]
pub struct VecSink {
    pub events: Vec<StreamEvent>,
}

impl VecSink {
    pub fn content(&self) -> String {
        self.events
            .iter()
            .filter_map(|e| match e {
                StreamEvent::Content(c) => Some(c.as_str()),
                _ => None,
            })
            .collect()
    }

    pub fn thinking(&self) -> String {
        self.events
            .iter()
            .filter_map(|e| match e {
                StreamEvent::Thinking(c) => Some(c.as_str()),
                _ => None,
            })
            .collect()
    }
}

#[async_trait::async_trait]
impl StreamSink for VecSink {
    fn emit(&mut self, event: StreamEvent) {
        self.events.push(event);
    }
}

/// Tunables for a single streamed turn.
#[derive(Debug, Clone)]
pub struct StreamConfig {
    pub model: String,
    pub temperature: f32,
    pub top_p: f32,
    pub frequency_penalty: f32,
    pub presence_penalty: f32,
    pub preserve_thinking: bool,
    pub recovery: bool,
    pub mcp_servers: Vec<String>,
    pub repetition_threshold: usize,
    pub min_pattern_len: usize,
    pub max_stream_tokens: usize,
    pub max_thinking_tokens: usize,
    /// Reasoning-effort **dial** (free-form: `none`/`minimal`/`low`/`medium`/`high`
    /// are the documented vocabulary, but the value is passed through verbatim
    /// because backends use different vocabularies). `None` — or a blank string,
    /// which the wire chokepoint normalizes to `None` — omits the key entirely.
    ///
    /// This is orthogonal to [`StreamConfig::max_thinking_tokens`], which stays the
    /// hard **cap**: effort tells the model how hard to think, the budget cuts a run
    /// that goes over. Both can be set at once.
    pub reasoning_effort: Option<String>,
}

impl Default for StreamConfig {
    fn default() -> Self {
        Self {
            model: String::new(),
            temperature: 0.7,
            top_p: 0.9,
            frequency_penalty: 0.0,
            presence_penalty: 0.0,
            preserve_thinking: false,
            recovery: false,
            mcp_servers: Vec::new(),
            repetition_threshold: 5,
            min_pattern_len: 5,
            max_stream_tokens: 32768,
            max_thinking_tokens: crate::config::DEFAULT_MAX_THINKING_TOKENS,
            reasoning_effort: None,
        }
    }
}

impl StreamConfig {
    pub fn from_config(cfg: &crate::config::Config) -> Self {
        let default_mon = crate::config::MonitoringConfig::default();
        let mon = cfg.monitoring.as_ref().unwrap_or(&default_mon);
        Self {
            model: cfg.model.clone(),
            temperature: cfg.temperature,
            top_p: cfg.top_p,
            frequency_penalty: cfg.frequency_penalty,
            presence_penalty: cfg.presence_penalty,
            preserve_thinking: cfg.preserve_thinking,
            recovery: false,
            mcp_servers: cfg.effective_orchestration_mcp_servers(),
            repetition_threshold: mon.repetition_threshold,
            min_pattern_len: mon.min_pattern_len,
            max_stream_tokens: mon.max_stream_tokens,
            max_thinking_tokens: mon.max_thinking_tokens,
            // The effort dial's source of truth is the **top-level** `Config` key
            // (top level applies to the Manager, per feature.md); unlike the thinking
            // budget above there is no `[monitoring].reasoning_effort` mirror, so
            // nothing is read from `mon` here. Blank values stay as configured and
            // are normalized to "unset" by the wire chokepoint (`build_request`).
            reasoning_effort: cfg.reasoning_effort.clone(),
        }
    }
}

/// Target destination for demuxed stream events.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StreamTarget {
    /// Emit events to the orchestrator event bus (used by specialists and validators).
    OrchestratorEvents,
    /// Emit events to a StreamSink (used by chat_client_turn).
    Sink,
}

/// Helper that manages token budget capping, thinking demuxing, repetition detection,
/// and cancellation checking for a single streaming turn.
pub struct TurnStreamHandler<'a> {
    pub max_tokens: usize,
    pub tokens_count: usize,
    pub max_thinking_tokens: usize,
    pub thinking_tokens_count: usize,
    pub budget_exceeded: bool,
    pub thinking_budget_exceeded: bool,
    pub rep_triggered: bool,
    pub demux: ThinkingDemuxer,
    pub rep_detector: &'a mut crate::harness::monitor::RepetitionDetector,
    pub cancellation_token: Option<&'a tokio_util::sync::CancellationToken>,
    pub pause_requested: Option<String>,
}

impl<'a> TurnStreamHandler<'a> {
    /// Create a stream handler targeting orchestrator events with a cancellation token.
    pub fn new(
        max_tokens: usize,
        max_thinking_tokens: usize,
        rep_detector: &'a mut crate::harness::monitor::RepetitionDetector,
        cancellation_token: &'a tokio_util::sync::CancellationToken,
    ) -> Self {
        Self::with_cancellation(
            max_tokens,
            max_thinking_tokens,
            rep_detector,
            Some(cancellation_token),
            false,
        )
    }

    /// Create a stream handler for a StreamSink.
    pub fn for_sink(
        max_tokens: usize,
        rep_detector: &'a mut crate::harness::monitor::RepetitionDetector,
        preserve_thinking: bool,
    ) -> Self {
        Self::with_cancellation(
            max_tokens,
            usize::MAX,
            rep_detector,
            None,
            preserve_thinking,
        )
    }

    /// Create a stream handler for a StreamSink with an explicit thinking budget.
    pub fn for_sink_with_thinking_budget(
        max_tokens: usize,
        max_thinking_tokens: usize,
        rep_detector: &'a mut crate::harness::monitor::RepetitionDetector,
        preserve_thinking: bool,
    ) -> Self {
        Self::with_cancellation(
            max_tokens,
            max_thinking_tokens,
            rep_detector,
            None,
            preserve_thinking,
        )
    }

    /// Create a stream handler with explicit cancellation and configuration.
    pub fn with_cancellation(
        max_tokens: usize,
        max_thinking_tokens: usize,
        rep_detector: &'a mut crate::harness::monitor::RepetitionDetector,
        cancellation_token: Option<&'a tokio_util::sync::CancellationToken>,
        preserve_thinking: bool,
    ) -> Self {
        Self {
            max_tokens: max_tokens.max(256),
            tokens_count: 0,
            max_thinking_tokens: max_thinking_tokens.max(256),
            thinking_tokens_count: 0,
            budget_exceeded: false,
            thinking_budget_exceeded: false,
            rep_triggered: false,
            demux: ThinkingDemuxer::with_preserve(preserve_thinking),
            rep_detector,
            cancellation_token,
            pause_requested: None,
        }
    }

    /// Take any pending pause request triggered by mid-flight user steering.
    pub fn take_pause_request(&mut self) -> Option<String> {
        self.pause_requested.take()
    }

    /// Process an incoming chunk delta delivering events to `sink`. Returns true to continue streaming, false to cut stream.
    pub fn on_chunk_with_sink<S: StreamSink + ?Sized>(
        &mut self,
        chunk: &str,
        sink: &mut S,
    ) -> bool {
        if !chunk.is_empty() {
            self.tokens_count += 1;
            if self.tokens_count > self.max_tokens {
                self.budget_exceeded = true;
            }
        }
        let rep_det = &mut *self.rep_detector;
        let rep_trig = &mut self.rep_triggered;
        let thinking_tokens_count = &mut self.thinking_tokens_count;
        let thinking_budget_exceeded = &mut self.thinking_budget_exceeded;
        let max_thinking_tokens = self.max_thinking_tokens;
        self.demux.push_delta(chunk, |kind, text| {
            if kind == DeltaKind::Content {
                rep_det.push(text);
                if rep_det.is_repeating() {
                    *rep_trig = true;
                }
            } else if kind == DeltaKind::Thinking && !text.is_empty() {
                let tok_est = if text.len() <= 4 {
                    1
                } else {
                    text.len().div_ceil(4)
                };
                *thinking_tokens_count += tok_est;
                if *thinking_tokens_count > max_thinking_tokens {
                    *thinking_budget_exceeded = true;
                }
            }
            match kind {
                DeltaKind::Content => sink.emit(StreamEvent::Content(text.to_string())),
                DeltaKind::Thinking => sink.emit(StreamEvent::Thinking(text.to_string())),
            }
        });

        match sink.poll_control() {
            StreamControl::Abort => return false,
            StreamControl::Pause { user_input } => {
                self.pause_requested = Some(user_input);
                return false;
            }
            StreamControl::Continue => {}
        }

        let cancelled = self
            .cancellation_token
            .map(|t| t.is_cancelled())
            .unwrap_or(false);

        !cancelled
            && !self.rep_triggered
            && !self.budget_exceeded
            && !self.thinking_budget_exceeded
            && !crate::orchestrator::is_globally_cancelled()
    }

    /// Flushes any pending thinking/content deltas to `sink`.
    pub fn finish_with_sink<S: StreamSink + ?Sized>(&mut self, sink: &mut S) {
        self.demux.finish_delta(|kind, text| match kind {
            DeltaKind::Content => sink.emit(StreamEvent::Content(text.to_string())),
            DeltaKind::Thinking => sink.emit(StreamEvent::Thinking(text.to_string())),
        });
    }

    /// Consumes the handler and produces the demuxed assistant Message.
    pub fn into_message(self) -> Message {
        self.demux.into_message()
    }
}

/// Drive one streamed turn through the shared channel and return the final assistant Message.
///
/// An empty production is nudged up to [`NudgePolicy`]'s bound, with one
/// exception: a [`ReplyOutcome::Filtered`] reply is terminal. It is never
/// nudged and never re-sent — it leaves on the error channel as
/// [`ChatError::Filtered`], carrying the payload that arrived before the filter.
pub async fn drive_streamed_turn<F, Fut, S>(
    mut chat: F,
    messages: Vec<Message>,
    cfg: &StreamConfig,
    sink: &mut S,
) -> Result<Message>
where
    F: FnMut(ChatRequest) -> Fut,
    Fut: Future<Output = Result<StreamedReply>>,
    S: StreamSink + ?Sized,
{
    let mut transcript = messages;
    let nudge = NudgePolicy::default();
    let mut empty_attempts = 0u32;

    let mut recovery = cfg.recovery;
    loop {
        let req = build_request(cfg, transcript.clone());
        let req = if recovery {
            recovery = false;
            apply_recovery(&req, RecoveryAdjustment::default())
        } else {
            req
        };

        let reply = chat(req).await?;

        let mut demux = ThinkingDemuxer::with_preserve(cfg.preserve_thinking);
        demux.push_delta(&reply.raw, |kind, text| match kind {
            DeltaKind::Content => sink.emit(StreamEvent::Content(text.to_string())),
            DeltaKind::Thinking => sink.emit(StreamEvent::Thinking(text.to_string())),
        });
        demux.finish_delta(|kind, text| match kind {
            DeltaKind::Content => sink.emit(StreamEvent::Content(text.to_string())),
            DeltaKind::Thinking => sink.emit(StreamEvent::Thinking(text.to_string())),
        });

        // A filtered reply is terminal: the provider finished and said the
        // answer was filtered, so the identical request can only be filtered
        // again. It is returned before the nudge branches below are reached —
        // zero nudges, zero re-sends — and nothing is appended to the
        // transcript. The demux above already surfaced whatever arrived before
        // the filter, so this costs the caller no visible output.
        if reply.outcome == ReplyOutcome::Filtered {
            tracing::warn!(
                "LLM reply {} (finish_reason={}) — terminal, no usable answer: not nudged, not continued",
                reply.outcome.as_str(),
                reply.finish_reason.as_deref().unwrap_or("<none>"),
            );
            return Err(ChatError::Filtered {
                finish_reason: reply.finish_reason.clone().unwrap_or_default(),
                reply: Box::new(reply),
            }
            .into());
        }

        let mut assistant = demux.into_message();
        if let Message::Assistant {
            tool_calls,
            content,
            ..
        } = &mut assistant
        {
            tool_calls.extend(reply.tool_calls);
            if tool_calls.is_empty()
                && let Some(text) = content
            {
                let monitor = crate::harness::monitor::HarnessMonitor::with_new_stats();
                let rescued = monitor.rescue_xml(text);
                if !rescued.is_empty() {
                    *tool_calls = rescued;
                }
            }
        }

        // An interrupted turn is never "empty production": nudging would re-send
        // the request after deltas had already been delivered. The terminal state
        // is surfaced on the sink instead, so the caller sees the cut/cancel.
        if reply.outcome.is_interrupted() {
            sink.emit(StreamEvent::Status(format!(
                "LLM reply {} after {} deltas — partial output, not a completed answer",
                reply.outcome.as_str(),
                reply.deltas,
            )));
        } else if is_empty_production(&assistant) && nudge.should_nudge(empty_attempts) {
            empty_attempts += 1;
            sink.emit(StreamEvent::Status(format!(
                "empty production — nudge {empty_attempts}/{}",
                nudge.max_attempts()
            )));
            transcript.push(assistant);
            transcript = nudge.nudge(transcript);
            continue;
        }

        transcript.push(assistant);
        return Ok(transcript.pop().expect("assistant just pushed"));
    }
}

fn is_empty_production(m: &Message) -> bool {
    match m {
        Message::Assistant {
            content,
            tool_calls,
            ..
        } => content.as_deref().is_none_or(str::is_empty) && tool_calls.is_empty(),
        _ => false,
    }
}

/// Normalize a configured reasoning-effort string for the wire body.
///
/// The value is a free-form pass-through (no vocabulary check), but a **blank**
/// one is meaningless: an empty or whitespace-only string is treated as unset so
/// `reasoning_effort` is omitted from the request entirely
/// (`ChatRequest::reasoning_effort` is `skip_serializing_if = "Option::is_none"`).
/// Anything else is trimmed and sent verbatim.
fn normalized_reasoning_effort(raw: Option<&str>) -> Option<String> {
    raw.map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
}

pub(crate) fn build_request(cfg: &StreamConfig, messages: Vec<Message>) -> ChatRequest {
    let mut tools = crate::types::ToolDef::manager_tools();
    // MCP tools are advertised under the same policy as dispatch: a name the
    // policy refused is never even offered to the model, so the advertised schema
    // list and the dispatchable set can never disagree.
    for tool in crate::harness::allowed_mcp_tools(&cfg.mcp_servers) {
        tools.push(crate::types::ToolDef::from_mcp(&tool));
    }

    ChatRequest {
        model: cfg.model.clone(),
        messages,
        temperature: Some(cfg.temperature),
        top_p: Some(cfg.top_p),
        frequency_penalty: Some(cfg.frequency_penalty),
        presence_penalty: Some(cfg.presence_penalty),
        stream: Some(true),
        enable_thinking: None,
        // The single chokepoint where the Manager's effort dial reaches the wire:
        // a blank configured value becomes `None` here, so the key is never sent
        // as `""`. `max_thinking_tokens` (the hard cap) is applied separately by
        // the stream handler and is untouched by this.
        reasoning_effort: normalized_reasoning_effort(cfg.reasoning_effort.as_deref()),
        tools: Some(tools),
    }
}

pub(crate) fn build_continuation_request(
    original_req: &ChatRequest,
    base_messages: &[Message],
    accumulated_content: &str,
    accumulated_thinking: &str,
) -> ChatRequest {
    let mut req = original_req.clone();
    let mut messages = base_messages.to_vec();
    if !accumulated_content.is_empty() || !accumulated_thinking.is_empty() {
        messages.push(Message::Assistant {
            content: if accumulated_content.is_empty() {
                None
            } else {
                Some(accumulated_content.to_string())
            },
            reasoning_content: if accumulated_thinking.is_empty() {
                None
            } else {
                Some(accumulated_thinking.to_string())
            },
            tool_calls: Vec::new(),
        });
    }
    req.messages = messages;
    req
}

pub(crate) fn build_fallback_continuation_request(
    original_req: &ChatRequest,
    base_messages: &[Message],
    accumulated_content: &str,
) -> ChatRequest {
    let mut req = original_req.clone();
    let mut messages = base_messages.to_vec();
    messages.push(Message::Assistant {
        content: Some(accumulated_content.to_string()),
        reasoning_content: None,
        tool_calls: Vec::new(),
    });
    messages.push(Message::User {
        content: "(System continuation notice: continue generating your response directly from where you were interrupted. Do not repeat anything.)".to_string(),
    });
    req.messages = messages;
    req
}

/// Output from a resumable streaming LLM turn.
#[derive(Debug, Clone)]
pub struct ResumableStreamOutput {
    pub reply: StreamedReply,
    pub budget_exceeded: bool,
    pub thinking_budget_exceeded: bool,
    pub rep_triggered: bool,
    pub was_aborted_by_steer: bool,
}

/// Drives a resumable streaming chat call against `client`, supporting mid-flight pause,
/// steering arbitration, and continuation prefill.
///
/// A [`ReplyOutcome::Filtered`] reply is terminal: it is never continued and
/// never resumed. It arrives as `Ok` (the client hands the filtered payload
/// back), so the fallback arm below never sees it, and the loop breaks before
/// the pause/resume arm, leaving the outcome, the cause and the provider's
/// `finish_reason` intact on the returned [`ResumableStreamOutput`].
#[allow(clippy::too_many_arguments)]
pub async fn chat_stream_resumable<S>(
    client: &ChatClient,
    req: &ChatRequest,
    sink: &mut S,
    max_tokens: usize,
    max_thinking_tokens: usize,
    rep_detector: &mut crate::harness::monitor::RepetitionDetector,
    preserve_thinking: bool,
    cancellation_token: Option<&tokio_util::sync::CancellationToken>,
) -> Result<ResumableStreamOutput>
where
    S: StreamSink + ?Sized,
{
    let mut stream_handler = TurnStreamHandler::with_cancellation(
        max_tokens,
        max_thinking_tokens,
        rep_detector,
        cancellation_token,
        preserve_thinking,
    );

    let mut current_req = req.clone();
    let base_messages = req.messages.clone();
    let mut all_tool_calls = Vec::new();
    let mut was_aborted_by_steer = false;
    // The terminal state of the last attempt, carried out on the assembled
    // reply: a cancelled or truncated turn must never look like an answer.
    let mut outcome;
    let mut cause;
    let mut finish_reason: Option<String> = None;
    let mut deltas = 0usize;
    let mut bytes = 0usize;
    let mut dropped_tool_calls = 0usize;

    loop {
        let reply_res = client
            .chat_stream(&current_req, |delta| {
                stream_handler.on_chunk_with_sink(delta, sink)
            })
            .await;

        let reply = match reply_res {
            Ok(r) => r,
            Err(e) => {
                if current_req.messages.len() > base_messages.len() {
                    let fallback_req = build_fallback_continuation_request(
                        &current_req,
                        &base_messages,
                        stream_handler.demux.content(),
                    );
                    match client
                        .chat_stream(&fallback_req, |delta| {
                            stream_handler.on_chunk_with_sink(delta, sink)
                        })
                        .await
                    {
                        Ok(r) => r,
                        Err(_) => return Err(e),
                    }
                } else {
                    return Err(e);
                }
            }
        };

        outcome = reply.outcome;
        cause = reply.cause;
        if reply.finish_reason.is_some() {
            finish_reason = reply.finish_reason.clone();
        }
        deltas += reply.deltas;
        bytes += reply.bytes;
        dropped_tool_calls += reply.dropped_tool_calls;

        // A filtered reply is terminal and is never continued. It reached this
        // point as `Ok` — the client hands the filtered payload back rather than
        // dropping it — so the fallback arm above cannot see it, and breaking
        // here keeps it out of the pause/resume arm below: the provider filtered
        // this request and would filter the identical re-send again. The
        // outcome, the cause and the provider's `finish_reason` all travel out
        // unchanged on the `ResumableStreamOutput`.
        if outcome == ReplyOutcome::Filtered {
            tracing::warn!(
                "LLM reply {} (finish_reason={}) — terminal, no usable answer: not continued, not resumed",
                outcome.as_str(),
                finish_reason.as_deref().unwrap_or("<none>"),
            );
            break;
        }

        all_tool_calls.extend(reply.tool_calls);

        if let Some(user_input) = stream_handler.take_pause_request() {
            crate::debug_log::log_stream_pause(
                &current_req.model,
                &user_input,
                stream_handler.tokens_count,
            );
            match sink.on_pause(&user_input).await {
                PauseAction::Resume => {
                    crate::debug_log::log_stream_resume(
                        &current_req.model,
                        stream_handler.demux.content().len(),
                    );
                    current_req = build_continuation_request(
                        &current_req,
                        &base_messages,
                        stream_handler.demux.content(),
                        stream_handler.demux.thinking(),
                    );
                    continue;
                }
                PauseAction::Abort => {
                    crate::debug_log::log_stream_abort(
                        &current_req.model,
                        "aborted by steer arbitrator during pause",
                    );
                    was_aborted_by_steer = true;
                    break;
                }
            }
        }

        break;
    }

    stream_handler.finish_with_sink(sink);

    let budget_exceeded = stream_handler.budget_exceeded;
    let thinking_budget_exceeded = stream_handler.thinking_budget_exceeded;
    let rep_triggered = stream_handler.rep_triggered;

    let final_content = stream_handler.demux.content().to_string();
    let final_thinking = stream_handler.demux.thinking().to_string();

    // A steer abort is a caller-initiated stop: the preserved partial output
    // must never read as a completed answer.
    if was_aborted_by_steer {
        outcome = ReplyOutcome::Cancelled;
        cause = TerminalCause::CallerAbort;
    }

    Ok(ResumableStreamOutput {
        reply: StreamedReply {
            content: final_content,
            reasoning: final_thinking,
            raw: String::new(),
            tool_calls: all_tool_calls,
            outcome,
            cause,
            finish_reason,
            deltas,
            bytes,
            dropped_tool_calls,
        },
        budget_exceeded,
        thinking_budget_exceeded,
        rep_triggered,
        was_aborted_by_steer,
    })
}

/// Drive one Manager/specialist turn: stream the reply, rescue tool calls from
/// XML-in-content, and nudge an empty production up to [`NudgePolicy`]'s bound.
///
/// A [`ReplyOutcome::Filtered`] reply is the one terminal state that is never
/// nudged: the provider filtered it, so the identical transcript would be
/// filtered again. It returns [`ChatError::Filtered`] instead, carrying the
/// payload that arrived before the filter, and appends nothing to the
/// transcript — the Manager therefore sees a failure it can tell apart from an
/// ordinary empty reply, which still nudges exactly as before.
pub async fn chat_client_turn<S>(
    client: &ChatClient,
    messages: Vec<Message>,
    cfg: &StreamConfig,
    sink: &mut S,
) -> Result<Message>
where
    S: StreamSink,
{
    let mut transcript = messages;
    let nudge = NudgePolicy::default();
    let mut empty_attempts = 0u32;
    let mut recovery = cfg.recovery;

    loop {
        let req = build_request(cfg, transcript.clone());
        let req = if recovery {
            recovery = false;
            apply_recovery(&req, RecoveryAdjustment::default())
        } else {
            req
        };

        let max_tokens = cfg.max_stream_tokens.max(256);
        let max_thinking_tokens = cfg.max_thinking_tokens.max(256);
        let mut rep_detector = crate::harness::monitor::RepetitionDetector::new(
            cfg.repetition_threshold,
            cfg.min_pattern_len,
        );

        let out = chat_stream_resumable(
            client,
            &req,
            sink,
            max_tokens,
            max_thinking_tokens,
            &mut rep_detector,
            cfg.preserve_thinking,
            None,
        )
        .await?;

        let budget_exceeded = out.budget_exceeded;
        let thinking_budget_exceeded = out.thinking_budget_exceeded;
        let rep_triggered = out.rep_triggered;
        let was_aborted_by_steer = out.was_aborted_by_steer;

        let mut assistant = Message::Assistant {
            content: if out.reply.content.is_empty() {
                None
            } else {
                Some(out.reply.content.clone())
            },
            reasoning_content: if out.reply.reasoning.is_empty() {
                None
            } else {
                Some(out.reply.reasoning.clone())
            },
            tool_calls: out.reply.tool_calls.clone(),
        };

        if let Message::Assistant {
            tool_calls,
            content,
            ..
        } = &mut assistant
            && tool_calls.is_empty()
            && let Some(text) = content
        {
            let monitor = crate::harness::monitor::HarnessMonitor::with_new_stats();
            let rescued = monitor.rescue_xml(text);
            if !rescued.is_empty() {
                *tool_calls = rescued;
            }
        }

        if was_aborted_by_steer
            || crate::orchestrator::is_globally_cancelled()
            || sink.poll_control() == StreamControl::Abort
        {
            return Ok(assistant);
        }

        // A filtered reply is terminal: the provider finished and said the
        // answer was filtered, so re-sending the identical transcript can only
        // be filtered again. It is reported here — before *every* nudge branch
        // below, so zero nudges and zero extra requests — and nothing is pushed
        // onto the transcript, which keeps the filtered turn out of the history.
        // The Manager therefore sees a failure it can tell apart from an
        // ordinary empty reply instead of an empty answer it would auto-nudge.
        if out.reply.outcome == ReplyOutcome::Filtered {
            tracing::warn!(
                "LLM reply {} (finish_reason={}) — terminal, no usable answer: not nudged, not continued",
                out.reply.outcome.as_str(),
                out.reply.finish_reason.as_deref().unwrap_or("<none>"),
            );
            return Err(ChatError::Filtered {
                finish_reason: out.reply.finish_reason.clone().unwrap_or_default(),
                reply: Box::new(out.reply),
            }
            .into());
        }

        let has_tools = match &assistant {
            Message::Assistant { tool_calls, .. } => !tool_calls.is_empty(),
            _ => false,
        };

        if thinking_budget_exceeded && !has_tools && empty_attempts < nudge.max_attempts() {
            empty_attempts += 1;
            tracing::warn!(
                "Stream terminated due to reasoning token budget ({max_thinking_tokens}) — injecting reasoning recovery nudge ({}/{})",
                empty_attempts,
                nudge.max_attempts()
            );
            sink.emit(StreamEvent::Status(format!(
                "reasoning budget reached ({max_thinking_tokens} tokens) — nudge {empty_attempts}/{}",
                nudge.max_attempts()
            )));
            transcript.push(Message::Assistant {
                content: match assistant.content() {
                    Some(c) if !c.trim().is_empty() => Some(c.to_string()),
                    _ => Some(format!(
                        "[Reasoning budget reached: exceeded {max_thinking_tokens} token limit]"
                    )),
                },
                reasoning_content: assistant.reasoning_content().map(str::to_string),
                tool_calls: Vec::new(),
            });
            transcript.push(Message::User {
                content: format!(
                    "SYSTEM NOTICE: Maximum reasoning budget of {max_thinking_tokens} tokens reached for this turn. Stop internal reasoning immediately. Proceed directly to provide your output deliverables or execute required tools."
                ),
            });
            recovery = true;
            continue;
        }

        if budget_exceeded && !has_tools && empty_attempts < nudge.max_attempts() {
            empty_attempts += 1;
            tracing::warn!(
                "Stream terminated due to output token budget ({max_tokens}) — injecting budget recovery nudge ({}/{})",
                empty_attempts,
                nudge.max_attempts()
            );
            sink.emit(StreamEvent::Status(format!(
                "output budget reached ({max_tokens} tokens) — nudge {empty_attempts}/{}",
                nudge.max_attempts()
            )));
            transcript.push(Message::Assistant {
                content: Some(format!(
                    "[Generation truncated: exceeded {max_tokens} token single-turn limit]"
                )),
                reasoning_content: None,
                tool_calls: Vec::new(),
            });
            transcript.push(Message::User {
                content: format!(
                    "SYSTEM NOTICE: Your response exceeded the single-turn output budget limit ({max_tokens} tokens) and was truncated. Please be concise and execute your necessary tools (such as `delegate_task` or `create_plan`) now."
                ),
            });
            recovery = true;
            continue;
        }

        if rep_triggered && !has_tools && empty_attempts < nudge.max_attempts() {
            empty_attempts += 1;
            tracing::warn!(
                "Stream terminated due to repetitive loop — injecting repetition nudge ({}/{})",
                empty_attempts,
                nudge.max_attempts()
            );
            sink.emit(StreamEvent::Status(format!(
                "repetition loop recovered — nudge {empty_attempts}/{}",
                nudge.max_attempts()
            )));
            transcript.push(Message::Assistant {
                content: Some("[Generation interrupted due to repetitive loop]".to_string()),
                reasoning_content: None,
                tool_calls: Vec::new(),
            });
            transcript.push(Message::User {
                content: "SYSTEM NOTICE: Repetitive generation loop detected. Terminate conversational debate immediately and call your required tools (such as `delegate_task` or `create_plan`) now.".to_string(),
            });
            recovery = true;
            continue;
        }

        // Same honesty rule as the manager driver: an interrupted turn is not an
        // empty production to be nudged, and its terminal state is surfaced. A
        // filtered reply never reaches this point — the guard above returned it
        // as a terminal error — so a normal empty reply keeps nudging as before.
        if out.reply.outcome.is_interrupted() {
            sink.emit(StreamEvent::Status(format!(
                "LLM reply {} after {} deltas — partial output, not a completed answer",
                out.reply.outcome.as_str(),
                out.reply.deltas,
            )));
        } else if is_empty_production(&assistant) && nudge.should_nudge(empty_attempts) {
            empty_attempts += 1;
            sink.emit(StreamEvent::Status(format!(
                "empty production — nudge {empty_attempts}/{}",
                nudge.max_attempts()
            )));
            transcript.push(assistant);
            transcript = nudge.nudge(transcript);
            continue;
        }

        transcript.push(assistant);
        return Ok(transcript.pop().expect("assistant just pushed"));
    }
}

#[cfg(test)]
#[path = "stream_tests.rs"]
mod tests;
