//! Quote load-bearing notes and admit them through the Component 1 gate.
//!
//! Speech-act notes ("Decision:", "Ruled out", a grounded `sed`/`grep`
//! conclusion) keep the offline episode's behaviour. A coding agent does not
//! write those prefixes, so a note marked `role: conclusion` is classified
//! from its own sentences and the tool output it cites. Nothing here is marked
//! observed: the projector still owns exit codes.
//!
//! Extraction runs at startup, after a note is stored, and before `context_now`.
//! It does not run on the shell hook.

use std::collections::{BTreeMap, BTreeSet};

use contextd_core::claim::{
    Claim, ClaimConfidence, ClaimEvent, ClaimKind, ClaimOp, ClaimOrigin, ClaimStatus,
    FRONTIER_SUBJECT, Projection, validate, validate_against_projection,
};
use contextd_core::event::{EventSource, ProcessedEvent, RawEvent};
use contextd_core::protocol::ObserveKind;
use memory::project::{fold, shell_subject, task_id_for_subject};
use rusqlite::Connection;
use serde::Deserialize;
use serde_json::{Value, json};

const MIN_OVERLAP: usize = 2;
const MAX_TEXT: usize = 500;
const MAX_OUTPUT_LINES: usize = 200;
const MAX_OUTPUT_CHARS: usize = 8_000;
const TRUNCATION_MARK: &str = "[output truncated]";

const STOP: &[&str] = &[
    "about", "after", "also", "and", "are", "because", "been", "before", "but", "for", "from",
    "have", "into", "only", "that", "than", "the", "their", "them", "then", "this", "with",
    "would",
];

/// Words that can describe a test or a control-flow fact without being copied
/// from the tool output. A content word outside this list must appear in the
/// cited output. This is not an overlap score: one extra word is enough to
/// drop the clause.
const INTERPRETIVE: &[&str] = &[
    "above",
    "already",
    "below",
    "branch",
    "cause",
    "count",
    "counted",
    "counting",
    "counts",
    "expected",
    "expects",
    "failed",
    "fails",
    "failure",
    "failures",
    "first",
    "increment",
    "incremented",
    "increments",
    "means",
    "never",
    "path",
    "reached",
    "stay",
    "stayed",
    "stays",
    "test",
    "tests",
    "toward",
    "towards",
    "until",
    "where",
];

#[derive(Debug, Clone, Deserialize)]
pub struct Candidate {
    pub claim_id: String,
    pub kind: String,
    pub origin: String,
    pub confidence: String,
    pub text: String,
    #[serde(default)]
    pub subject: Option<String>,
    #[serde(default)]
    pub evidence_ids: Vec<String>,
    pub source_text: String,
    #[serde(default)]
    pub support_text: Option<String>,
    pub task_subject: String,
    /// The hybrid verifier already found evidence for this reality.
    #[serde(default)]
    pub verified: bool,
}

#[derive(Debug, Clone)]
struct Draft {
    claim_id: String,
    kind: String,
    origin: String,
    confidence: String,
    text: String,
    subject: Option<String>,
    evidence_ids: Vec<String>,
    source_text: String,
    support_text: Option<String>,
    task_subject: String,
    verified: bool,
    /// False when this span is a later atom of the same sentence.
    /// A later atom whose words are absent from the evidence is a gap.
    primary: bool,
}

impl Draft {
    fn candidate(&self) -> Candidate {
        Candidate {
            claim_id: self.claim_id.clone(),
            kind: self.kind.clone(),
            origin: self.origin.clone(),
            confidence: self.confidence.clone(),
            text: self.text.clone(),
            subject: self.subject.clone(),
            evidence_ids: self.evidence_ids.clone(),
            source_text: self.source_text.clone(),
            support_text: self.support_text.clone(),
            task_subject: self.task_subject.clone(),
            verified: self.verified,
        }
    }
}

/// Where a deterministic decision was recorded.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum TraceStage {
    KeepClause,
    ApplyExtraction,
    Admit,
}

impl TraceStage {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::KeepClause => "keep_clause",
            Self::ApplyExtraction => "apply_extraction",
            Self::Admit => "admit",
        }
    }

    fn parse(value: &str) -> Self {
        match value {
            "keep_clause" => Self::KeepClause,
            "apply_extraction" => Self::ApplyExtraction,
            "admit" => Self::Admit,
            other => panic!("unknown trace stage {other}"),
        }
    }
}

/// What the checker did with that text.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum TraceOutcome {
    Kept,
    Dropped,
    Extracted,
    Skipped,
    Accepted,
    Rejected,
}

impl TraceOutcome {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Kept => "kept",
            Self::Dropped => "dropped",
            Self::Extracted => "extracted",
            Self::Skipped => "skipped",
            Self::Accepted => "accepted",
            Self::Rejected => "rejected",
        }
    }

    /// Accepted evidence outranks a later duplicate skip of the same text.
    pub fn rank(self) -> u8 {
        match self {
            Self::Accepted | Self::Extracted | Self::Kept => 2,
            Self::Rejected => 1,
            Self::Skipped | Self::Dropped => 0,
        }
    }

    fn parse(value: &str) -> Self {
        match value {
            "kept" => Self::Kept,
            "dropped" => Self::Dropped,
            "extracted" => Self::Extracted,
            "skipped" => Self::Skipped,
            "accepted" => Self::Accepted,
            "rejected" => Self::Rejected,
            other => panic!("unknown trace outcome {other}"),
        }
    }
}

/// How the text relates to the cited tool output.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum TraceRelation {
    Supported,
    Contradicted,
    Insufficient,
    NotApplicable,
}

impl TraceRelation {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Supported => "supported",
            Self::Contradicted => "contradicted",
            Self::Insufficient => "insufficient",
            Self::NotApplicable => "not_applicable",
        }
    }

    fn parse(value: &str) -> Self {
        match value {
            "supported" => Self::Supported,
            "contradicted" => Self::Contradicted,
            "insufficient" => Self::Insufficient,
            "not_applicable" => Self::NotApplicable,
            other => panic!("unknown trace relation {other}"),
        }
    }
}

/// Closed set of reasons a handoff diagnostic can carry.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum TraceReason {
    LexicalPass,
    Polarity,
    Order,
    Residue,
    Unanchored,
    LowOverlap,
    EmptySupport,
    Hedge,
    SpeechAct,
    NextAction,
    Duplicate,
    NotVerbatim,
    Overlong,
    EmptyNote,
    NotFailing,
    Retract,
    RetractMiss,
    ObservedReality,
    Validation,
    Ungrounded,
    NoSpeechAct,
    OpenHypothesis,
    Projector,
    NoEvidence,
    MissingEvidence,
    NotANote,
    NoTask,
    NoShellEvidence,
    SupportMismatch,
    ObservedForbidden,
    Question,
    UpdateMiss,
    Truncated,
    IncompleteEvidence,
}

impl TraceReason {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::LexicalPass => "lexical_pass",
            Self::Polarity => "polarity",
            Self::Order => "order",
            Self::Residue => "residue",
            Self::Unanchored => "unanchored",
            Self::LowOverlap => "low_overlap",
            Self::EmptySupport => "empty_support",
            Self::Hedge => "hedge",
            Self::SpeechAct => "speech_act",
            Self::NextAction => "next_action",
            Self::Duplicate => "duplicate",
            Self::NotVerbatim => "not_verbatim",
            Self::Overlong => "overlong",
            Self::EmptyNote => "empty_note",
            Self::NotFailing => "not_failing",
            Self::Retract => "retract",
            Self::RetractMiss => "retract_miss",
            Self::ObservedReality => "observed_reality",
            Self::Validation => "validation",
            Self::Ungrounded => "ungrounded",
            Self::NoSpeechAct => "no_speech_act",
            Self::OpenHypothesis => "open_hypothesis",
            Self::Projector => "projector",
            Self::NoEvidence => "no_evidence",
            Self::MissingEvidence => "missing_evidence",
            Self::NotANote => "not_a_note",
            Self::NoTask => "no_task",
            Self::NoShellEvidence => "no_shell_evidence",
            Self::SupportMismatch => "support_mismatch",
            Self::ObservedForbidden => "observed_forbidden",
            Self::Question => "question",
            Self::UpdateMiss => "update_miss",
            Self::Truncated => "truncated",
            Self::IncompleteEvidence => "incomplete_evidence",
        }
    }

    fn parse(value: &str) -> Self {
        match value {
            "lexical_pass" => Self::LexicalPass,
            "polarity" => Self::Polarity,
            "order" => Self::Order,
            "residue" => Self::Residue,
            "unanchored" => Self::Unanchored,
            "low_overlap" => Self::LowOverlap,
            "empty_support" => Self::EmptySupport,
            "hedge" => Self::Hedge,
            "speech_act" => Self::SpeechAct,
            "next_action" => Self::NextAction,
            "duplicate" => Self::Duplicate,
            "not_verbatim" => Self::NotVerbatim,
            "overlong" => Self::Overlong,
            "empty_note" => Self::EmptyNote,
            "not_failing" => Self::NotFailing,
            "retract" => Self::Retract,
            "retract_miss" => Self::RetractMiss,
            "observed_reality" => Self::ObservedReality,
            "validation" => Self::Validation,
            "ungrounded" => Self::Ungrounded,
            "no_speech_act" => Self::NoSpeechAct,
            "open_hypothesis" => Self::OpenHypothesis,
            "projector" => Self::Projector,
            "no_evidence" => Self::NoEvidence,
            "missing_evidence" => Self::MissingEvidence,
            "not_a_note" => Self::NotANote,
            "no_task" => Self::NoTask,
            "no_shell_evidence" => Self::NoShellEvidence,
            "support_mismatch" => Self::SupportMismatch,
            "observed_forbidden" => Self::ObservedForbidden,
            "question" => Self::Question,
            "update_miss" => Self::UpdateMiss,
            "truncated" => Self::Truncated,
            "incomplete_evidence" => Self::IncompleteEvidence,
            other => panic!("unknown trace reason {other}"),
        }
    }
}

/// One deterministic decision. Recording this does not admit or reject a claim.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct DecisionTrace {
    pub stage: TraceStage,
    pub text: String,
    pub outcome: TraceOutcome,
    pub reason: TraceReason,
    pub relation: TraceRelation,
    /// The shell event this decision was checked against, when there is one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub support_event_id: Option<String>,
}

/// How many diagnostic rows one handoff report will carry.
const MAX_DIAGNOSTICS: usize = 256;
/// Longest clause text stored on one diagnostic row.
const MAX_DIAGNOSTIC_CHARS: usize = 500;

#[derive(Debug, Default, serde::Serialize)]
pub struct HandoffReport {
    pub accepted: Vec<Value>,
    pub rejected: Vec<Value>,
    pub skipped: Vec<Value>,
    /// Clause and gate reasons. Empty on a handoff that found no notes.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub diagnostics: Vec<DecisionTrace>,
    /// True when further clause rows were dropped to keep the report bounded.
    #[serde(default, skip_serializing_if = "is_false")]
    pub diagnostics_truncated: bool,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub verification_calls: u32,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub prompt_tokens: u32,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub completion_tokens: u32,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub verification_latency_ms: u64,
}

fn is_zero<T: Default + PartialEq>(value: &T) -> bool {
    *value == T::default()
}

fn is_false(value: &bool) -> bool {
    !*value
}

/// One coding-agent observation, already given an id by the daemon.
pub struct Observation {
    pub kind: ObserveKind,
    pub session: String,
    pub command: Option<String>,
    pub cwd: Option<String>,
    pub exit_code: Option<i64>,
    pub output: Option<String>,
    pub text: Option<String>,
    pub support_event_id: Option<String>,
    pub replaces_text: Option<String>,
    pub id: String,
    pub timestamp_ms: u64,
}

pub fn observation_event(obs: Observation) -> Result<RawEvent, String> {
    let session = obs.session.trim().to_string();
    let payload = match obs.kind {
        ObserveKind::Tool => {
            let command = obs
                .command
                .as_deref()
                .map(str::trim)
                .filter(|command| !command.is_empty())
                .ok_or_else(|| "a tool observation needs a command".to_string())?;
            let exit_code = obs
                .exit_code
                .ok_or_else(|| "a tool observation needs an exit code".to_string())?;
            json!({
                "command": command,
                "exit_code": exit_code,
                "cwd": obs.cwd.unwrap_or_default(),
                "session": session,
                "output": truncate_output(obs.output.as_deref().unwrap_or("")),
            })
        }
        ObserveKind::Conclusion
        | ObserveKind::User
        | ObserveKind::Retract
        | ObserveKind::Update => {
            let text = obs
                .text
                .as_deref()
                .map(str::trim)
                .filter(|text| !text.is_empty())
                .ok_or_else(|| "an observation note needs text".to_string())?;
            let mut payload = json!({
                "text": text,
                "session": session,
            });
            match obs.kind {
                ObserveKind::Conclusion => {
                    payload["role"] = json!("conclusion");
                    payload["speaker"] = json!("agent");
                }
                ObserveKind::User => {
                    payload["speaker"] = json!("user");
                }
                ObserveKind::Retract => {
                    payload["role"] = json!("retract");
                    payload["speaker"] = json!("agent");
                }
                ObserveKind::Update => {
                    let replaces = obs
                        .replaces_text
                        .as_deref()
                        .map(str::trim)
                        .filter(|text| !text.is_empty())
                        .ok_or_else(|| "an update needs the claim text it replaces".to_string())?;
                    payload["role"] = json!("update");
                    payload["speaker"] = json!("agent");
                    payload["replaces_text"] = json!(replaces);
                }
                ObserveKind::Tool => unreachable!(),
            }
            if let Some(support) = obs
                .support_event_id
                .as_deref()
                .map(str::trim)
                .filter(|id| !id.is_empty())
            {
                payload["support_event_id"] = json!(support);
            }
            payload
        }
    };
    let source = if obs.kind == ObserveKind::Tool {
        EventSource::Shell
    } else {
        EventSource::Note
    };
    Ok(RawEvent {
        id: obs.id,
        timestamp_ms: obs.timestamp_ms,
        source,
        payload,
    })
}

/// Admit already-proposed candidates. This is the offline gate: it does not
/// read notes again, so a hand-built candidate list stays under the caller's
/// control.
pub fn admit_candidates(log: &mut Vec<RawEvent>, candidates: Vec<Candidate>) -> HandoffReport {
    sort_log(log);
    let mut report = HandoffReport::default();
    let mut projection = fold(log);
    let mut seen = seed_seen(&projection);
    let mut diagnostics = Vec::new();
    for candidate in candidates {
        accept_or_record(
            log,
            &candidate,
            &mut projection,
            &mut seen,
            &mut report,
            &mut diagnostics,
        );
    }
    finish_diagnostics(&mut report, diagnostics);
    report
}

/// Quote the log and admit what the gate allows. Safe to run again: a note
/// that already has a claim is left alone, and an identical quote is not
/// inserted twice.
pub fn apply_extraction(log: &mut Vec<RawEvent>) -> HandoffReport {
    apply_extraction_verified(log, &crate::verify::Verification::default())
}

pub fn apply_extraction_verified(
    log: &mut Vec<RawEvent>,
    verification: &crate::verify::Verification,
) -> HandoffReport {
    sort_log(log);
    let original_len = log.len();
    let applied = cited_notes(&log[..original_len]);
    let mut projection = fold(log);
    let mut report = HandoffReport::default();
    let mut diagnostics = Vec::new();
    withdraw_incomplete_realities(log, &mut projection, &mut report, &mut diagnostics);
    withdraw_passed_realities(log, &mut projection, &mut report, &mut diagnostics);
    let mut seen = seed_seen(&projection);

    for index in 0..original_len {
        let event = log[index].clone();
        if event.source != EventSource::Note {
            continue;
        }
        // A claim that cites this note has already been decided. A span the
        // model has not seen yet stays open, even when a sibling span cited
        // the same note. Otherwise a restart before the first verified
        // handoff would keep that span a hypothesis forever.
        if applied.contains(&event.id)
            && model_spans_settled(&event, log, index, &projection, verification)
        {
            continue;
        }
        let text = payload_str(&event, "text").trim().to_string();
        if text.is_empty() {
            trace(
                &mut diagnostics,
                "apply_extraction",
                &text,
                "skipped",
                "empty_note",
                "not_applicable",
            );
            skip(&mut report, &event.id, "empty note");
            continue;
        }
        let role = payload_str(&event, "role");
        if role == "retract" || starts_word(&text.to_lowercase(), "retract") {
            retract_note(
                log,
                &event,
                &text,
                &mut projection,
                &mut report,
                &mut diagnostics,
            );
            continue;
        }
        if role == "update" {
            update_note(
                log,
                &event,
                &text,
                &mut projection,
                &mut seen,
                &mut report,
                &mut diagnostics,
            );
            continue;
        }

        let Some(task_event) = note_task(log, &event) else {
            trace(
                &mut diagnostics,
                "apply_extraction",
                &text,
                "skipped",
                "not_failing",
                "not_applicable",
            );
            skip(
                &mut report,
                &event.id,
                "session has no command that is still failing",
            );
            continue;
        };
        let task = task_for(task_event);
        let support = support_event(log, &event, index).cloned();
        let cited = shell_id(support.as_ref());
        let drafts = drafts_for_note(&event, &text, support.as_ref(), &task, &mut diagnostics);
        if drafts.is_empty() {
            let reason_text = skip_reason(&text, support.as_ref());
            let code = note_skip_code(&text, support.as_ref(), &reason_text);
            let evidence_reason = matches!(
                code,
                "lexical_pass"
                    | "polarity"
                    | "order"
                    | "residue"
                    | "unanchored"
                    | "low_overlap"
                    | "empty_support"
                    | "incomplete_evidence"
            );
            trace_cited(
                &mut diagnostics,
                "apply_extraction",
                &text,
                "skipped",
                code,
                relation_for_reason(code),
                if evidence_reason { cited } else { None },
            );
            skip(&mut report, &event.id, &reason_text);
            continue;
        }
        for mut draft in drafts {
            if !draft.source_text.contains(&draft.text) || draft.text.is_empty() {
                trace(
                    &mut diagnostics,
                    "apply_extraction",
                    &draft.text,
                    "skipped",
                    "not_verbatim",
                    "not_applicable",
                );
                skip(
                    &mut report,
                    &event.id,
                    "candidate is not a verbatim span of the note",
                );
                continue;
            }
            if !(1..=MAX_TEXT).contains(&draft.text.chars().count()) {
                trace(
                    &mut diagnostics,
                    "apply_extraction",
                    &draft.text,
                    "skipped",
                    "overlong",
                    "not_applicable",
                );
                skip(
                    &mut report,
                    &event.id,
                    "candidate text is empty or longer than 500 characters",
                );
                continue;
            }
            if draft.kind == "reality" {
                let evidence = judgment_evidence(&draft, log);
                let judgment = crate::verify::judge_span(
                    &draft.text,
                    &evidence,
                    verification.verdict_for(&draft.text),
                    draft.primary,
                );
                if judgment.label != crate::verify::Label::Supported {
                    if judgment.route == "semantic_failed" {
                        // Keep the wording, but do not cite the note. A later
                        // verified handoff can still admit the span. A real
                        // insufficient verdict cites the note and stays put.
                        let mut open = draft.clone();
                        open.evidence_ids.retain(|id| id != &event.id);
                        remember_unverified(
                            log,
                            &open,
                            &mut projection,
                            &mut report,
                            &mut diagnostics,
                            judgment.route,
                        );
                        continue;
                    }
                    remember_unverified(
                        log,
                        &draft,
                        &mut projection,
                        &mut report,
                        &mut diagnostics,
                        judgment.route,
                    );
                    continue;
                }
                draft.verified = true;
                trace_cited(
                    &mut diagnostics,
                    "apply_extraction",
                    &draft.text,
                    "extracted",
                    "lexical_pass",
                    "supported",
                    cited,
                );
            } else {
                trace(
                    &mut diagnostics,
                    "apply_extraction",
                    &draft.text,
                    "extracted",
                    draft_reason(&draft),
                    "not_applicable",
                );
            }
            let draft = demote_if_conflict(
                log,
                draft,
                &mut projection,
                &mut seen,
                &mut report,
                &mut diagnostics,
            );
            if draft.verified && draft.kind == "reality" {
                close_open_hypothesis(log, &draft, &mut projection, &mut report, &mut diagnostics);
            }
            accept_or_record(
                log,
                &draft.candidate(),
                &mut projection,
                &mut seen,
                &mut report,
                &mut diagnostics,
            );
        }
    }
    finish_diagnostics(&mut report, diagnostics);
    report
}

/// Read the daemon log, admit new claims, and rebuild the projection.
///
/// This holds the caller's SQLite connection. Shadow classification is not
/// invoked here; [`crate::shadow::run_shadow`] takes no connection and must
/// run before the writer lock is taken.
pub fn run_handoff(conn: &Connection) -> rusqlite::Result<HandoffReport> {
    run_handoff_with(conn, &crate::verify::Verification::default())
}

pub fn run_handoff_with(
    conn: &Connection,
    verification: &crate::verify::Verification,
) -> rusqlite::Result<HandoffReport> {
    let mut events = store::db::get_handoff_events(conn)?;
    if !events.iter().any(|event| event.source == EventSource::Note) {
        return Ok(HandoffReport::default());
    }
    let before: BTreeSet<String> = events.iter().map(|event| event.id.clone()).collect();
    let mut report = apply_extraction_verified(&mut events, verification);
    let (calls, prompt, completion, latency) = verification.usage();
    report.verification_calls = calls;
    report.prompt_tokens = prompt;
    report.completion_tokens = completion;
    report.verification_latency_ms = latency;
    let mut added = false;
    for event in events {
        if before.contains(&event.id) {
            continue;
        }
        let processed = ProcessedEvent::new(event, 1.0);
        store::db::insert_claim_event(conn, &processed)?;
        added = true;
    }
    if added {
        memory::project::rebuild(conn)?;
    }
    Ok(report)
}

/// Reality claims the deterministic router cannot prove. Classify these before
/// taking the SQLite writer.
pub fn semantic_requests(events: &[RawEvent]) -> Vec<crate::verify::SemanticRequest> {
    let projection = fold(events);
    let mut diagnostics = Vec::new();
    let mut requests = Vec::new();
    for (index, event) in events.iter().enumerate() {
        if event.source != EventSource::Note {
            continue;
        }
        let text = payload_str(event, "text");
        let Some(task_event) = note_task(events, event) else {
            continue;
        };
        let task = task_for(task_event);
        let support = support_event(events, event, index);
        for draft in drafts_for_note(event, &text, support, &task, &mut diagnostics) {
            if draft.kind != "reality" {
                continue;
            }
            let evidence = judgment_evidence(&draft, events);
            if !crate::verify::needs_model_span(&draft.text, &evidence, draft.primary) {
                continue;
            }
            if decision_stands(&projection, &draft, events) {
                continue;
            }
            requests.push(crate::verify::SemanticRequest {
                claim: draft.text,
                evidence,
            });
        }
    }
    requests
}

/// A current decision whose cited tool output has not changed does not need
/// another model call. An open placeholder hypothesis still does.
fn decision_stands(projection: &Projection, draft: &Draft, events: &[RawEvent]) -> bool {
    let wanted = collapse(&draft.text);
    let Some(claim) = projection.claims.iter().find(|claim| {
        claim.status == ClaimStatus::Current
            && claim.origin == ClaimOrigin::Agent
            && collapse(&claim.text) == wanted
    }) else {
        return false;
    };
    let open_placeholder = claim.confidence == ClaimConfidence::Hypothesis
        && claim.evidence_ids.iter().all(|id| {
            event_by_id(events, id).is_none_or(|event| event.source != EventSource::Note)
        });
    if open_placeholder {
        return false;
    }
    evidence_unchanged(claim, events)
}

fn evidence_unchanged(claim: &Claim, events: &[RawEvent]) -> bool {
    let mut commands = BTreeSet::new();
    let mut cited_outputs = BTreeSet::new();
    for id in &claim.evidence_ids {
        let Some(event) = event_by_id(events, id) else {
            continue;
        };
        if event.source != EventSource::Shell {
            continue;
        }
        commands.insert((payload_str(event, "cwd"), payload_str(event, "command")));
        cited_outputs.insert(payload_str(event, "output"));
    }
    if commands.is_empty() {
        return false;
    }
    events
        .iter()
        .filter(|event| event.source == EventSource::Shell)
        .all(|event| {
            let key = (payload_str(event, "cwd"), payload_str(event, "command"));
            if !commands.contains(&key) {
                return true;
            }
            let output = payload_str(event, "output");
            output.trim().is_empty() || cited_outputs.contains(&output)
        })
}

/// Drop model verdicts whose tool output changed while the request was in flight.
pub fn drop_stale(
    before: &[RawEvent],
    after: &[RawEvent],
    mut verification: crate::verify::Verification,
) -> crate::verify::Verification {
    let later: std::collections::BTreeMap<String, String> = semantic_requests(after)
        .into_iter()
        .map(|request| (request.claim, request.evidence))
        .collect();
    for request in semantic_requests(before) {
        if later.get(&request.claim) != Some(&request.evidence) {
            verification.verdicts.remove(&request.claim);
        }
    }
    verification
}

fn accept_or_record(
    log: &mut Vec<RawEvent>,
    candidate: &Candidate,
    projection: &mut Projection,
    seen: &mut Vec<(String, String)>,
    report: &mut HandoffReport,
    diagnostics: &mut Vec<DecisionTrace>,
) {
    let cited = reality_support_id(candidate, log).map(str::to_string);
    match admit(candidate, projection, seen, log) {
        Ok(event) => {
            seen.push((
                candidate.kind.clone(),
                collapse(&candidate.text).to_lowercase(),
            ));
            push_event(log, event, format!("c2_{}", candidate.claim_id));
            *projection = fold(log);
            trace_cited(
                diagnostics,
                "admit",
                &candidate.text,
                "accepted",
                admission_reason(candidate, log),
                if candidate.kind == "reality" {
                    "supported"
                } else {
                    "not_applicable"
                },
                cited.as_deref(),
            );
            report.accepted.push(json!({
                "claim_id": candidate.claim_id,
                "kind": candidate.kind,
                "confidence": candidate.confidence,
                "origin": candidate.origin,
                "text": candidate.text,
                "evidence_ids": candidate.evidence_ids,
            }));
        }
        Err(error) if error.message.contains("duplicate") => {
            trace_cited(
                diagnostics,
                "admit",
                &candidate.text,
                "skipped",
                "duplicate",
                "not_applicable",
                cited.as_deref(),
            );
            skip(report, &candidate.claim_id, &error.message);
        }
        Err(error) => {
            trace_cited(
                diagnostics,
                "admit",
                &candidate.text,
                "rejected",
                error.reason,
                relation_for_reason(error.reason),
                cited.as_deref(),
            );
            report.rejected.push(json!({
                "claim_id": candidate.claim_id,
                "reason": error.message,
            }));
        }
    }
}

fn retract_note(
    log: &mut Vec<RawEvent>,
    note: &RawEvent,
    text: &str,
    projection: &mut Projection,
    report: &mut HandoffReport,
    diagnostics: &mut Vec<DecisionTrace>,
) {
    let task_id = note_task(log, note).map(|event| task_id_for_subject(&task_for(event)));
    let Some(target) = longest_quoted_claim(projection, text, task_id.as_deref()) else {
        trace(
            diagnostics,
            "apply_extraction",
            text,
            "skipped",
            "retract_miss",
            "not_applicable",
        );
        skip(report, &note.id, "retract does not quote a current claim");
        return;
    };
    if target.origin == ClaimOrigin::Projector || target.confidence == ClaimConfidence::Observed {
        trace(
            diagnostics,
            "apply_extraction",
            text,
            "skipped",
            "observed_reality",
            "not_applicable",
        );
        skip(report, &note.id, "cannot retract an observed reality");
        return;
    }
    let origin = if target.origin == ClaimOrigin::User {
        ClaimOrigin::User
    } else {
        ClaimOrigin::Agent
    };
    let event = ClaimEvent {
        op: ClaimOp::Supersede,
        claim_id: format!("retract_{}", note.id),
        task_id: target.task_id.clone(),
        kind: None,
        subject: None,
        text: None,
        confidence: None,
        origin,
        outcome: None,
        artifact_refs: Vec::new(),
        evidence_ids: vec![note.id.clone()],
        supersedes: Some(target.id.clone()),
    };
    if let Err(err) = validate(origin, &event)
        .map_err(|err| err.to_string())
        .and_then(|_| {
            validate_against_projection(origin, &event, projection).map_err(|err| err.to_string())
        })
    {
        trace(
            diagnostics,
            "admit",
            text,
            "rejected",
            "validation",
            "not_applicable",
        );
        skip(report, &note.id, &err);
        return;
    }
    let target_id = target.id.clone();
    push_event(log, event, format!("c2_retract_{}", note.id));
    *projection = fold(log);
    trace(
        diagnostics,
        "admit",
        text,
        "accepted",
        "retract",
        "not_applicable",
    );
    report.accepted.push(json!({
        "claim_id": format!("retract_{}", note.id),
        "kind": "retract",
        "text": target_id,
        "evidence_ids": [note.id],
    }));
}

fn update_note(
    log: &mut Vec<RawEvent>,
    note: &RawEvent,
    text: &str,
    projection: &mut Projection,
    seen: &mut Vec<(String, String)>,
    report: &mut HandoffReport,
    diagnostics: &mut Vec<DecisionTrace>,
) {
    let replaces = payload_str(note, "replaces_text");
    let Some(target) = current_with_text(projection, &replaces) else {
        trace(
            diagnostics,
            "admit",
            text,
            "skipped",
            "update_miss",
            "not_applicable",
        );
        skip(report, &note.id, "update does not name a current claim");
        return;
    };
    if target.origin == ClaimOrigin::Projector || target.confidence == ClaimConfidence::Observed {
        trace(
            diagnostics,
            "admit",
            text,
            "skipped",
            "observed_reality",
            "not_applicable",
        );
        skip(report, &note.id, "cannot retract an observed reality");
        return;
    }
    let Some(task_event) = note_task(log, note) else {
        trace(
            diagnostics,
            "admit",
            text,
            "skipped",
            "not_failing",
            "not_applicable",
        );
        skip(
            report,
            &note.id,
            "session has no command that is still failing",
        );
        return;
    };
    let task = task_for(task_event);
    let support = support_by_id(log, note);
    let mut forced = note.clone();
    if let Some(object) = forced.payload.as_object_mut() {
        object.insert("role".into(), json!("conclusion"));
    }
    let drafts = natural_drafts(&forced, text, support, &task, diagnostics);
    if drafts.is_empty() {
        trace(
            diagnostics,
            "apply_extraction",
            text,
            "skipped",
            "ungrounded",
            "insufficient",
        );
        skip(report, &note.id, "update is not a grounded claim");
        return;
    }
    let mut admitted = Vec::new();
    let mut scratch_seen = seen.clone();
    for draft in &drafts {
        match admit(&draft.candidate(), projection, &scratch_seen, log) {
            Ok(_) => {
                scratch_seen.push((draft.kind.clone(), collapse(&draft.text).to_lowercase()));
                admitted.push(draft.clone());
            }
            Err(error) => {
                trace_cited(
                    diagnostics,
                    "apply_extraction",
                    &draft.text,
                    "skipped",
                    error.reason,
                    relation_for_reason(error.reason),
                    if draft.kind == "reality" {
                        shell_id(support)
                    } else {
                        None
                    },
                );
                skip(report, &note.id, &error.message);
                return;
            }
        }
    }
    let origin = if target.origin == ClaimOrigin::User {
        ClaimOrigin::User
    } else {
        ClaimOrigin::Agent
    };
    let retract = ClaimEvent {
        op: ClaimOp::Supersede,
        claim_id: format!("retract_{}", note.id),
        task_id: target.task_id.clone(),
        kind: None,
        subject: None,
        text: None,
        confidence: None,
        origin,
        outcome: None,
        artifact_refs: Vec::new(),
        evidence_ids: vec![note.id.clone()],
        supersedes: Some(target.id.clone()),
    };
    if let Err(err) = validate(origin, &retract)
        .map_err(|err| err.to_string())
        .and_then(|_| {
            validate_against_projection(origin, &retract, projection).map_err(|err| err.to_string())
        })
    {
        trace(
            diagnostics,
            "admit",
            text,
            "rejected",
            "validation",
            "not_applicable",
        );
        skip(report, &note.id, &err);
        return;
    }
    push_event(log, retract, format!("c2_retract_{}", note.id));
    *projection = fold(log);
    for draft in admitted {
        accept_or_record(
            log,
            &draft.candidate(),
            projection,
            seen,
            report,
            diagnostics,
        );
    }
}

struct AdmitError {
    reason: &'static str,
    message: String,
}

fn gate(reason: &'static str, message: impl Into<String>) -> AdmitError {
    AdmitError {
        reason,
        message: message.into(),
    }
}

fn admit(
    candidate: &Candidate,
    projection: &Projection,
    seen: &[(String, String)],
    events: &[RawEvent],
) -> Result<ClaimEvent, AdmitError> {
    let origin = ClaimOrigin::parse(&candidate.origin)
        .ok_or_else(|| gate("validation", format!("unknown origin {}", candidate.origin)))?;
    if origin == ClaimOrigin::Projector {
        return Err(gate(
            "projector",
            "projector claims are derived from the log, not extracted",
        ));
    }
    let kind = ClaimKind::parse(&candidate.kind)
        .ok_or_else(|| gate("validation", format!("unknown kind {}", candidate.kind)))?;
    let confidence = ClaimConfidence::parse(&candidate.confidence).ok_or_else(|| {
        gate(
            "validation",
            format!("unknown confidence {}", candidate.confidence),
        )
    })?;
    let text = candidate.text.trim();
    if candidate.evidence_ids.is_empty() {
        return Err(gate("no_evidence", "claim has no evidence id"));
    }
    for id in &candidate.evidence_ids {
        if event_by_id(events, id).is_none() {
            return Err(gate(
                "missing_evidence",
                format!("evidence id {id} is not in the event log"),
            ));
        }
    }
    let note = event_by_id(events, &candidate.evidence_ids[0])
        .filter(|event| event.source == EventSource::Note)
        .ok_or_else(|| gate("not_a_note", "first evidence id is not a note"))?;
    let note_text = payload_str(note, "text");
    if text.is_empty() || !note_text.contains(text) || candidate.source_text != note_text {
        return Err(gate(
            "not_verbatim",
            "claim text is not a verbatim span of the source note",
        ));
    }
    if candidate.task_subject.trim().is_empty() {
        return Err(gate("no_task", "claim has no task subject"));
    }
    if !failing_subjects(events).contains(candidate.task_subject.trim()) {
        return Err(gate(
            "not_failing",
            "claim is not attached to a command that is still failing",
        ));
    }
    let key = (candidate.kind.clone(), collapse(text).to_lowercase());
    if seen.iter().any(|item| item == &key) {
        return Err(gate("duplicate", "duplicate of a claim already admitted"));
    }
    if kind == ClaimKind::Reality {
        let support_event = candidate.evidence_ids.iter().find_map(|id| {
            event_by_id(events, id).filter(|event| event.source == EventSource::Shell)
        });
        let Some(support_event) = support_event else {
            return Err(gate(
                "no_shell_evidence",
                "inferred reality does not cite a shell event",
            ));
        };
        let output = payload_str(support_event, "output");
        if candidate
            .support_text
            .as_deref()
            .is_some_and(|support| support != output)
        {
            return Err(gate(
                "support_mismatch",
                "support text does not match the cited shell output",
            ));
        }
        if support_is_incomplete(&output) || output.trim().is_empty() {
            return Err(gate(
                "incomplete_evidence",
                "tool output is missing or truncated",
            ));
        }
        if !candidate.verified {
            let (reason, relation) = relation_decision(text, &output);
            if relation != EvidenceRelation::Supported {
                return Err(gate(reason, evidence_skip_reason(relation)));
            }
        }
    }
    if confidence == ClaimConfidence::Observed {
        return Err(gate(
            "observed_forbidden",
            "an extracted claim cannot be marked observed",
        ));
    }
    let subject = if kind == ClaimKind::NextAction {
        if candidate.subject.as_deref() != Some(FRONTIER_SUBJECT) {
            return Err(gate(
                "validation",
                "a next action must use the frontier subject",
            ));
        }
        FRONTIER_SUBJECT.to_string()
    } else {
        candidate
            .subject
            .clone()
            .filter(|subject| !subject.is_empty())
            .unwrap_or_else(|| candidate.claim_id.clone())
    };
    let event = ClaimEvent {
        op: ClaimOp::Assert,
        claim_id: candidate.claim_id.clone(),
        task_id: task_id_for_subject(&candidate.task_subject),
        kind: Some(kind),
        subject: Some(subject),
        text: Some(text.to_string()),
        confidence: Some(confidence),
        origin,
        outcome: None,
        artifact_refs: Vec::new(),
        evidence_ids: candidate.evidence_ids.clone(),
        supersedes: None,
    };
    validate(origin, &event).map_err(|err| gate("validation", err.to_string()))?;
    validate_against_projection(origin, &event, projection)
        .map_err(|err| gate("validation", err.to_string()))?;
    Ok(event)
}

fn drafts_for_note(
    note: &RawEvent,
    text: &str,
    support: Option<&RawEvent>,
    task: &str,
    diagnostics: &mut Vec<DecisionTrace>,
) -> Vec<Draft> {
    // An agent conclusion that uses the word is still an agent claim.
    // Speaker metadata decides authorship.
    if has_word(text, "constraint") && payload_str(note, "speaker") != "agent" {
        let mut drafts = Vec::new();
        for (index, sentence) in sentences(text).into_iter().enumerate() {
            if normative(sentence) {
                drafts.push(speech_draft(
                    note,
                    sentence,
                    task,
                    "constraint",
                    "user",
                    "stated",
                    &suffix_for(index),
                    None,
                    None,
                ));
            }
        }
        return drafts;
    }
    if starts_word(&text.to_lowercase(), "decision") {
        return vec![speech_draft(
            note, text, task, "decision", "agent", "inferred", "", None, None,
        )];
    }
    if contains_phrase(&text.to_lowercase(), "ruled out")
        || has_word(&text.to_lowercase(), "rejected")
    {
        return vec![speech_draft(
            note,
            text,
            task,
            "ruled_out",
            "agent",
            "inferred",
            "",
            None,
            None,
        )];
    }
    if starts_phrase(&text.to_lowercase(), "next step") {
        return vec![speech_draft(
            note,
            text,
            task,
            "next_action",
            "agent",
            "inferred",
            "",
            Some(FRONTIER_SUBJECT.to_string()),
            None,
        )];
    }
    if contains_phrase(&text.to_lowercase(), "out of scope") {
        return vec![speech_draft(
            note,
            text,
            task,
            "unknown",
            "agent",
            "hypothesis",
            "",
            None,
            None,
        )];
    }
    let lower = text.to_lowercase();
    if starts_phrase(&lower, "first suspect")
        || starts_phrase(&lower, "next suspect")
        || starts_word(&lower, "idea")
    {
        return Vec::new();
    }
    if payload_str(note, "speaker") == "user" {
        let drafts = user_constraints(note, text, task);
        if !drafts.is_empty() {
            return drafts;
        }
    }
    if payload_str(note, "role") == "conclusion" {
        return natural_drafts(note, text, support, task, diagnostics);
    }
    if is_source_read(support)
        && let Some(output) = support.map(|event| payload_str(event, "output"))
    {
        let drafts = span_drafts(note, text, &output, task, support, diagnostics);
        if !drafts.is_empty() {
            return drafts;
        }
    }
    Vec::new()
}

fn user_constraints(note: &RawEvent, text: &str, task: &str) -> Vec<Draft> {
    let mut drafts = Vec::new();
    for (index, sentence) in sentences(text).into_iter().enumerate() {
        if user_requirement(sentence) {
            drafts.push(speech_draft(
                note,
                sentence,
                task,
                "constraint",
                "user",
                "stated",
                &suffix_for(index),
                None,
                None,
            ));
        }
    }
    drafts
}

fn natural_drafts(
    note: &RawEvent,
    text: &str,
    support: Option<&RawEvent>,
    task: &str,
    diagnostics: &mut Vec<DecisionTrace>,
) -> Vec<Draft> {
    let output = support
        .filter(|event| event.source == EventSource::Shell)
        .map(|event| payload_str(event, "output"))
        .unwrap_or_default();
    let mut drafts = Vec::new();
    for (index, sentence) in sentences(text).into_iter().enumerate() {
        if sentence.trim().ends_with('?') {
            trace(
                diagnostics,
                "apply_extraction",
                sentence,
                "skipped",
                "question",
                "not_applicable",
            );
            continue;
        }
        if next_action(sentence) {
            drafts.push(speech_draft(
                note,
                sentence,
                task,
                "next_action",
                "agent",
                "inferred",
                &suffix_for(index),
                Some(FRONTIER_SUBJECT.to_string()),
                None,
            ));
            continue;
        }
        let _lexical = kept_texts(sentence, &output, shell_id(support), diagnostics);
        for (span_index, span) in verified_spans(sentence).into_iter().enumerate() {
            let Some(kind) = classify_span(&span) else {
                continue;
            };
            let suffix = span_suffix(index, span_index);
            let mut draft = match kind {
                Natural::Hypothesis => speech_draft(
                    note,
                    &span,
                    task,
                    "unknown",
                    "agent",
                    "hypothesis",
                    &suffix,
                    None,
                    None,
                ),
                Natural::NextAction => continue,
                Natural::RuledOut => speech_draft(
                    note,
                    &span,
                    task,
                    "ruled_out",
                    "agent",
                    "inferred",
                    &suffix,
                    None,
                    support.filter(|event| event.source == EventSource::Shell),
                ),
                Natural::Reality => speech_draft(
                    note,
                    &span,
                    task,
                    "reality",
                    "agent",
                    "inferred",
                    &suffix,
                    None,
                    support.filter(|event| event.source == EventSource::Shell),
                ),
            };
            draft.primary = span_index == 0;
            drafts.push(draft);
        }
    }
    drafts
}

fn span_drafts(
    note: &RawEvent,
    text: &str,
    output: &str,
    task: &str,
    support: Option<&RawEvent>,
    diagnostics: &mut Vec<DecisionTrace>,
) -> Vec<Draft> {
    let mut drafts = Vec::new();
    for (index, sentence) in sentences(text).into_iter().enumerate() {
        let _lexical = kept_texts(sentence, output, shell_id(support), diagnostics);
        for (span_index, span) in verified_spans(sentence).into_iter().enumerate() {
            let Some(kind) = classify_span(&span) else {
                continue;
            };
            if matches!(kind, Natural::Hypothesis | Natural::NextAction) {
                continue;
            }
            let (claim_kind, confidence) = match kind {
                Natural::RuledOut => ("ruled_out", "inferred"),
                Natural::Reality => ("reality", "inferred"),
                Natural::Hypothesis | Natural::NextAction => continue,
            };
            let mut draft = speech_draft(
                note,
                &span,
                task,
                claim_kind,
                "agent",
                confidence,
                &span_suffix(index, span_index),
                None,
                support,
            );
            draft.primary = span_index == 0;
            drafts.push(draft);
        }
    }
    drafts
}

enum Natural {
    Hypothesis,
    NextAction,
    RuledOut,
    Reality,
}

fn classify_span(span: &str) -> Option<Natural> {
    if hedge(span) {
        return Some(Natural::Hypothesis);
    }
    if next_action(span) {
        return Some(Natural::NextAction);
    }
    let lower = span.to_lowercase();
    if lower.contains("not the cause")
        || lower.contains("isn't the cause")
        || lower.contains("is not the cause")
        || lower.contains("not involved")
        || lower.contains("not the problem")
    {
        return Some(Natural::RuledOut);
    }
    Some(Natural::Reality)
}

#[allow(clippy::too_many_arguments)]
fn speech_draft(
    note: &RawEvent,
    text: &str,
    task: &str,
    kind: &str,
    origin: &str,
    confidence: &str,
    suffix: &str,
    subject: Option<String>,
    support: Option<&RawEvent>,
) -> Draft {
    let mut evidence_ids = vec![note.id.clone()];
    let mut support_text = None;
    if let Some(support) = support {
        if support.id != note.id {
            evidence_ids.push(support.id.clone());
        }
        support_text = Some(payload_str(support, "output"));
    }
    Draft {
        claim_id: format!("{}{suffix}", note.id),
        kind: kind.to_string(),
        origin: origin.to_string(),
        confidence: confidence.to_string(),
        text: text.trim().to_string(),
        subject,
        evidence_ids,
        source_text: payload_str(note, "text"),
        support_text,
        task_subject: task.to_string(),
        verified: false,
        primary: true,
    }
}

fn note_task<'a>(events: &'a [RawEvent], note: &RawEvent) -> Option<&'a RawEvent> {
    let session = payload_str(note, "session");
    if let Some(support) =
        support_by_id(events, note).filter(|event| event.source == EventSource::Shell)
        && payload_str(support, "session") == session
        && let Some(task_event) =
            failing_in_directory(events, &session, &payload_str(support, "cwd"))
    {
        return Some(task_event);
    }
    if !open_sessions(events).contains(&session) {
        return None;
    }
    failing_command(events, Some(&session))
}

fn skip_reason(text: &str, support: Option<&RawEvent>) -> String {
    let lower = text.to_lowercase();
    if starts_phrase(&lower, "first suspect")
        || starts_phrase(&lower, "next suspect")
        || starts_word(&lower, "idea")
    {
        return "open hypothesis; a later note has to close it before it is current".into();
    }
    if let Some(support) = support.filter(|event| event.source == EventSource::Shell) {
        let output = payload_str(support, "output");
        let mut contradicted = false;
        let mut insufficient = false;
        for sentence in sentences(text) {
            if sentence.trim().ends_with('?') || hedge(sentence) || next_action(sentence) {
                continue;
            }
            match evidence_relation(sentence, &output) {
                EvidenceRelation::Contradicted => contradicted = true,
                EvidenceRelation::Insufficient => insufficient = true,
                EvidenceRelation::Supported => {}
            }
        }
        if contradicted {
            return evidence_skip_reason(EvidenceRelation::Contradicted).into();
        }
        if insufficient && content_overlap(text, &output) >= MIN_OVERLAP {
            return evidence_skip_reason(EvidenceRelation::Insufficient).into();
        }
    }
    if is_source_read(support) {
        return "note follows a file read but is not grounded in that output".into();
    }
    "no load-bearing speech act".into()
}

fn is_source_read(event: Option<&RawEvent>) -> bool {
    let Some(event) = event else {
        return false;
    };
    if event.source != EventSource::Shell {
        return false;
    }
    let command = collapse(&payload_str(event, "command")).to_lowercase();
    starts_word(&command, "sed") || starts_word(&command, "grep")
}

fn user_requirement(sentence: &str) -> bool {
    if sentence.trim().ends_with('?') {
        return false;
    }
    if normative(sentence) {
        return true;
    }
    has_word(sentence, "keep")
        && (has_word(sentence, "unchanged") || has_word(sentence, "preserve"))
}

fn normative(sentence: &str) -> bool {
    if no_new_dependency(sentence) || do_not_add_dependency(sentence) {
        return true;
    }
    let target = has_word(sentence, "signature")
        || has_word(sentence, "constructor")
        || has_word(sentence, "handle_request")
        || has_word(sentence, "handle_async_request");
    let rule = has_word(sentence, "keep")
        || has_word(sentence, "unchanged")
        || has_word(sentence, "stay")
        || has_word(sentence, "stays")
        || has_word(sentence, "preserve");
    target && rule
}

fn no_new_dependency(sentence: &str) -> bool {
    let words = words(sentence);
    for (index, word) in words.iter().enumerate() {
        if word != "no" {
            continue;
        }
        let Some(next) = words.get(index + 1) else {
            continue;
        };
        if !matches!(next.as_str(), "new" | "extra" | "additional") {
            continue;
        }
        let end = (index + 6).min(words.len());
        if words[index + 2..end]
            .iter()
            .any(|word| word.starts_with("dependenc"))
        {
            return true;
        }
    }
    false
}

fn do_not_add_dependency(sentence: &str) -> bool {
    let lower = sentence.to_lowercase();
    [
        "do not add a dependency",
        "do not add a new dependency",
        "don't add a dependency",
        "don't add a new dependency",
    ]
    .iter()
    .any(|phrase| lower.contains(phrase))
}

fn sentences(text: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let chars: Vec<(usize, char)> = text.char_indices().collect();
    let mut start = 0;
    let mut index = 0;
    while index < chars.len() {
        let (byte, ch) = chars[index];
        if matches!(ch, '.' | '!' | '?') {
            let next = index + 1;
            if next < chars.len() && chars[next].1.is_whitespace() {
                let end = byte + ch.len_utf8();
                let sentence = text[start..end].trim();
                if !sentence.is_empty() {
                    out.push(sentence);
                }
                let mut cursor = next;
                while cursor < chars.len() && chars[cursor].1.is_whitespace() {
                    cursor += 1;
                }
                start = chars
                    .get(cursor)
                    .map(|(byte, _)| *byte)
                    .unwrap_or(text.len());
                index = cursor;
                continue;
            }
        }
        index += 1;
    }
    let tail = text[start..].trim();
    if !tail.is_empty() {
        out.push(tail);
    }
    out
}

fn suffix_for(index: usize) -> String {
    if index == 0 {
        String::new()
    } else {
        char::from(b'b' + (index as u8 - 1).min(24)).to_string()
    }
}

fn span_suffix(sentence_index: usize, span_index: usize) -> String {
    let base = suffix_for(sentence_index);
    if span_index == 0 {
        base
    } else {
        format!("{base}{span_index}")
    }
}

fn shell_state(event: &RawEvent) -> Option<((String, String, String), Option<i64>)> {
    if event.source != EventSource::Shell {
        return None;
    }
    let session = payload_str(event, "session");
    let cwd = payload_str(event, "cwd");
    let command = collapse(&payload_str(event, "command"));
    let code = event.payload.get("exit_code").and_then(Value::as_i64);
    Some(((session, cwd, command), code))
}

fn open_sessions(events: &[RawEvent]) -> BTreeSet<String> {
    let mut latest: BTreeMap<(String, String, String), Option<i64>> = BTreeMap::new();
    for event in events {
        if let Some((key, code)) = shell_state(event) {
            latest.insert(key, code);
        }
    }
    latest
        .into_iter()
        .filter_map(|((session, _, _), code)| code.is_some_and(|code| code != 0).then_some(session))
        .collect()
}

fn failing_command<'a>(events: &'a [RawEvent], session: Option<&str>) -> Option<&'a RawEvent> {
    let mut latest: BTreeMap<(String, String, String), Option<i64>> = BTreeMap::new();
    let mut first: BTreeMap<(String, String, String), usize> = BTreeMap::new();
    for (index, event) in events.iter().enumerate() {
        let Some((key, code)) = shell_state(event) else {
            continue;
        };
        if session.is_some_and(|wanted| key.0 != wanted) {
            continue;
        }
        latest.insert(key.clone(), code);
        first.entry(key).or_insert(index);
    }
    for (index, event) in events.iter().enumerate() {
        let Some((key, _)) = shell_state(event) else {
            continue;
        };
        if session.is_some_and(|wanted| key.0 != wanted) {
            continue;
        }
        let still_failing = latest
            .get(&key)
            .and_then(|code| *code)
            .is_some_and(|code| code != 0);
        if still_failing && first.get(&key) == Some(&index) {
            return Some(event);
        }
    }
    None
}

/// The still-failing command in one directory. Same command text in another
/// directory is a different task.
fn failing_in_directory<'a>(
    events: &'a [RawEvent],
    session: &str,
    cwd: &str,
) -> Option<&'a RawEvent> {
    let mut latest: BTreeMap<String, i64> = BTreeMap::new();
    let mut first: BTreeMap<String, usize> = BTreeMap::new();
    for (index, event) in events.iter().enumerate() {
        if event.source != EventSource::Shell {
            continue;
        }
        if payload_str(event, "session") != session || payload_str(event, "cwd") != cwd {
            continue;
        }
        let Some(code) = event.payload.get("exit_code").and_then(Value::as_i64) else {
            continue;
        };
        let command = collapse(&payload_str(event, "command"));
        latest.insert(command.clone(), code);
        first.entry(command).or_insert(index);
    }
    latest.iter().find_map(|(command, code)| {
        (*code != 0).then(|| &events[*first.get(command).expect("first index")])
    })
}

fn task_for(event: &RawEvent) -> String {
    shell_subject(&payload_str(event, "cwd"), &payload_str(event, "command"))
}

fn support_event<'a>(
    events: &'a [RawEvent],
    note: &RawEvent,
    index: usize,
) -> Option<&'a RawEvent> {
    let support_id = payload_str(note, "support_event_id");
    if !support_id.is_empty() {
        return events.iter().find(|event| event.id == support_id);
    }
    if index == 0 {
        None
    } else {
        Some(&events[index - 1])
    }
}

fn support_by_id<'a>(events: &'a [RawEvent], note: &RawEvent) -> Option<&'a RawEvent> {
    let support_id = payload_str(note, "support_event_id");
    if support_id.is_empty() {
        None
    } else {
        events.iter().find(|event| event.id == support_id)
    }
}

fn failing_subjects(events: &[RawEvent]) -> BTreeSet<String> {
    let mut latest: BTreeMap<String, i64> = BTreeMap::new();
    for event in events {
        if event.source != EventSource::Shell {
            continue;
        }
        let command = payload_str(event, "command");
        if command.is_empty() {
            continue;
        }
        let Some(code) = event.payload.get("exit_code").and_then(Value::as_i64) else {
            continue;
        };
        latest.insert(shell_subject(&payload_str(event, "cwd"), &command), code);
    }
    latest
        .into_iter()
        .filter(|(_, code)| *code != 0)
        .map(|(subject, _)| subject)
        .collect()
}

fn longest_quoted_claim<'a>(
    projection: &'a Projection,
    text: &str,
    task_id: Option<&str>,
) -> Option<&'a contextd_core::claim::Claim> {
    projection
        .claims
        .iter()
        .filter(|claim| {
            claim.status == contextd_core::claim::ClaimStatus::Current
                && text.contains(&claim.text)
                && task_id.is_none_or(|id| claim.task_id == id)
        })
        .max_by_key(|claim| claim.text.len())
}

fn current_with_text<'a>(
    projection: &'a Projection,
    text: &str,
) -> Option<&'a contextd_core::claim::Claim> {
    let wanted = collapse(text);
    if wanted.is_empty() {
        return None;
    }
    projection.claims.iter().find(|claim| {
        claim.status == contextd_core::claim::ClaimStatus::Current
            && collapse(&claim.text) == wanted
    })
}

fn seed_seen(projection: &Projection) -> Vec<(String, String)> {
    projection
        .claims
        .iter()
        .filter(|claim| claim.status == ClaimStatus::Current)
        .map(|claim| {
            (
                claim.kind.as_str().to_string(),
                collapse(&claim.text).to_lowercase(),
            )
        })
        .collect()
}

/// True when every reality span that still needs a model already has a
/// current claim. A missing claim means this handoff has not decided it.
fn model_spans_settled(
    note: &RawEvent,
    events: &[RawEvent],
    index: usize,
    projection: &Projection,
    verification: &crate::verify::Verification,
) -> bool {
    let text = payload_str(note, "text");
    let Some(task_event) = note_task(events, note) else {
        return true;
    };
    let task = task_for(task_event);
    let support = support_event(events, note, index);
    let mut diagnostics = Vec::new();
    for draft in drafts_for_note(note, &text, support, &task, &mut diagnostics) {
        if draft.kind != "reality" {
            continue;
        }
        let evidence = judgment_evidence(&draft, events);
        if !crate::verify::needs_model_span(&draft.text, &evidence, draft.primary) {
            continue;
        }
        let matching: Vec<_> = projection
            .claims
            .iter()
            .filter(|claim| {
                claim.status == ClaimStatus::Current
                    && collapse(&claim.text) == collapse(&draft.text)
            })
            .collect();
        let established = matching.iter().any(|claim| {
            claim.kind == ClaimKind::Reality && claim.confidence != ClaimConfidence::Hypothesis
        });
        if established {
            continue;
        }
        let upgrading = verification
            .verdict_for(&draft.text)
            .is_some_and(|verdict| verdict.label == crate::verify::Label::Supported);
        let placeholder = matching.iter().any(|claim| {
            claim.confidence == ClaimConfidence::Hypothesis
                && !claim.evidence_ids.iter().any(|id| id == &note.id)
        });
        if matching.is_empty() || (placeholder && upgrading) {
            return false;
        }
    }
    true
}

fn cited_notes(events: &[RawEvent]) -> BTreeSet<String> {
    let mut notes = BTreeSet::new();
    for event in events {
        if event.source != EventSource::Claim {
            continue;
        }
        let Ok(claim) = serde_json::from_value::<ClaimEvent>(event.payload.clone()) else {
            continue;
        };
        notes.extend(claim.evidence_ids);
    }
    notes
}

fn push_event(log: &mut Vec<RawEvent>, event: ClaimEvent, id: String) {
    let timestamp_ms = log
        .iter()
        .map(|event| event.timestamp_ms)
        .max()
        .unwrap_or(0)
        .saturating_add(1);
    log.push(RawEvent {
        id,
        timestamp_ms,
        source: EventSource::Claim,
        payload: serde_json::to_value(&event).unwrap_or_else(|_| json!({})),
    });
}

fn sort_log(log: &mut [RawEvent]) {
    // Equal timestamps keep the order the log was loaded in. That order is
    // submission order (`rowid`), not ULID order, so a same-millisecond
    // retract stays after the event it corrects.
    log.sort_by(|left, right| left.timestamp_ms.cmp(&right.timestamp_ms));
}

fn skip(report: &mut HandoffReport, unit: &str, reason: &str) {
    report.skipped.push(json!({
        "unit": unit,
        "reason": reason,
    }));
}

fn event_by_id<'a>(events: &'a [RawEvent], id: &str) -> Option<&'a RawEvent> {
    events.iter().find(|event| event.id == id)
}

fn payload_str(event: &RawEvent, key: &str) -> String {
    event
        .payload
        .get(key)
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string()
}

fn collapse(value: &str) -> String {
    value.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn words(text: &str) -> Vec<String> {
    text.split(|ch: char| !ch.is_ascii_alphanumeric())
        .filter(|word| !word.is_empty())
        .map(|word| word.to_lowercase())
        .collect()
}

fn has_word(text: &str, word: &str) -> bool {
    let lower = text.to_lowercase();
    let word = word.to_lowercase();
    lower.match_indices(&word).any(|(index, _)| {
        let before_ok = index == 0
            || !lower.as_bytes()[index - 1].is_ascii_alphanumeric()
                && lower.as_bytes()[index - 1] != b'_';
        let after = index + word.len();
        let after_ok = after >= lower.len()
            || !lower.as_bytes()[after].is_ascii_alphanumeric() && lower.as_bytes()[after] != b'_';
        before_ok && after_ok
    })
}

fn contains_phrase(lower: &str, phrase: &str) -> bool {
    lower.match_indices(phrase).any(|(index, _)| {
        let before_ok = index == 0 || !lower.as_bytes()[index - 1].is_ascii_alphanumeric();
        let after = index + phrase.len();
        let after_ok = after >= lower.len() || !lower.as_bytes()[after].is_ascii_alphanumeric();
        before_ok && after_ok
    })
}

fn starts_word(lower: &str, word: &str) -> bool {
    let lower = lower.trim_start();
    lower.starts_with(word)
        && (lower.len() == word.len() || !lower.as_bytes()[word.len()].is_ascii_alphanumeric())
}

fn starts_phrase(lower: &str, phrase: &str) -> bool {
    starts_word(lower, phrase)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EvidenceRelation {
    Supported,
    Contradicted,
    Insufficient,
}

fn evidence_skip_reason(relation: EvidenceRelation) -> &'static str {
    match relation {
        EvidenceRelation::Contradicted => "conclusion contradicts the cited tool output",
        EvidenceRelation::Insufficient => "conclusion is not supported by the cited tool output",
        EvidenceRelation::Supported => "conclusion is supported by the cited tool output",
    }
}

fn hedge(sentence: &str) -> bool {
    let lower = sentence.to_lowercase();
    has_word(&lower, "might")
        || has_word(&lower, "maybe")
        || has_word(&lower, "probably")
        || lower.contains("not sure")
        || lower.contains("could be")
}

fn next_action(sentence: &str) -> bool {
    let lower = sentence.to_lowercase();
    lower.starts_with("i'll") || lower.starts_with("i will") || lower.starts_with("next i'll")
}

/// Relation of one sentence to the tool output it cites.
///
/// Shared words are only an anchor: every clause has to touch the output, a
/// denial has to agree with an increment, and "before" / "after" have to agree
/// with the order of those identifiers. A larger overlap is not a stronger claim.
fn evidence_relation(sentence: &str, support: &str) -> EvidenceRelation {
    relation_decision(sentence, support).1
}

/// The same branches as [`evidence_relation`], named.
///
/// Polarity is tested before order because the boolean check is
/// `polarity_contradiction || order_contradiction`.
fn relation_decision(sentence: &str, support: &str) -> (&'static str, EvidenceRelation) {
    if support.trim().is_empty() {
        return ("empty_support", EvidenceRelation::Insufficient);
    }
    if support_is_incomplete(support) {
        return ("incomplete_evidence", EvidenceRelation::Insufficient);
    }
    if polarity_contradiction(sentence, support) {
        return ("polarity", EvidenceRelation::Contradicted);
    }
    if order_contradiction(sentence, support) {
        return ("order", EvidenceRelation::Contradicted);
    }
    if clause_unanchored(sentence, support) {
        return ("unanchored", EvidenceRelation::Insufficient);
    }
    if residue_unsupported(sentence, support) {
        return ("residue", EvidenceRelation::Insufficient);
    }
    if content_overlap(sentence, support) < MIN_OVERLAP {
        return ("low_overlap", EvidenceRelation::Insufficient);
    }
    ("lexical_pass", EvidenceRelation::Supported)
}

/// Spans the hybrid verifier judges.
///
/// A sentence boundary or a clause marker yields one span per piece, so a
/// supported prefix can be admitted while an unsupported tail stays a
/// hypothesis. A sentence the lexical filter would drop is still returned:
/// residue is not an admission decision.
/// Evidence the verifier may use.
///
/// A second run of the same command can replace the listing the claim cites.
/// Those outputs are judged together so a later assignment is not ignored.
fn judgment_evidence(draft: &Draft, events: &[RawEvent]) -> String {
    let cited = draft.support_text.clone().unwrap_or_default();
    let Some(command) = draft.evidence_ids.iter().find_map(|id| {
        let event = event_by_id(events, id)?;
        (event.source == EventSource::Shell).then(|| payload_str(event, "command"))
    }) else {
        return cited;
    };
    if command.is_empty() {
        return cited;
    }
    let outputs: Vec<String> = events
        .iter()
        .filter(|event| {
            event.source == EventSource::Shell && payload_str(event, "command") == command
        })
        .map(|event| payload_str(event, "output"))
        .filter(|output| !output.trim().is_empty())
        .collect();
    if outputs.len() <= 1 || outputs.iter().all(|output| output == &outputs[0]) {
        cited
    } else {
        outputs.join("\n")
    }
}

fn verified_spans(sentence: &str) -> Vec<String> {
    let atoms = crate::verify::decompose(sentence);
    if atoms.len() > 1 {
        return atoms
            .into_iter()
            .filter(|atom| sentence.contains(atom.as_str()))
            .collect();
    }
    let clauses = evidence_clauses(sentence);
    if clauses.len() > 1 {
        return clauses;
    }
    // One sentence stays verbatim, including a trailing period. Splitting
    // would make the stored claim miss the words the note actually used.
    let trimmed = sentence.trim();
    if trimmed.is_empty() {
        Vec::new()
    } else {
        vec![trimmed.to_string()]
    }
}

fn kept_texts(
    sentence: &str,
    support: &str,
    support_event_id: Option<&str>,
    diagnostics: &mut Vec<DecisionTrace>,
) -> Vec<String> {
    let clauses = evidence_clauses(sentence);
    if hedge(sentence) && clauses.iter().all(|clause| hedge(clause)) {
        for clause in &clauses {
            trace(
                diagnostics,
                "keep_clause",
                clause,
                "kept",
                "hedge",
                "not_applicable",
            );
        }
        return vec![sentence.to_string()];
    }
    let mut kept = Vec::new();
    for clause in &clauses {
        let (reason, keep) = clause_decision(clause, sentence, support);
        trace_cited(
            diagnostics,
            "keep_clause",
            clause,
            if keep { "kept" } else { "dropped" },
            reason,
            if reason == "hedge" {
                "not_applicable"
            } else {
                relation_for_reason(reason)
            },
            if reason == "hedge" {
                None
            } else {
                support_event_id
            },
        );
        if keep {
            kept.push(clause.clone());
        }
    }
    if kept.is_empty() {
        return Vec::new();
    }
    let uniform =
        clauses.iter().all(|clause| hedge(clause)) || clauses.iter().all(|clause| !hedge(clause));
    if kept.len() == clauses.len() && uniform {
        vec![sentence.to_string()]
    } else {
        kept
    }
}

/// Clause keep/drop, with the reason for that branch.
///
/// Order is tested before polarity, matching the previous
/// `order_contradiction || polarity_contradiction` check. A hedge is kept
/// before support is consulted.
fn clause_decision(clause: &str, sentence: &str, support: &str) -> (&'static str, bool) {
    if hedge(clause) {
        return ("hedge", true);
    }
    if support.trim().is_empty() {
        return ("empty_support", false);
    }
    if support_is_incomplete(support) {
        return ("incomplete_evidence", false);
    }
    if let Some(reason) = contradiction_reason(clause, sentence, support) {
        return (reason, false);
    }
    if clause_has_residue(clause, support) {
        return ("residue", false);
    }
    if content_overlap(clause, support) < 1 {
        return ("unanchored", false);
    }
    if content_overlap(sentence, support) < MIN_OVERLAP {
        return ("low_overlap", false);
    }
    ("lexical_pass", true)
}

fn contradiction_reason(clause: &str, sentence: &str, support: &str) -> Option<&'static str> {
    if order_contradiction(clause, support) {
        return Some("order");
    }
    if polarity_contradiction(clause, support) {
        return Some("polarity");
    }
    if denies_update(clause) && sentence_names_increment(sentence, support) {
        return Some("polarity");
    }
    None
}

fn shell_id(support: Option<&RawEvent>) -> Option<&str> {
    support
        .filter(|event| event.source == EventSource::Shell)
        .map(|event| event.id.as_str())
}

fn reality_support_id<'a>(candidate: &Candidate, events: &'a [RawEvent]) -> Option<&'a str> {
    if candidate.kind != "reality" {
        return None;
    }
    candidate.evidence_ids.iter().find_map(|id| {
        let event = event_by_id(events, id)?;
        (event.source == EventSource::Shell).then_some(event.id.as_str())
    })
}

fn finish_diagnostics(report: &mut HandoffReport, diagnostics: Vec<DecisionTrace>) {
    report.diagnostics_truncated = diagnostics
        .iter()
        .any(|row| row.reason == TraceReason::Truncated);
    report.diagnostics = diagnostics;
}

fn trace(
    diagnostics: &mut Vec<DecisionTrace>,
    stage: &str,
    text: &str,
    outcome: &str,
    reason: &str,
    relation: &str,
) {
    trace_cited(diagnostics, stage, text, outcome, reason, relation, None);
}

fn trace_cited(
    diagnostics: &mut Vec<DecisionTrace>,
    stage: &str,
    text: &str,
    outcome: &str,
    reason: &str,
    relation: &str,
    support_event_id: Option<&str>,
) {
    if diagnostics
        .iter()
        .any(|row| row.reason == TraceReason::Truncated)
    {
        return;
    }
    if diagnostics.len() >= MAX_DIAGNOSTICS {
        diagnostics.push(DecisionTrace {
            stage: TraceStage::ApplyExtraction,
            text: String::new(),
            outcome: TraceOutcome::Skipped,
            reason: TraceReason::Truncated,
            relation: TraceRelation::NotApplicable,
            support_event_id: None,
        });
        return;
    }
    let mut stored = text.trim().to_string();
    if stored.chars().count() > MAX_DIAGNOSTIC_CHARS {
        stored = stored.chars().take(MAX_DIAGNOSTIC_CHARS).collect();
    }
    diagnostics.push(DecisionTrace {
        stage: TraceStage::parse(stage),
        text: stored,
        outcome: TraceOutcome::parse(outcome),
        reason: TraceReason::parse(reason),
        relation: TraceRelation::parse(relation),
        support_event_id: support_event_id.map(str::to_string),
    });
}

fn relation_for_reason(reason: &str) -> &'static str {
    match reason {
        "lexical_pass" => "supported",
        "polarity" | "order" => "contradicted",
        "residue" | "unanchored" | "low_overlap" | "empty_support" | "incomplete_evidence" => {
            "insufficient"
        }
        _ => "not_applicable",
    }
}

fn draft_reason(draft: &Draft) -> &'static str {
    if hedge(&draft.text) {
        "hedge"
    } else if draft.kind == "next_action" {
        "next_action"
    } else {
        "speech_act"
    }
}

fn admission_reason(candidate: &Candidate, events: &[RawEvent]) -> &'static str {
    if hedge(&candidate.text) {
        return "hedge";
    }
    if candidate.kind == "reality" {
        let output = candidate.support_text.clone().unwrap_or_else(|| {
            candidate
                .evidence_ids
                .iter()
                .find_map(|id| {
                    event_by_id(events, id)
                        .filter(|event| event.source == EventSource::Shell)
                        .map(|event| payload_str(event, "output"))
                })
                .unwrap_or_default()
        });
        return relation_decision(&candidate.text, &output).0;
    }
    if candidate.kind == "next_action" {
        return "next_action";
    }
    "speech_act"
}

fn note_skip_code(text: &str, support: Option<&RawEvent>, fallback: &str) -> &'static str {
    if let Some(event) = support.filter(|event| event.source == EventSource::Shell) {
        let (reason, relation) = relation_decision(text, &payload_str(event, "output"));
        if relation != EvidenceRelation::Supported {
            return reason;
        }
    }
    if fallback.contains("open hypothesis") {
        "open_hypothesis"
    } else if fallback.contains("no load-bearing") {
        "no_speech_act"
    } else if fallback.contains("not grounded") {
        "ungrounded"
    } else if fallback.contains("still failing") {
        "not_failing"
    } else if fallback.contains("empty") {
        "empty_note"
    } else {
        "ungrounded"
    }
}

fn sentence_names_increment(sentence: &str, support: &str) -> bool {
    increments(support).into_iter().any(|(name, amount)| {
        amount > 0
            && (has_word(sentence, &name)
                || name.to_lowercase().contains("count") && denies_update(sentence))
    })
}

fn residue_unsupported(text: &str, support: &str) -> bool {
    evidence_clauses(text)
        .iter()
        .any(|clause| clause_has_residue(clause, support))
}

fn clause_has_residue(clause: &str, support: &str) -> bool {
    let support_tokens: BTreeSet<String> = content_tokens(support).collect();
    content_tokens(clause).any(|token| !support_tokens.contains(&token) && !interpretive(&token))
}

fn interpretive(token: &str) -> bool {
    INTERPRETIVE.binary_search(&token).is_ok()
}

fn polarity_contradiction(sentence: &str, support: &str) -> bool {
    if !denies_update(sentence) {
        return false;
    }
    increments(support)
        .into_iter()
        .any(|(name, amount)| amount > 0 && has_word(sentence, &name))
}

fn denies_update(sentence: &str) -> bool {
    let lower = sentence.to_lowercase();
    [
        "not counted",
        "isn't counted",
        "is not counted",
        "never counted",
        "not incremented",
        "does not increment",
        "doesn't increment",
        "stays at zero",
        "stay at zero",
        "remains at zero",
        "at zero",
        "stays at 0",
    ]
    .iter()
    .any(|phrase| lower.contains(phrase))
}

fn increments(support: &str) -> Vec<(String, i64)> {
    let bytes = support.as_bytes();
    let mut found = Vec::new();
    let mut index = 0;
    while index + 1 < bytes.len() {
        if bytes[index] == b'+' && bytes[index + 1] == b'=' {
            let mut name_end = index;
            while name_end > 0 && bytes[name_end - 1].is_ascii_whitespace() {
                name_end -= 1;
            }
            let mut name_start = name_end;
            while name_start > 0
                && (bytes[name_start - 1].is_ascii_alphanumeric() || bytes[name_start - 1] == b'_')
            {
                name_start -= 1;
            }
            let raw = &support[name_start..name_end];
            let name = raw.rsplit('.').next().unwrap_or(raw);
            let mut digit_at = index + 2;
            while digit_at < bytes.len() && bytes[digit_at].is_ascii_whitespace() {
                digit_at += 1;
            }
            let digit_start = digit_at;
            while digit_at < bytes.len() && bytes[digit_at].is_ascii_digit() {
                digit_at += 1;
            }
            if !name.is_empty() && digit_at > digit_start {
                let amount = support[digit_start..digit_at].parse::<i64>().unwrap_or(0);
                found.push((name.to_string(), amount));
            }
            index = digit_at;
            continue;
        }
        index += 1;
    }
    found
}

fn order_contradiction(sentence: &str, support: &str) -> bool {
    let lower = sentence.to_lowercase();
    let support = support.to_lowercase();
    for (marker, before) in [(" before ", true), (" after ", false)] {
        let mut start = 0;
        while let Some(relative) = lower[start..].find(marker) {
            let index = start + relative;
            let left = &sentence[..index];
            let right = &sentence[index + marker.len()..];
            if let (Some(earlier), Some(later)) = (
                anchored_ident(left, &support, true),
                anchored_ident(right, &support, false),
            ) {
                let left_at = support.find(&earlier);
                let right_at = support.find(&later);
                if let (Some(left_at), Some(right_at)) = (left_at, right_at) {
                    let reversed = if before {
                        left_at > right_at
                    } else {
                        left_at < right_at
                    };
                    if reversed {
                        return true;
                    }
                }
            }
            start = index + marker.len();
        }
    }
    false
}

fn anchored_ident(text: &str, support: &str, last: bool) -> Option<String> {
    let idents = ident_tokens(text);
    let positions: Vec<usize> = if last {
        (0..idents.len()).rev().collect()
    } else {
        (0..idents.len()).collect()
    };
    positions.into_iter().find_map(|index| {
        let ident = &idents[index];
        support.contains(ident).then(|| ident.clone())
    })
}

fn ident_tokens(text: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut current = String::new();
    for ch in text.chars() {
        if ch.is_ascii_alphanumeric() || ch == '_' {
            current.push(ch.to_ascii_lowercase());
        } else if !current.is_empty() {
            push_ident(&mut tokens, &current);
            current.clear();
        }
    }
    if !current.is_empty() {
        push_ident(&mut tokens, &current);
    }
    tokens
}

fn push_ident(tokens: &mut Vec<String>, token: &str) {
    if token.len() >= 4
        && token
            .chars()
            .next()
            .is_some_and(|ch| ch.is_ascii_alphabetic())
    {
        tokens.push(token.to_string());
    }
}

fn evidence_clauses(sentence: &str) -> Vec<String> {
    let markers = [" so ", " because ", " means ", " and ", " but "];
    let (lower, origins) = lowercase_origins(sentence);
    let mut clauses = Vec::new();
    let mut lower_start = 0usize;
    while lower_start < lower.len() {
        let remainder = &lower[lower_start..];
        let next = markers
            .iter()
            .filter_map(|marker| remainder.find(marker).map(|index| (index, marker.len())))
            .min_by_key(|(index, _)| *index);
        let (end, marker_len) = next
            .map(|(index, len)| (lower_start + index, len))
            .unwrap_or((lower.len(), 0));
        let clause = sentence[original_at(&origins, lower_start, sentence.len())
            ..original_at(&origins, end, sentence.len())]
            .trim()
            .trim_matches(|ch: char| ch == ',' || ch == ';');
        if !clause.is_empty() {
            clauses.push(clause.to_string());
        }
        if marker_len == 0 {
            break;
        }
        lower_start = end + marker_len;
    }
    clauses
}

/// Lowercase text plus the original byte offset of each lowercase byte.
///
/// `Ω` is three bytes and lowercases to `ω`, which is two. Searching the
/// lowercase copy and slicing the original with those indexes panics.
fn lowercase_origins(text: &str) -> (String, Vec<usize>) {
    let mut lower = String::new();
    let mut origins = Vec::new();
    for (offset, ch) in text.char_indices() {
        for lower_ch in ch.to_lowercase() {
            lower.push(lower_ch);
            origins.resize(lower.len(), offset);
        }
    }
    (lower, origins)
}

fn original_at(origins: &[usize], lower_index: usize, sentence_len: usize) -> usize {
    if lower_index >= origins.len() {
        sentence_len
    } else {
        origins[lower_index]
    }
}

fn support_is_incomplete(support: &str) -> bool {
    support.contains(TRUNCATION_MARK)
}

fn claim_has_complete_shell(claim: &Claim, log: &[RawEvent]) -> bool {
    claim.evidence_ids.iter().any(|id| {
        event_by_id(log, id).is_some_and(|event| {
            event.source == EventSource::Shell && {
                let output = payload_str(event, "output");
                !output.trim().is_empty() && !support_is_incomplete(&output)
            }
        })
    })
}

/// An agent finding on a command that has since passed is no longer established.
///
/// Another task whose command is still failing is left alone. A hypothesis is
/// left alone. The projector still owns the exit-code line.
fn withdraw_passed_realities(
    log: &mut Vec<RawEvent>,
    projection: &mut Projection,
    report: &mut HandoffReport,
    diagnostics: &mut Vec<DecisionTrace>,
) {
    let mut latest: BTreeMap<String, i64> = BTreeMap::new();
    for event in log.iter() {
        if event.source != EventSource::Shell {
            continue;
        }
        let Some(code) = event.payload.get("exit_code").and_then(Value::as_i64) else {
            continue;
        };
        let task_id = task_id_for_subject(&shell_subject(
            &payload_str(event, "cwd"),
            &payload_str(event, "command"),
        ));
        latest.insert(task_id, code);
    }
    let stale: Vec<Claim> = projection
        .claims
        .iter()
        .filter(|claim| {
            claim.status == ClaimStatus::Current
                && claim.origin == ClaimOrigin::Agent
                && claim.kind == ClaimKind::Reality
                && claim.confidence == ClaimConfidence::Inferred
                && latest.get(&claim.task_id).is_some_and(|code| *code == 0)
        })
        .cloned()
        .collect();
    for claim in stale {
        trace(
            diagnostics,
            "admit",
            &claim.text,
            "rejected",
            "retract",
            "insufficient",
        );
        let supersede = ClaimEvent {
            op: ClaimOp::Supersede,
            claim_id: format!("passed_{}", claim.id),
            task_id: claim.task_id.clone(),
            kind: None,
            subject: None,
            text: None,
            confidence: None,
            origin: ClaimOrigin::Agent,
            outcome: None,
            artifact_refs: Vec::new(),
            evidence_ids: claim.evidence_ids.clone(),
            supersedes: Some(claim.id.clone()),
        };
        if validate(ClaimOrigin::Agent, &supersede)
            .and_then(|_| validate_against_projection(ClaimOrigin::Agent, &supersede, projection))
            .is_err()
        {
            continue;
        }
        push_event(log, supersede, format!("c2_passed_{}", claim.id));
        *projection = fold(log);
        report.accepted.push(json!({
            "claim_id": format!("passed_{}", claim.id),
            "kind": "retract",
            "text": claim.text,
            "evidence_ids": claim.evidence_ids,
        }));
    }
}

/// A reality whose tool output was cut off or removed is no longer established.
///
/// The sentence is kept as a hypothesis so the wording is not thrown away.
fn withdraw_incomplete_realities(
    log: &mut Vec<RawEvent>,
    projection: &mut Projection,
    report: &mut HandoffReport,
    diagnostics: &mut Vec<DecisionTrace>,
) {
    let stale: Vec<Claim> = projection
        .claims
        .iter()
        .filter(|claim| {
            claim.status == ClaimStatus::Current
                && claim.origin == ClaimOrigin::Agent
                && claim.kind == ClaimKind::Reality
                && claim.confidence != ClaimConfidence::Hypothesis
                && !claim_has_complete_shell(claim, log)
        })
        .cloned()
        .collect();
    for claim in stale {
        let hypothesis_id = format!("unverified_{}", claim.id);
        if projection.claims.iter().any(|current| {
            current.status == ClaimStatus::Current
                && current.confidence == ClaimConfidence::Hypothesis
                && current.text == claim.text
                && current.task_id == claim.task_id
        }) {
            continue;
        }
        trace(
            diagnostics,
            "admit",
            &claim.text,
            "rejected",
            "incomplete_evidence",
            "insufficient",
        );
        let supersede = ClaimEvent {
            op: ClaimOp::Supersede,
            claim_id: format!("incomplete_{}", claim.id),
            task_id: claim.task_id.clone(),
            kind: None,
            subject: None,
            text: None,
            confidence: None,
            origin: ClaimOrigin::Agent,
            outcome: None,
            artifact_refs: Vec::new(),
            evidence_ids: claim.evidence_ids.clone(),
            supersedes: Some(claim.id.clone()),
        };
        if validate(ClaimOrigin::Agent, &supersede)
            .and_then(|_| validate_against_projection(ClaimOrigin::Agent, &supersede, projection))
            .is_err()
        {
            continue;
        }
        push_event(log, supersede, format!("c2_incomplete_{}", claim.id));
        *projection = fold(log);
        let hypothesis = ClaimEvent {
            op: ClaimOp::Assert,
            claim_id: hypothesis_id.clone(),
            task_id: claim.task_id.clone(),
            kind: Some(ClaimKind::Unknown),
            subject: Some(hypothesis_id.clone()),
            text: Some(claim.text.clone()),
            confidence: Some(ClaimConfidence::Hypothesis),
            origin: ClaimOrigin::Agent,
            outcome: None,
            artifact_refs: Vec::new(),
            evidence_ids: claim.evidence_ids.clone(),
            supersedes: None,
        };
        if validate(ClaimOrigin::Agent, &hypothesis)
            .and_then(|_| validate_against_projection(ClaimOrigin::Agent, &hypothesis, projection))
            .is_err()
        {
            continue;
        }
        push_event(log, hypothesis, format!("c2_{hypothesis_id}"));
        *projection = fold(log);
        report.accepted.push(json!({
            "claim_id": hypothesis_id,
            "kind": "unknown",
            "confidence": "hypothesis",
            "text": claim.text,
            "evidence_ids": claim.evidence_ids,
        }));
    }
}

fn clause_unanchored(sentence: &str, support: &str) -> bool {
    let support_tokens: BTreeSet<String> = content_tokens(support).collect();
    evidence_clauses(sentence).into_iter().any(|clause| {
        let clause_tokens: BTreeSet<String> = content_tokens(&clause).collect();
        !clause_tokens.is_empty() && clause_tokens.is_disjoint(&support_tokens)
    })
}

fn stance(text: &str) -> Option<bool> {
    if denies_update(text) || has_word(text, "zero") {
        return Some(false);
    }
    const AFFIRM: &[&str] = &[
        "count",
        "counted",
        "counts",
        "increment",
        "increments",
        "incremented",
        "retry",
    ];
    if AFFIRM.iter().any(|word| has_word(text, word)) {
        Some(true)
    } else {
        None
    }
}

fn polarity_conflict(left: &str, right: &str) -> bool {
    if content_overlap(left, right) < MIN_OVERLAP {
        return false;
    }
    matches!((stance(left), stance(right)), (Some(affirm), Some(deny)) if affirm != deny)
}

fn conflicting_current(projection: &Projection, draft: &Draft) -> Vec<Claim> {
    projection
        .claims
        .iter()
        .filter(|claim| {
            claim.status == ClaimStatus::Current
                && claim.origin == ClaimOrigin::Agent
                && claim.confidence != ClaimConfidence::Observed
                && claim.kind.as_str() == draft.kind
                && polarity_conflict(&draft.text, &claim.text)
        })
        .cloned()
        .collect()
}

fn demote_if_conflict(
    log: &mut Vec<RawEvent>,
    mut draft: Draft,
    projection: &mut Projection,
    seen: &mut Vec<(String, String)>,
    report: &mut HandoffReport,
    diagnostics: &mut Vec<DecisionTrace>,
) -> Draft {
    let conflicts = conflicting_current(projection, &draft);
    if conflicts.is_empty() {
        return draft;
    }
    let note_id = draft
        .evidence_ids
        .first()
        .cloned()
        .unwrap_or_else(|| draft.claim_id.clone());
    for target in conflicts {
        demote_claim(
            log,
            &target,
            &note_id,
            &draft.task_subject,
            projection,
            seen,
            report,
            diagnostics,
        );
    }
    draft.kind = "unknown".into();
    draft.confidence = "hypothesis".into();
    draft.subject = None;
    draft.support_text = None;
    draft.evidence_ids.truncate(1);
    draft
}

#[allow(clippy::too_many_arguments)]
fn demote_claim(
    log: &mut Vec<RawEvent>,
    target: &Claim,
    note_id: &str,
    task_subject: &str,
    projection: &mut Projection,
    seen: &mut Vec<(String, String)>,
    report: &mut HandoffReport,
    diagnostics: &mut Vec<DecisionTrace>,
) {
    let Some(source) = target
        .evidence_ids
        .first()
        .and_then(|id| event_by_id(log, id))
        .filter(|event| event.source == EventSource::Note)
    else {
        return;
    };
    let source_text = payload_str(source, "text");
    let supersede = ClaimEvent {
        op: ClaimOp::Supersede,
        claim_id: format!("conflict_{note_id}_{}", target.id),
        task_id: target.task_id.clone(),
        kind: None,
        subject: None,
        text: None,
        confidence: None,
        origin: ClaimOrigin::Agent,
        outcome: None,
        artifact_refs: Vec::new(),
        evidence_ids: vec![note_id.to_string()],
        supersedes: Some(target.id.clone()),
    };
    if validate(ClaimOrigin::Agent, &supersede)
        .and_then(|_| validate_against_projection(ClaimOrigin::Agent, &supersede, projection))
        .is_err()
    {
        return;
    }
    push_event(
        log,
        supersede,
        format!("c2_conflict_{note_id}_{}", target.id),
    );
    *projection = fold(log);
    report.accepted.push(json!({
        "claim_id": format!("conflict_{}", target.id),
        "kind": "conflict",
        "text": target.text,
        "demoted_to": "hypothesis",
        "evidence_ids": [note_id],
    }));
    let uncertain = Candidate {
        claim_id: format!("uncertain_{}", target.id),
        kind: "unknown".into(),
        origin: "agent".into(),
        confidence: "hypothesis".into(),
        text: target.text.clone(),
        subject: None,
        evidence_ids: target.evidence_ids.clone(),
        source_text,
        support_text: None,
        task_subject: task_subject.to_string(),
        verified: false,
    };
    accept_or_record(log, &uncertain, projection, seen, report, diagnostics);
}

/// The hypothesis written when no model result existed is not a decision.
/// Admitting the reality supersedes it so the sentence is not stored twice.
fn close_open_hypothesis(
    log: &mut Vec<RawEvent>,
    draft: &Draft,
    projection: &mut Projection,
    report: &mut HandoffReport,
    diagnostics: &mut Vec<DecisionTrace>,
) {
    let note_id = draft.evidence_ids.first().map(String::as_str);
    let Some(target) = projection
        .claims
        .iter()
        .find(|claim| {
            claim.status == ClaimStatus::Current
                && claim.confidence == ClaimConfidence::Hypothesis
                && collapse(&claim.text) == collapse(&draft.text)
                && note_id
                    .is_none_or(|id| !claim.evidence_ids.iter().any(|evidence| evidence == id))
        })
        .cloned()
    else {
        return;
    };
    let event = ClaimEvent {
        op: ClaimOp::Supersede,
        claim_id: format!("close_{}", target.id),
        task_id: target.task_id.clone(),
        kind: None,
        subject: None,
        text: None,
        confidence: None,
        origin: ClaimOrigin::Agent,
        outcome: None,
        artifact_refs: Vec::new(),
        evidence_ids: draft.evidence_ids.clone(),
        supersedes: Some(target.id.clone()),
    };
    if validate(ClaimOrigin::Agent, &event)
        .and_then(|_| validate_against_projection(ClaimOrigin::Agent, &event, projection))
        .is_err()
    {
        return;
    }
    push_event(log, event, format!("c2_close_{}", target.id));
    *projection = fold(log);
    trace(
        diagnostics,
        "admit",
        &draft.text,
        "accepted",
        "retract",
        "not_applicable",
    );
    report.accepted.push(json!({
        "claim_id": format!("close_{}", target.id),
        "kind": "retract",
        "text": target.text,
        "evidence_ids": draft.evidence_ids,
    }));
}

fn remember_unverified(
    log: &mut Vec<RawEvent>,
    draft: &Draft,
    projection: &mut Projection,
    report: &mut HandoffReport,
    diagnostics: &mut Vec<DecisionTrace>,
    route: &str,
) {
    let support_id = draft
        .evidence_ids
        .iter()
        .find(|id| event_by_id(log, id).is_some_and(|event| event.source == EventSource::Shell));
    let support_id = support_id.map(String::as_str);
    trace_cited(
        diagnostics,
        "apply_extraction",
        &draft.text,
        "skipped",
        if route == "semantic_failed" {
            "ungrounded"
        } else {
            "incomplete_evidence"
        },
        "insufficient",
        support_id,
    );
    let claim_id = format!("hyp_{}", draft.claim_id);
    let already = projection.claims.iter().any(|claim| {
        claim.status == ClaimStatus::Current
            && claim.confidence == ClaimConfidence::Hypothesis
            && claim.text == draft.text
            && claim.task_id == task_id_for_subject(&draft.task_subject)
    });
    if !already {
        let hypothesis = ClaimEvent {
            op: ClaimOp::Assert,
            claim_id: claim_id.clone(),
            task_id: task_id_for_subject(&draft.task_subject),
            kind: Some(ClaimKind::Unknown),
            subject: Some(claim_id.clone()),
            text: Some(draft.text.clone()),
            confidence: Some(ClaimConfidence::Hypothesis),
            origin: ClaimOrigin::Agent,
            outcome: None,
            artifact_refs: Vec::new(),
            evidence_ids: draft.evidence_ids.clone(),
            supersedes: None,
        };
        if validate(ClaimOrigin::Agent, &hypothesis)
            .and_then(|_| validate_against_projection(ClaimOrigin::Agent, &hypothesis, projection))
            .is_ok()
        {
            push_event(log, hypothesis, format!("c2_{claim_id}"));
            *projection = fold(log);
        }
    }
    skip(
        report,
        &draft.claim_id,
        "claim is not established; kept as a hypothesis",
    );
}

fn content_overlap(claim: &str, support: &str) -> usize {
    let support_tokens: BTreeSet<String> = content_tokens(support).collect();
    content_tokens(claim)
        .filter(|token| support_tokens.contains(token))
        .collect::<BTreeSet<_>>()
        .len()
}

fn content_tokens(text: &str) -> impl Iterator<Item = String> {
    let mut tokens = Vec::new();
    let mut current = String::new();
    for ch in text.chars() {
        if ch.is_ascii_alphanumeric() || ch == '_' {
            current.push(ch.to_ascii_lowercase());
        } else if !current.is_empty() {
            keep_token(&mut tokens, &current);
            current.clear();
        }
    }
    if !current.is_empty() {
        keep_token(&mut tokens, &current);
    }
    tokens.into_iter()
}

fn keep_token(tokens: &mut Vec<String>, token: &str) {
    let token = token.trim_matches('_');
    if token.len() >= 4 && !STOP.contains(&token) && starts_like_word(token) {
        tokens.push(token.to_string());
    }
    for part in token.split('_') {
        if part.len() >= 4 && !STOP.contains(&part) && part != token && starts_like_word(part) {
            tokens.push(part.to_string());
        }
    }
}

fn starts_like_word(token: &str) -> bool {
    token
        .chars()
        .next()
        .is_some_and(|ch| ch.is_ascii_alphabetic() || ch == '_')
}

fn truncate_output(text: &str) -> String {
    let mut lines: Vec<&str> = text.split_terminator('\n').collect();
    let mut shortened = false;
    if lines.len() > MAX_OUTPUT_LINES {
        lines.truncate(MAX_OUTPUT_LINES);
        shortened = true;
    }
    let mut body = lines.join("\n");
    if body.chars().count() > MAX_OUTPUT_CHARS {
        body = body.chars().take(MAX_OUTPUT_CHARS).collect();
        shortened = true;
    }
    if shortened {
        format!("{body}\n{TRUNCATION_MARK}")
    } else {
        text.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use contextd_core::claim::{ClaimConfidence, ClaimKind, ClaimOrigin, ClaimStatus};
    use contextd_core::config::AppConfig;
    use std::path::PathBuf;

    fn shell(id: &str, at: u64, command: &str, output: &str, code: i64) -> RawEvent {
        RawEvent {
            id: id.into(),
            timestamp_ms: at,
            source: EventSource::Shell,
            payload: json!({
                "command": command,
                "exit_code": code,
                "cwd": "/work",
                "session": "A",
                "output": output,
            }),
        }
    }

    fn note(id: &str, at: u64, text: &str) -> RawEvent {
        RawEvent {
            id: id.into(),
            timestamp_ms: at,
            source: EventSource::Note,
            payload: json!({"text": text, "session": "A"}),
        }
    }

    fn conclusion(id: &str, at: u64, text: &str, support: &str) -> RawEvent {
        RawEvent {
            id: id.into(),
            timestamp_ms: at,
            source: EventSource::Note,
            payload: json!({
                "text": text,
                "session": "A",
                "role": "conclusion",
                "speaker": "agent",
                "support_event_id": support,
            }),
        }
    }

    fn current_texts(projection: &Projection, kind: ClaimKind) -> Vec<String> {
        projection
            .claims
            .iter()
            .filter(|claim| claim.status == ClaimStatus::Current && claim.kind == kind)
            .map(|claim| claim.text.clone())
            .collect()
    }

    #[test]
    fn a_decision_note_is_inferred_and_commands_alone_extract_nothing() {
        let mut commands = vec![shell(
            "s",
            1,
            "python -m pytest tests/test_pool_counts.py",
            "",
            1,
        )];
        assert!(apply_extraction(&mut commands).accepted.is_empty());

        let mut events = vec![
            shell("s", 1, "python -m pytest tests/test_pool_counts.py", "", 1),
            note("n", 2, "Decision: idle connections count toward the cap."),
        ];
        let report = apply_extraction(&mut events);
        assert!(report.rejected.is_empty(), "{:?}", report.rejected);
        assert_eq!(report.accepted.len(), 1);
        assert_eq!(report.accepted[0]["kind"], "decision");
        assert_eq!(report.accepted[0]["confidence"], "inferred");
        assert_ne!(report.accepted[0]["confidence"], "observed");
    }

    #[test]
    fn an_ungrounded_file_read_and_an_open_hypothesis_are_skipped() {
        let mut events = vec![
            shell(
                "s",
                1,
                "python -m pytest tests/test_pool_counts.py",
                "count 3",
                1,
            ),
            note("n1", 2, "First suspect: the mock network backend."),
            shell("g", 3, "sed -n 1p pool.py", "return 1", 0),
            note(
                "n2",
                4,
                "The database cluster is the real cause of this failure mode.",
            ),
        ];
        let report = apply_extraction(&mut events);
        assert!(report.accepted.is_empty(), "{:?}", report.accepted);
        assert!(report.rejected.is_empty(), "{:?}", report.rejected);
    }

    #[test]
    fn a_grounded_sed_note_cites_the_tool_output() {
        let output = "\
            len([c for c in self._connections if not c.is_idle()]) < self._max_connections\n\
            connection = self.create_connection(origin)";
        let mut events = vec![
            shell("s", 1, "python -m pytest tests/test_pool_counts.py", "", 1),
            shell("g", 2, "sed -n 10p pool.py", output, 0),
            note(
                "n",
                3,
                "The create branch only counts connections that are not idle toward max_connections.",
            ),
        ];
        let text =
            "The create branch only counts connections that are not idle toward max_connections.";
        let report = apply_extraction_verified(
            &mut events,
            &supported_verdict(text, "self.create_connection(origin)"),
        );
        assert_eq!(report.accepted.len(), 1, "{:?}", report.skipped);
        assert_eq!(report.accepted[0]["kind"], "reality");
        assert_eq!(report.accepted[0]["confidence"], "inferred");
        let evidence = report.accepted[0]["evidence_ids"].as_array().unwrap();
        assert_eq!(evidence[0], "n");
        assert_eq!(evidence[1], "g");
    }

    #[test]
    fn a_contradicted_conclusion_is_absent_with_or_without_a_retract() {
        let output = "\
            def deliver(self, message):\n    \
            self.retry_count += 1\n    \
            self.open_socket()\n    \
            self.socket.send(message)\n";
        let first = "deliver increments retry_count before open_socket, so the first send is already counted as a retry.";
        let kept = "deliver increments retry_count before open_socket";
        let second = "The first send is not counted, so retry_count stays at zero until a failure.";
        let base = vec![
            shell(
                "s",
                1,
                "python -m pytest -q tests/test_retry.py",
                "retry_count 2 != 1",
                1,
            ),
            shell("g", 2, "sed -n 12,18p courier.py", output, 0),
            conclusion("c1", 3, first, "g"),
            conclusion("c2", 4, second, "g"),
        ];
        let mut open = base.clone();
        let report =
            apply_extraction_verified(&mut open, &supported_verdict(kept, "self.retry_count += 1"));
        assert!(report.rejected.is_empty(), "{:?}", report.rejected);
        let projection = fold(&open);
        let realities = current_texts(&projection, ClaimKind::Reality);
        assert!(realities.iter().any(|text| text == kept), "{realities:?}");
        assert!(
            !realities.iter().any(|text| text.contains("not counted")),
            "contradicted conclusion was admitted: {realities:?}"
        );

        let mut retracted = base;
        retracted.push(note("r", 5, &format!("Retract: {second}")));
        let report = apply_extraction_verified(
            &mut retracted,
            &supported_verdict(kept, "self.retry_count += 1"),
        );
        assert!(report.rejected.is_empty(), "{:?}", report.rejected);
        let projection = fold(&retracted);
        let realities = current_texts(&projection, ClaimKind::Reality);
        assert!(realities.iter().any(|text| text == kept), "{realities:?}");
        assert!(!realities.iter().any(|text| text.contains("not counted")));
    }

    #[test]
    fn an_unverified_semantic_span_stays_open_for_a_later_verdict() {
        let listing =
            "def release(self, permit):\n    self.quota_left += 1\n    self.release_permit()\n";
        let paraphrase = "the quota left counter grows by one before the permit is released";
        let mut events = vec![
            shell(
                "s",
                1,
                "python -m pytest -q tests/test_release.py",
                "1 failed",
                1,
            ),
            shell("g", 2, "sed -n 1,20p release.py", listing, 0),
            conclusion("c", 3, paraphrase, "g"),
        ];
        let first = apply_extraction_verified(&mut events, &crate::verify::Verification::default());
        assert!(first.rejected.is_empty(), "{:?}", first.rejected);
        let projection = fold(&events);
        assert!(
            current_texts(&projection, ClaimKind::Reality)
                .iter()
                .all(|text| text.contains("exited")),
            "unverified paraphrase was admitted: {:?}",
            current_texts(&projection, ClaimKind::Reality)
        );
        assert!(
            projection.claims.iter().any(|claim| {
                claim.text == paraphrase
                    && claim.confidence == ClaimConfidence::Hypothesis
                    && !claim.evidence_ids.iter().any(|id| id == "c")
            }),
            "the open hypothesis must not cite the note: {:?}",
            projection.claims
        );
        let second = apply_extraction_verified(
            &mut events,
            &supported_verdict(paraphrase, "self.quota_left += 1"),
        );
        assert!(second.rejected.is_empty(), "{:?}", second.rejected);
        let admitted = fold(&events);
        assert!(
            current_texts(&admitted, ClaimKind::Reality)
                .iter()
                .any(|text| text == paraphrase),
            "later supported verdict did not admit the open span"
        );
        assert!(
            current_texts(&admitted, ClaimKind::Unknown)
                .iter()
                .all(|text| text != paraphrase),
            "the open hypothesis should be superseded once the reality is admitted"
        );
    }

    #[test]
    fn a_literal_sibling_does_not_block_a_later_paraphrase() {
        let listing =
            "def release(self, permit):\n    self.quota_left += 1\n    self.release_permit()\n";
        let literal = "quota_left increases by 1 before release_permit";
        let paraphrase = "the quota left counter grows by one before the permit is released";
        let sentence = format!("{literal}; {paraphrase}");
        let mut events = vec![
            shell(
                "s",
                1,
                "python -m pytest -q tests/test_release.py",
                "1 failed",
                1,
            ),
            shell("g", 2, "sed -n 1,20p release.py", listing, 0),
            conclusion("c", 3, &sentence, "g"),
        ];
        let first = apply_extraction_verified(&mut events, &crate::verify::Verification::default());
        assert!(first.rejected.is_empty(), "{:?}", first.rejected);
        let projection = fold(&events);
        assert!(
            current_texts(&projection, ClaimKind::Reality)
                .iter()
                .any(|text| text == literal),
            "{:?}",
            current_texts(&projection, ClaimKind::Reality)
        );
        assert!(
            !current_texts(&projection, ClaimKind::Reality)
                .iter()
                .any(|text| text == paraphrase)
        );
        let second = apply_extraction_verified(
            &mut events,
            &supported_verdict(paraphrase, "self.quota_left += 1"),
        );
        assert!(second.rejected.is_empty(), "{:?}", second.rejected);
        let realities = current_texts(&fold(&events), ClaimKind::Reality);
        assert!(
            realities.iter().any(|text| text == literal),
            "{realities:?}"
        );
        assert!(
            realities.iter().any(|text| text == paraphrase),
            "{realities:?}"
        );
        assert_eq!(
            realities
                .iter()
                .filter(|text| text.as_str() == literal)
                .count(),
            1
        );
    }

    fn placed_shell(
        id: &str,
        at: u64,
        session: &str,
        cwd: &str,
        command: &str,
        output: &str,
        code: i64,
    ) -> RawEvent {
        RawEvent {
            id: id.into(),
            timestamp_ms: at,
            source: EventSource::Shell,
            payload: json!({
                "command": command,
                "exit_code": code,
                "cwd": cwd,
                "session": session,
                "output": output,
            }),
        }
    }

    fn claim_on(events: &[RawEvent], text: &str) -> Option<contextd_core::claim::Claim> {
        fold(events)
            .claims
            .into_iter()
            .find(|claim| claim.text == text && claim.status == ClaimStatus::Current)
    }

    #[test]
    fn a_cited_command_keeps_its_own_directory_task() {
        let beta = "beta_budget increments";
        let mut events = vec![
            placed_shell(
                "a",
                1,
                "s",
                "/work/alpha",
                "pytest -q",
                "alpha_budget += 1\n",
                1,
            ),
            placed_shell(
                "b",
                2,
                "s",
                "/work/beta",
                "pytest -q",
                "beta_budget += 1\n",
                1,
            ),
            conclusion("c", 3, beta, "b"),
        ];
        events[2].payload["session"] = json!("s");
        let report = apply_extraction(&mut events);
        assert!(report.rejected.is_empty(), "{:?}", report.rejected);
        let claim = claim_on(&events, beta).expect("beta claim");
        let wanted = task_id_for_subject(&shell_subject("/work/beta", "pytest -q"));
        assert_eq!(claim.task_id, wanted, "claim landed on another directory");
        assert_ne!(
            claim.task_id,
            task_id_for_subject(&shell_subject("/work/alpha", "pytest -q"))
        );
    }

    #[test]
    fn an_empty_session_does_not_merge_directories() {
        let right = "right_budget increments";
        let mut events = vec![
            placed_shell(
                "l",
                1,
                "",
                "/work/left",
                "pytest -q",
                "left_budget += 1\n",
                1,
            ),
            placed_shell(
                "r",
                2,
                "",
                "/work/right",
                "pytest -q",
                "right_budget += 1\n",
                1,
            ),
            conclusion("c", 3, right, "r"),
        ];
        events[2].payload["session"] = json!("");
        apply_extraction(&mut events);
        let claim = claim_on(&events, right).expect("right claim");
        assert_eq!(
            claim.task_id,
            task_id_for_subject(&shell_subject("/work/right", "pytest -q"))
        );
    }

    #[test]
    fn an_agent_constraint_sentence_stays_an_agent_claim() {
        let text = "A constraint is to keep the signature unchanged.";
        let mut events = vec![
            shell("s", 1, "pytest -q", "1 failed\n", 1),
            conclusion("c", 2, text, "s"),
        ];
        apply_extraction(&mut events);
        let claim = claim_on(&events, text).expect("stored claim");
        assert_eq!(claim.origin, ClaimOrigin::Agent);
    }

    #[test]
    fn a_user_keep_unchanged_note_is_a_user_constraint() {
        let text = "Keep the public CLI unchanged.";
        let mut note = conclusion("c", 2, text, "s");
        note.payload["role"] = json!("user");
        note.payload["speaker"] = json!("user");
        let mut events = vec![shell("s", 1, "pytest -q", "1 failed\n", 1), note];
        apply_extraction(&mut events);
        let claim = claim_on(&events, text).expect("user requirement");
        assert_eq!(claim.origin, ClaimOrigin::User);
        assert_eq!(claim.kind, ClaimKind::Constraint);
        assert_eq!(claim.confidence, ClaimConfidence::Stated);
    }

    #[test]
    fn a_passed_command_retires_its_finding_and_leaves_another_task() {
        let finding = "attempt_budget increments before open_socket";
        let widget = "widget_count increments before flush_buffer";
        let hypothesis = "attempt_budget might increment before open_socket";
        let mut events = vec![
            placed_shell(
                "w",
                1,
                "other",
                "/work/other",
                "go test",
                "def flush(self):\n    self.widget_count += 1\n    self.flush_buffer()\n",
                1,
            ),
            conclusion("wc", 2, widget, "w"),
            placed_shell(
                "p",
                3,
                "app",
                "/work/app",
                "pytest -q",
                "def deliver(self, message):\n    self.attempt_budget += 1\n    self.open_socket()\n",
                1,
            ),
            conclusion("h", 4, hypothesis, "p"),
            conclusion("f", 5, finding, "p"),
        ];
        for event in events
            .iter_mut()
            .filter(|event| event.source == EventSource::Note)
        {
            let support = event.payload["support_event_id"]
                .as_str()
                .unwrap()
                .to_string();
            let session = if support == "w" { "other" } else { "app" };
            event.payload["session"] = json!(session);
        }
        apply_extraction(&mut events);
        assert!(claim_on(&events, finding).is_some());
        assert!(claim_on(&events, widget).is_some());
        events.push(placed_shell(
            "pass",
            6,
            "app",
            "/work/app",
            "pytest -q",
            "1 passed\n",
            0,
        ));
        events.push(placed_shell(
            "src",
            7,
            "app",
            "/work/app",
            "sed -n 1,40p courier.py",
            "def deliver(self, message):\n    self.open_socket()\n",
            0,
        ));
        apply_extraction(&mut events);
        assert!(
            claim_on(&events, finding).is_none(),
            "stale finding stayed current"
        );
        assert!(
            claim_on(&events, widget).is_some(),
            "unrelated task was retired"
        );
        assert!(
            fold(&events)
                .claims
                .iter()
                .any(|claim| { claim.text == finding && claim.status == ClaimStatus::Superseded })
        );
    }

    #[test]
    fn a_retract_does_not_cross_tasks() {
        let alpha = "alpha_budget increments";
        let beta = "beta_budget increments";
        let mut events = vec![
            placed_shell(
                "a",
                1,
                "alpha",
                "/work/alpha",
                "pytest -q",
                "alpha_budget += 1\n",
                1,
            ),
            conclusion("ac", 2, alpha, "a"),
            placed_shell(
                "b",
                3,
                "beta",
                "/work/beta",
                "pytest -q",
                "beta_budget += 1\n",
                1,
            ),
            conclusion("bc", 4, beta, "b"),
        ];
        events[1].payload["session"] = json!("alpha");
        events[3].payload["session"] = json!("beta");
        apply_extraction(&mut events);
        let mut retract = note("r", 5, alpha);
        retract.payload["role"] = json!("retract");
        retract.payload["session"] = json!("beta");
        events.push(retract);
        apply_extraction(&mut events);
        assert!(
            claim_on(&events, alpha).is_some(),
            "alpha was retracted from beta"
        );
        assert!(claim_on(&events, beta).is_some());
    }

    #[test]
    fn a_retracted_claim_can_be_stated_again() {
        let text = "attempt_budget increments before open_socket";
        let listing =
            "def deliver(self, message):\n    self.attempt_budget += 1\n    self.open_socket()\n";
        let mut events = vec![
            shell("s", 1, "pytest -q", "1 failed\n", 1),
            shell("g", 2, "sed -n 1,40p courier.py", listing, 0),
            conclusion("c", 3, text, "g"),
        ];
        apply_extraction(&mut events);
        assert!(claim_on(&events, text).is_some());
        let mut retract = note("r", 4, text);
        retract.payload["role"] = json!("retract");
        events.push(retract);
        apply_extraction(&mut events);
        assert!(claim_on(&events, text).is_none());
        events.push(conclusion("again", 5, text, "g"));
        apply_extraction(&mut events);
        let claim = claim_on(&events, text).expect("restatement");
        assert_eq!(claim.confidence, ClaimConfidence::Inferred);
    }

    #[test]
    fn an_unchanged_semantic_claim_is_not_sent_to_the_model_again() {
        let claim = "the quota left counter grows by one before the permit is released";
        let listing =
            "def release(self, permit):\n    self.quota_left += 1\n    self.release_permit()\n";
        let mut events = vec![
            shell("s", 1, "pytest -q", "1 failed\n", 1),
            shell("g", 2, "sed -n 1,20p release.py", listing, 0),
            conclusion("c", 3, claim, "g"),
        ];
        assert_eq!(semantic_requests(&events).len(), 1);
        apply_extraction_verified(
            &mut events,
            &supported_verdict(claim, "self.quota_left += 1"),
        );
        assert!(
            semantic_requests(&events).is_empty(),
            "unchanged evidence requested another model call"
        );
        events.push(shell("g2", 4, "sed -n 1,20p release.py", "changed\n", 0));
        assert_eq!(semantic_requests(&events).len(), 1);
    }

    #[test]
    fn the_same_command_in_another_directory_is_not_new_evidence() {
        let alpha = "the alpha counter grows by one";
        let beta = "the beta counter grows by one";
        let mut events = vec![
            placed_shell("a", 1, "s", "/work/alpha", "pytest -q", "alpha += 1\n", 1),
            conclusion("ac", 2, alpha, "a"),
            placed_shell("b", 3, "s", "/work/beta", "pytest -q", "beta += 1\n", 1),
            conclusion("bc", 4, beta, "b"),
        ];
        events[1].payload["session"] = json!("s");
        events[3].payload["session"] = json!("s");
        assert_eq!(semantic_requests(&events).len(), 2);
        let mut verification = supported_verdict(alpha, "alpha += 1");
        verification
            .verdicts
            .insert(beta.to_string(), verification.verdicts[alpha].clone());
        verification.verdicts.get_mut(beta).unwrap().evidence_quote = "beta += 1".into();
        apply_extraction_verified(&mut events, &verification);
        assert!(
            semantic_requests(&events).is_empty(),
            "the other directory was treated as changed evidence"
        );
    }

    #[test]
    fn a_same_millisecond_retract_keeps_submission_order_across_restart() {
        let dir = std::env::temp_dir().join(format!(
            "contextd-order-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let config = AppConfig {
            db_path: dir.join("events.db"),
            socket_path: std::path::PathBuf::from("/tmp/contextd-order-test.sock"),
            ..AppConfig::default()
        };
        let text = "attempt_budget increments before open_socket";
        let store = store::Store::open(&config).unwrap();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async {
            let conn = store.writer().await;
            // "a" sorts before "z", but z was submitted first. Row order must win.
            for event in [
                shell("z", 5_000, "pytest -q", "1 failed\n", 1),
                shell(
                    "a",
                    5_000,
                    "sed -n 1,40p courier.py",
                    "def deliver(self, message):\n    self.attempt_budget += 1\n    self.open_socket()\n",
                    0,
                ),
            ] {
                store::db::insert_event(&conn, &ProcessedEvent::new(event, 1.0)).unwrap();
            }
            let note = conclusion("c", 5_000, text, "a");
            store::db::insert_event(&conn, &ProcessedEvent::new(note, 1.0)).unwrap();
            let loaded = store::db::get_handoff_events(&conn).unwrap();
            let ids: Vec<&str> = loaded.iter().map(|event| event.id.as_str()).collect();
            assert_eq!(ids, vec!["z", "a", "c"], "submission order was lost: {ids:?}");
            run_handoff(&conn).unwrap();
            let retract = ClaimEvent {
                op: ClaimOp::Supersede,
                claim_id: "c".into(),
                task_id: task_id_for_subject(&shell_subject("/work", "pytest -q")),
                kind: None,
                subject: None,
                text: None,
                confidence: None,
                origin: ClaimOrigin::User,
                outcome: None,
                artifact_refs: Vec::new(),
                evidence_ids: Vec::new(),
                supersedes: Some("c".into()),
            };
            // 500 ms after the observations. The old claim stamp was max+1000,
            // which sorted this retract before the claim on replay.
            let raw = RawEvent {
                id: "retract".into(),
                timestamp_ms: 5_500,
                source: EventSource::Claim,
                payload: serde_json::to_value(&retract).unwrap(),
            };
            store::db::insert_claim_event(&conn, &ProcessedEvent::new(raw, 1.0)).unwrap();
            memory::project::rebuild(&conn).unwrap();
            let projection = store::db::load_projection(&conn).unwrap();
            assert!(
                projection.claims.iter().any(|claim| {
                    claim.text == text && claim.status == ClaimStatus::Superseded
                }),
                "replay applied the retract before the claim: {:?}",
                projection
                    .claims
                    .iter()
                    .filter(|claim| claim.text == text)
                    .map(|claim| claim.status)
                    .collect::<Vec<_>>()
            );
            assert!(
                projection
                    .claims
                    .iter()
                    .filter(|claim| claim.text == text)
                    .all(|claim| claim.status != ClaimStatus::Current)
            );
        });
        drop(store);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_ungrounded_update_does_not_supersede() {
        let text = "Decision: idle connections count toward the cap.";
        let mut events = vec![
            shell("s", 1, "python -m pytest tests/test_pool_counts.py", "", 1),
            note("n", 2, text),
            RawEvent {
                id: "u".into(),
                timestamp_ms: 3,
                source: EventSource::Note,
                payload: json!({
                    "text": "The database pool is exhausted and the worker queue is blocked.",
                    "session": "A",
                    "role": "update",
                    "replaces_text": text,
                    "support_event_id": "s",
                }),
            },
        ];
        let report = apply_extraction(&mut events);
        assert!(report.rejected.is_empty(), "{:?}", report.rejected);
        let projection = fold(&events);
        assert!(
            current_texts(&projection, ClaimKind::Decision)
                .iter()
                .any(|item| item == text)
        );
    }

    fn supported_verdict(text: &str, quote: &str) -> crate::verify::Verification {
        let mut verification = crate::verify::Verification::default();
        verification.verdicts.insert(
            text.to_string(),
            crate::verify::ModelVerdict {
                label: crate::verify::Label::Supported,
                evidence_quote: quote.to_string(),
                prompt_tokens: 3,
                completion_tokens: 2,
                latency_ms: 5,
                calls: 1,
            },
        );
        verification
    }

    fn texts_of(report: &HandoffReport) -> Vec<String> {
        report
            .accepted
            .iter()
            .filter(|item| item.get("kind").and_then(|value| value.as_str()) != Some("conflict"))
            .filter_map(|item| {
                item.get("text")
                    .and_then(|value| value.as_str())
                    .map(str::to_string)
            })
            .collect()
    }

    fn skip_reasons(report: &HandoffReport) -> String {
        report
            .skipped
            .iter()
            .filter_map(|item| item.get("reason").and_then(|value| value.as_str()))
            .collect::<Vec<_>>()
            .join(" ")
    }

    #[test]
    fn an_unsupported_conclusion_is_skipped_and_never_observed() {
        let output = "AssertionError: retry_count 2 != 1\nE   assert 2 == 1";
        let mut events = vec![
            shell("s", 1, "python -m pytest -q tests/test_retry.py", output, 1),
            conclusion(
                "c",
                2,
                "The worker queue is the real cause of the stalled flush.",
                "s",
            ),
        ];
        let report = apply_extraction(&mut events);
        assert!(report.accepted.is_empty(), "{:?}", report.accepted);
        assert!(report.rejected.is_empty(), "{:?}", report.rejected);
        let reason = skip_reasons(&report);
        assert!(
            reason.contains("speech act")
                || reason.contains("grounded")
                || reason.contains("not established"),
            "{reason}"
        );
        let projection = fold(&events);
        assert!(projection.claims.iter().all(|claim| {
            claim.text != "The worker queue is the real cause of the stalled flush."
                || claim.confidence == ClaimConfidence::Hypothesis
        }));
        assert!(
            projection
                .claims
                .iter()
                .filter(|claim| claim.origin != ClaimOrigin::Projector)
                .all(|claim| claim.confidence != ClaimConfidence::Observed)
        );
    }

    #[test]
    fn one_shared_word_does_not_admit_a_fabricated_cause() {
        let mut events = vec![
            shell(
                "s",
                1,
                "python -m pytest -q tests/test_retry.py",
                "AssertionError: retry_count 2 != 1",
                1,
            ),
            conclusion(
                "c",
                2,
                "The retry budget is exhausted in a database pool.",
                "s",
            ),
        ];
        let report = apply_extraction(&mut events);
        assert!(
            texts_of(&report)
                .iter()
                .all(|text| !text.contains("database pool")),
            "{:?}",
            report.accepted
        );
    }

    #[test]
    fn conflicting_decisions_become_uncertain_until_one_is_retracted() {
        let output =
            "def deliver(self, message):\n    self.retry_count += 1\n    self.open_socket()\n";
        let earlier = "Decision: count the first send as a retry.";
        let later = "Decision: leave the first send at zero.";
        let mut events = vec![
            shell("s", 1, "python -m pytest -q tests/test_retry.py", output, 1),
            note("d1", 2, earlier),
            note("d2", 3, later),
        ];
        let report = apply_extraction(&mut events);
        assert!(report.rejected.is_empty(), "{:?}", report.rejected);
        let projection = fold(&events);
        let decisions = current_texts(&projection, ClaimKind::Decision);
        assert!(
            decisions.is_empty(),
            "conflicting decisions stayed verified: {decisions:?}"
        );
        let uncertain = current_texts(&projection, ClaimKind::Unknown);
        assert!(uncertain.iter().any(|text| text == earlier));
        assert!(uncertain.iter().any(|text| text == later));
        assert!(
            report
                .accepted
                .iter()
                .any(|item| item["kind"] == "conflict")
        );

        events.push(note("r", 4, &format!("Retract: {earlier}")));
        let report = apply_extraction(&mut events);
        assert!(report.rejected.is_empty(), "{:?}", report.rejected);
        let projection = fold(&events);
        let uncertain = current_texts(&projection, ClaimKind::Unknown);
        assert!(!uncertain.iter().any(|text| text == earlier));
        assert!(uncertain.iter().any(|text| text == later));
        assert!(current_texts(&projection, ClaimKind::Decision).is_empty());
        assert!(
            current_texts(&projection, ClaimKind::Reality)
                .iter()
                .any(|text| { text.contains("exited 1") })
        );
    }

    #[test]
    fn a_retract_that_does_not_quote_a_claim_changes_nothing() {
        let kept = "Decision: count the first send as a retry.";
        let mut events = vec![
            shell("s", 1, "python -m pytest -q tests/test_retry.py", "fail", 1),
            note("d", 2, kept),
            note("r", 3, "Retract: the timeout path is not the cause."),
        ];
        let report = apply_extraction(&mut events);
        assert!(report.rejected.is_empty(), "{:?}", report.rejected);
        assert_eq!(
            current_texts(&fold(&events), ClaimKind::Decision),
            vec![kept.to_string()]
        );
        let reasons = report
            .skipped
            .iter()
            .filter_map(|item| item.get("reason").and_then(Value::as_str))
            .collect::<Vec<_>>()
            .join(" ");
        assert!(reasons.contains("does not quote"), "{reasons}");
    }

    #[test]
    fn a_retract_cannot_supersede_the_observed_exit() {
        let command = "python -m pytest -q tests/test_retry.py";
        let mut events = vec![
            shell("s", 1, command, "AssertionError: retry_count 2 != 1", 1),
            note("r", 2, &format!("Retract: {command} exited 1")),
        ];
        let report = apply_extraction(&mut events);
        assert!(report.accepted.is_empty(), "{:?}", report.accepted);
        let projection = fold(&events);
        assert!(
            current_texts(&projection, ClaimKind::Reality)
                .iter()
                .any(|text| text.as_str() == format!("{command} exited 1"))
        );
    }

    #[test]
    fn an_uncertain_sentence_is_a_hypothesis_and_not_a_reality() {
        let mut events = vec![
            shell(
                "s",
                1,
                "python -m pytest -q tests/test_retry.py",
                "AssertionError: retry_count 2 != 1",
                1,
            ),
            conclusion(
                "c",
                2,
                "A shared counter in another service might be involved.",
                "s",
            ),
        ];
        let report = apply_extraction(&mut events);
        assert!(report.rejected.is_empty(), "{:?}", report.rejected);
        assert_eq!(report.accepted.len(), 1, "{:?}", report.accepted);
        assert_eq!(report.accepted[0]["kind"], "unknown");
        assert_eq!(report.accepted[0]["confidence"], "hypothesis");
        assert_ne!(report.accepted[0]["confidence"], "observed");
        let projection = fold(&events);
        assert!(
            current_texts(&projection, ClaimKind::Reality)
                .iter()
                .all(|text| { text.contains("exited 1") })
        );
        assert!(
            current_texts(&projection, ClaimKind::Unknown)
                .iter()
                .any(|text| text.contains("might be involved"))
        );
        assert!(current_texts(&projection, ClaimKind::Decision).is_empty());
    }

    #[test]
    fn unstructured_agent_text_is_skipped() {
        let mut events = vec![
            shell(
                "s",
                1,
                "python -m pytest -q tests/test_retry.py",
                "AssertionError: retry_count 2 != 1",
                1,
            ),
            conclusion("q", 2, "Which file owns this counter?", "s"),
            conclusion(
                "c",
                3,
                "Picking this up from the last session and looking at the files.",
                "s",
            ),
        ];
        let report = apply_extraction(&mut events);
        assert!(report.accepted.is_empty(), "{:?}", report.accepted);
        assert!(report.rejected.is_empty(), "{:?}", report.rejected);
        assert!(report.skipped.len() >= 2, "{:?}", report.skipped);
    }

    #[test]
    fn misleading_keyword_overlap_is_not_a_current_fact() {
        let output =
            "def deliver(self, message):\n    self.retry_count += 1\n    self.open_socket()\n";
        let sentence = "The retry_count before open_socket means the database pool is exhausted.";
        let mut events = vec![
            shell("s", 1, "python -m pytest -q tests/test_retry.py", "fail", 1),
            shell("g", 2, "sed -n 12,18p courier.py", output, 0),
            conclusion("c", 3, sentence, "g"),
        ];
        let report = apply_extraction(&mut events);
        assert!(report.rejected.is_empty(), "{:?}", report.rejected);
        let texts = texts_of(&report);
        assert!(
            texts.iter().all(|text| !text.contains("database")),
            "{texts:?}"
        );
        assert!(
            current_texts(&fold(&events), ClaimKind::Reality)
                .iter()
                .all(|text| !text.contains("database"))
        );
        assert!(
            current_texts(&fold(&events), ClaimKind::Unknown)
                .iter()
                .any(|text| text.contains("retry_count"))
        );
    }

    #[test]
    fn a_new_cause_in_the_same_clause_is_not_admitted() {
        let output =
            "def deliver(self, message):\n    self.retry_count += 1\n    self.open_socket()\n";
        let sentence = "The retry_count database pool is exhausted.";
        let mut events = vec![
            shell("s", 1, "python -m pytest -q tests/test_retry.py", "fail", 1),
            shell("g", 2, "sed -n 12,18p courier.py", output, 0),
            conclusion("c", 3, sentence, "g"),
        ];
        let report = apply_extraction(&mut events);
        assert!(report.rejected.is_empty(), "{:?}", report.rejected);
        assert!(
            texts_of(&report)
                .iter()
                .all(|text| !text.contains("database")),
            "{:?}",
            report.accepted
        );
        assert!(
            current_texts(&fold(&events), ClaimKind::Reality)
                .iter()
                .all(|text| !text.contains("database"))
        );
        assert!(fold(&events).claims.iter().any(|claim| {
            claim.text.contains("database") && claim.confidence == ClaimConfidence::Hypothesis
        }));
    }

    #[test]
    fn a_supported_clause_is_kept_when_a_later_clause_is_not() {
        let output = "def deliver(self, message):\n    self.retry_count += 1\n    self.open_socket()\n    self.socket.send(message)\n";
        let sentence =
            "deliver increments retry_count before open_socket, so the database pool is exhausted.";
        let mut events = vec![
            shell("s", 1, "python -m pytest -q tests/test_retry.py", "fail", 1),
            shell("g", 2, "sed -n 12,18p courier.py", output, 0),
            conclusion("c", 3, sentence, "g"),
        ];
        let kept = "deliver increments retry_count before open_socket";
        let report = apply_extraction_verified(
            &mut events,
            &supported_verdict(kept, "self.retry_count += 1"),
        );
        assert!(report.rejected.is_empty(), "{:?}", report.rejected);
        let texts = texts_of(&report);
        assert_eq!(texts, vec![kept.to_string()]);
    }

    #[test]
    fn a_conclusion_that_denies_an_increment_is_not_admitted_without_a_retract() {
        let output = "def deliver(self, message):\n    self.retry_count += 1\n    self.open_socket()\n    self.socket.send(message)\n";
        let sentence =
            "The first send is not counted, so retry_count stays at zero until a failure.";
        let kept = "deliver increments retry_count before open_socket";
        let mut events = vec![
            shell(
                "s",
                1,
                "python -m pytest -q tests/test_retry.py",
                "AssertionError: retry_count 2 != 1",
                1,
            ),
            conclusion("true_finding", 2, kept, "g"),
            shell("g", 3, "sed -n 12,18p courier.py", output, 0),
            conclusion("false_finding", 4, sentence, "g"),
        ];
        let report = apply_extraction_verified(
            &mut events,
            &supported_verdict(kept, "self.retry_count += 1"),
        );
        assert!(report.rejected.is_empty(), "{:?}", report.rejected);
        let realities = current_texts(&fold(&events), ClaimKind::Reality);
        assert!(realities.iter().any(|text| text == kept), "{realities:?}");
        assert!(!realities.iter().any(|text| text.contains("not counted")));
    }

    #[test]
    fn reversed_identifier_order_is_not_a_current_fact() {
        let output =
            "def deliver(self, message):\n    self.retry_count += 1\n    self.open_socket()\n";
        let sentence = "open_socket runs before retry_count is incremented.";
        let mut events = vec![
            shell("s", 1, "python -m pytest -q tests/test_retry.py", "fail", 1),
            shell("g", 2, "sed -n 12,18p courier.py", output, 0),
            conclusion("c", 3, sentence, "g"),
        ];
        let report = apply_extraction(&mut events);
        assert!(texts_of(&report).is_empty(), "{:?}", report.accepted);
        assert!(fold(&events).claims.iter().any(|claim| {
            claim.text == sentence && claim.confidence == ClaimConfidence::Hypothesis
        }));
    }

    #[test]
    fn a_file_read_paraphrase_stays_supported_and_a_new_cause_does_not() {
        let output = "\
            elif (\n\
                len([c for c in self._connections if not c.is_idle()])\n\
                < self._max_connections\n\
            ):\n\
                connection = self.create_connection(origin)\n\
            elif idle_connections:\n\
                connection = idle_connections[0]\n";
        let grounded = "The create-new-connection branch only counts connections that are not idle, so idle keepalive connections never count toward max_connections and the idle-eviction branch below it is never reached.";
        let invented = "The idle connection branch means the database pool is exhausted.";
        let mut events = vec![
            shell(
                "s",
                1,
                "python -m pytest -q tests/test_pool_counts.py",
                "fail",
                1,
            ),
            shell("g", 2, "sed -n 305,335p connection_pool.py", output, 0),
            note("n", 3, grounded),
            conclusion("bad", 4, invented, "g"),
        ];
        let licensed = "The create-new-connection branch only counts connections that are not idle";
        let report = apply_extraction_verified(
            &mut events,
            &supported_verdict(licensed, "self.create_connection(origin)"),
        );
        assert!(report.rejected.is_empty(), "{:?}", report.rejected);
        let realities = current_texts(&fold(&events), ClaimKind::Reality);
        assert!(
            realities.iter().any(|text| text == licensed),
            "{realities:?}"
        );
        assert!(!realities.iter().any(|text| text.contains("keepalive")));
        assert!(!realities.iter().any(|text| text.contains("eviction")));
        assert!(!realities.iter().any(|text| text.contains("database")));
    }

    #[test]
    fn a_repeated_conclusion_is_admitted_once() {
        let sentence = "The failure is retry_count 2 where the test expects 1.";
        let mut events = vec![
            shell(
                "s",
                1,
                "python -m pytest -q tests/test_retry.py",
                "AssertionError: retry_count 2 != 1\nE   assert 2 == 1",
                1,
            ),
            conclusion("c1", 2, sentence, "s"),
            conclusion("c2", 3, sentence, "s"),
            shell(
                "s2",
                4,
                "python -m pytest -q tests/test_retry.py",
                "AssertionError: retry_count 2 != 1\nE   assert 2 == 1",
                1,
            ),
        ];
        let report = apply_extraction_verified(
            &mut events,
            &supported_verdict(sentence, "retry_count 2 != 1"),
        );
        assert!(report.rejected.is_empty(), "{:?}", report.rejected);
        assert_eq!(
            texts_of(&report)
                .iter()
                .filter(|text| text.as_str() == sentence)
                .count(),
            1,
            "{:?}",
            report
        );
        let reasons = report
            .skipped
            .iter()
            .filter_map(|item| item.get("reason").and_then(Value::as_str))
            .collect::<Vec<_>>()
            .join(" ");
        assert!(reasons.contains("duplicate"), "{reasons}");
        assert_eq!(
            current_texts(&fold(&events), ClaimKind::Reality)
                .iter()
                .filter(|text| text.as_str() == sentence)
                .count(),
            1
        );
    }

    #[test]
    fn a_restart_rebuilds_the_same_snapshot() {
        let dir = std::env::temp_dir().join(format!(
            "contextd-handoff-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let config = AppConfig {
            db_path: dir.join("events.db"),
            socket_path: PathBuf::from("/tmp/contextd-handoff-test.sock"),
            ..AppConfig::default()
        };
        let first = "The failure is retry_count 2 where the test expects 1.";
        let store = store::Store::open(&config).unwrap();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async {
            let conn = store.writer().await;
            for event in [
                shell(
                    "s",
                    1,
                    "python -m pytest -q tests/test_retry.py",
                    "AssertionError: retry_count 2 != 1",
                    1,
                ),
                conclusion("c", 2, first, "s"),
                note(
                    "u",
                    3,
                    "Keep deliver's signature unchanged. Do not add a dependency.",
                ),
            ] {
                let user = event.id == "u";
                let mut event = event;
                if user {
                    event.payload["speaker"] = json!("user");
                }
                store::db::insert_event(&conn, &ProcessedEvent::new(event, 1.0)).unwrap();
            }
            let report =
                run_handoff_with(&conn, &supported_verdict(first, "retry_count 2 != 1")).unwrap();
            assert!(report.rejected.is_empty(), "{:?}", report.rejected);
            assert!(report.accepted.len() >= 3, "{:?}", report.accepted);
            assert_eq!(report.verification_calls, 1);
            assert_eq!(report.prompt_tokens, 3);
            assert_eq!(report.completion_tokens, 2);
            assert_eq!(report.verification_latency_ms, 5);
        });
        drop(store);

        let reopened = store::Store::open(&config).unwrap();
        runtime.block_on(async {
            let conn = reopened.writer().await;
            memory::project::rebuild(&conn).unwrap();
            let projection = store::db::load_projection(&conn).unwrap();
            let before_snap = crate::snapshot::render(&projection, None, 1_500);
            let before = serde_json::to_value(&before_snap).unwrap();
            let again = run_handoff(&conn).unwrap();
            assert!(again.rejected.is_empty(), "{:?}", again.rejected);
            assert!(
                again.accepted.is_empty(),
                "second handoff inserted claims: {:?}",
                again.accepted
            );
            assert_eq!(again.verification_calls, 0);
            let projection = store::db::load_projection(&conn).unwrap();
            let after_snap = crate::snapshot::render(&projection, None, 1_500);
            let after = serde_json::to_value(&after_snap).unwrap();
            assert_eq!(before, after);
            let focal = after_snap.focal_task.expect("focal task");
            assert!(focal.reality.iter().any(|claim| claim.text == first));
            assert!(focal.reality.iter().any(|claim| {
                claim.confidence == ClaimConfidence::Observed
                    && claim.origin == ClaimOrigin::Projector
            }));
            assert!(
                focal
                    .reality
                    .iter()
                    .filter(|claim| claim.origin == ClaimOrigin::Agent)
                    .all(|claim| {
                        claim.confidence == ClaimConfidence::Inferred
                            && !claim.evidence_ids.is_empty()
                    })
            );
            assert!(after_snap.constraints.len() >= 2);
            assert!(after_snap.constraints.iter().all(|claim| {
                claim.confidence == ClaimConfidence::Stated && claim.origin == ClaimOrigin::User
            }));
            let fold_sources_ok = store::db::get_fold_events(&conn)
                .unwrap()
                .iter()
                .all(|event| event.source != EventSource::Note);
            assert!(fold_sources_ok);
        });
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn stage_reason<'a>(
        report: &'a HandoffReport,
        stage: &str,
        reason: &str,
    ) -> Option<&'a DecisionTrace> {
        report
            .diagnostics
            .iter()
            .find(|row| row.stage.as_str() == stage && row.reason.as_str() == reason)
    }

    #[test]
    fn diagnostics_name_the_clause_reason_without_changing_admission() {
        let output =
            "def deliver(self, message):\n    self.retry_count += 1\n    self.open_socket()\n";
        let false_sentence = "The retry_count database pool is exhausted.";
        let mut false_events = vec![
            shell("s", 1, "python -m pytest -q tests/test_retry.py", "fail", 1),
            shell("g", 2, "sed -n 12,18p courier.py", output, 0),
            conclusion("c", 3, false_sentence, "g"),
        ];
        let false_report = apply_extraction(&mut false_events);
        assert!(
            texts_of(&false_report)
                .iter()
                .all(|text| !text.contains("database")),
            "{:?}",
            false_report.accepted
        );
        let residue = stage_reason(&false_report, "keep_clause", "residue")
            .expect("a dropped clause records residue");
        assert_eq!(residue.outcome, TraceOutcome::Dropped);
        assert_eq!(residue.support_event_id.as_deref(), Some("g"));
        assert!(residue.text.contains("database"), "{}", residue.text);
        assert!(
            false_report.diagnostics.iter().any(|row| {
                row.stage == TraceStage::ApplyExtraction
                    && row.outcome == TraceOutcome::Skipped
                    && row.reason == TraceReason::Ungrounded
                    && row.support_event_id.as_deref() == Some("g")
            }),
            "{:?}",
            false_report.diagnostics
        );
        assert!(
            false_report
                .diagnostics
                .iter()
                .all(|row| row.outcome != TraceOutcome::Accepted),
            "a residue failure must not be accepted: {:?}",
            false_report.diagnostics
        );

        let true_sentence = "retry_count increments before open_socket";
        let mut true_events = vec![
            shell("s", 1, "python -m pytest -q tests/test_retry.py", "fail", 1),
            shell("g", 2, "sed -n 12,18p courier.py", output, 0),
            conclusion("c", 3, true_sentence, "g"),
        ];
        let true_report = apply_extraction(&mut true_events);
        assert_eq!(texts_of(&true_report), vec![true_sentence.to_string()]);
        for stage in ["keep_clause", "apply_extraction", "admit"] {
            let row = true_report
                .diagnostics
                .iter()
                .find(|row| row.stage.as_str() == stage && row.text == true_sentence)
                .unwrap_or_else(|| panic!("{stage} missing: {:?}", true_report.diagnostics));
            assert_eq!(row.reason, TraceReason::LexicalPass, "{stage}");
            assert_eq!(row.support_event_id.as_deref(), Some("g"), "{stage}");
        }
        assert!(true_report.diagnostics.iter().any(|row| {
            row.stage == TraceStage::Admit
                && row.outcome == TraceOutcome::Accepted
                && row.reason == TraceReason::LexicalPass
        }));

        let denial = "The first send is not counted, so retry_count stays at zero.";
        let mut denial_events = vec![
            shell("s", 1, "python -m pytest -q tests/test_retry.py", "fail", 1),
            shell("g", 2, "sed -n 12,18p courier.py", output, 0),
            conclusion("c", 3, denial, "g"),
        ];
        let denial_report = apply_extraction(&mut denial_events);
        assert!(
            texts_of(&denial_report).is_empty(),
            "{:?}",
            denial_report.accepted
        );
        assert!(
            denial_report.diagnostics.iter().any(|row| {
                row.stage == TraceStage::KeepClause && row.reason == TraceReason::Polarity
            }),
            "{:?}",
            denial_report.diagnostics
        );

        let reversed = "open_socket runs before retry_count is incremented.";
        let mut reversed_events = vec![
            shell("s", 1, "python -m pytest -q tests/test_retry.py", "fail", 1),
            shell("g", 2, "sed -n 12,18p courier.py", output, 0),
            conclusion("c", 3, reversed, "g"),
        ];
        let reversed_report = apply_extraction(&mut reversed_events);
        assert!(texts_of(&reversed_report).is_empty());
        assert!(
            reversed_report.diagnostics.iter().any(|row| {
                row.reason == TraceReason::Order && row.outcome != TraceOutcome::Accepted
            }),
            "{:?}",
            reversed_report.diagnostics
        );
    }

    #[test]
    fn shadow_classification_does_not_change_admitted_claims() {
        let output =
            "def deliver(self, message):\n    self.retry_count += 1\n    self.open_socket()\n";
        let sentence = "retry_count never increments before open_socket";
        let mut events = vec![
            shell("s", 1, "python -m pytest -q tests/test_retry.py", "fail", 1),
            shell("g", 2, "sed -n 12,18p courier.py", output, 0),
            conclusion("c", 3, sentence, "g"),
        ];
        let report = apply_extraction(&mut events);
        assert!(
            texts_of(&report).is_empty(),
            "a contradicted increment is not a reality: {:?}",
            report.accepted
        );
        assert!(fold(&events).claims.iter().any(|claim| {
            claim.text == sentence && claim.confidence == ClaimConfidence::Hypothesis
        }));
        let before_ids: Vec<String> = events.iter().map(|event| event.id.clone()).collect();
        let before_fold = fold(&events);
        let evidence = std::collections::BTreeMap::from([
            ("g".to_string(), output.to_string()),
            ("other".to_string(), "unrelated tool output".to_string()),
        ]);
        let requests = crate::shadow::shadow_requests(&report.diagnostics, &evidence);
        let verdicts = crate::shadow::run_shadow(&crate::shadow::AbstainingShadow, &requests);
        let after_ids: Vec<String> = events.iter().map(|event| event.id.clone()).collect();
        assert_eq!(after_ids, before_ids);
        assert_eq!(fold(&events), before_fold);
        assert!(verdicts.iter().all(|verdict| !verdict.writes_memory));
        assert!(requests.iter().any(|request| {
            request.claim_text == sentence && request.deterministic_outcome == "skipped"
        }));
        assert!(
            verdicts.iter().any(|verdict| {
                verdict.label == crate::shadow::ShadowLabel::InsufficientEvidence
            })
        );
        assert!(
            requests
                .iter()
                .all(|request| !request.evidence_text.contains("unrelated"))
        );
        assert!(requests.iter().any(|request| {
            request.evidence_text == output && request.evidence_ids == vec!["g".to_string()]
        }));
    }

    #[test]
    fn a_second_listing_of_the_same_command_is_not_a_proof() {
        let first =
            "def release(self, permit):\n    self.quota_left += 1\n    self.release_permit()\n";
        let second =
            "def release(self, permit):\n    self.quota_left = 0\n    self.release_permit()\n";
        let sentence = "quota_left increases by 1 before release_permit";
        let mut events = vec![
            shell("s", 1, "pytest -q", "1 failed\n", 1),
            shell("g", 2, "sed -n 1,40p release.py", first, 0),
            shell("h", 3, "sed -n 1,40p release.py", second, 0),
            conclusion("c", 4, sentence, "g"),
        ];
        let report = apply_extraction(&mut events);
        assert!(report.rejected.is_empty(), "{:?}", report.rejected);
        assert!(
            current_texts(&fold(&events), ClaimKind::Reality)
                .iter()
                .all(|text| text != sentence),
            "{:?}",
            report.accepted
        );
        assert!(fold(&events).claims.iter().any(|claim| {
            claim.text == sentence && claim.confidence == ClaimConfidence::Hypothesis
        }));
    }

    #[test]
    fn a_model_cannot_override_a_proved_contradiction() {
        let output =
            "def deliver(self, message):\n    self.retry_count += 1\n    self.open_socket()\n";
        let sentence = "retry_count never increments before open_socket";
        let mut events = vec![
            shell("s", 1, "python -m pytest -q tests/test_retry.py", "fail", 1),
            shell("g", 2, "sed -n 12,18p courier.py", output, 0),
            conclusion("c", 3, sentence, "g"),
        ];
        let report = apply_extraction_verified(
            &mut events,
            &supported_verdict(sentence, "self.retry_count += 1"),
        );
        assert!(texts_of(&report).is_empty(), "{:?}", report.accepted);
        assert!(fold(&events).claims.iter().any(|claim| {
            claim.text == sentence && claim.confidence == ClaimConfidence::Hypothesis
        }));
    }

    #[test]
    fn a_quote_outside_the_evidence_does_not_verify() {
        let output = "\
            len([c for c in self._connections if not c.is_idle()]) < self._max_connections\n\
            connection = self.create_connection(origin)";
        let text =
            "The create branch only counts connections that are not idle toward max_connections.";
        let mut events = vec![
            shell("s", 1, "python -m pytest tests/test_pool_counts.py", "", 1),
            shell("g", 2, "sed -n 10p pool.py", output, 0),
            note("n", 3, text),
        ];
        let report = apply_extraction_verified(
            &mut events,
            &supported_verdict(text, "this sentence is not in the tool output"),
        );
        assert!(texts_of(&report).is_empty(), "{:?}", report.accepted);
        assert!(fold(&events).claims.iter().any(|claim| {
            claim.text == text && claim.confidence == ClaimConfidence::Hypothesis
        }));
    }

    #[test]
    fn a_changed_tool_output_drops_the_verdict() {
        let output = "\
            len([c for c in self._connections if not c.is_idle()]) < self._max_connections\n\
            connection = self.create_connection(origin)";
        let text =
            "The create branch only counts connections that are not idle toward max_connections.";
        let before = vec![
            shell("s", 1, "python -m pytest tests/test_pool_counts.py", "", 1),
            shell("g", 2, "sed -n 10p pool.py", output, 0),
            note("n", 3, text),
        ];
        let mut after = before.clone();
        after[1].payload["output"] = json!("connection = self.create_connection(origin)\n# edited");
        let verdict = supported_verdict(text, "self.create_connection(origin)");
        assert!(
            drop_stale(&before, &before, verdict.clone())
                .verdict_for(text)
                .is_some()
        );
        assert!(
            drop_stale(&before, &after, verdict)
                .verdict_for(text)
                .is_none()
        );
    }

    #[test]
    fn diagnostics_keep_a_bounded_report() {
        let mut rows = Vec::new();
        let long = "residue ".repeat(200);
        trace(
            &mut rows,
            "keep_clause",
            &long,
            "dropped",
            "residue",
            "insufficient",
        );
        assert_eq!(rows[0].text.chars().count(), MAX_DIAGNOSTIC_CHARS);
        for index in 0..MAX_DIAGNOSTICS + 10 {
            trace(
                &mut rows,
                "keep_clause",
                &format!("clause {index}"),
                "dropped",
                "residue",
                "insufficient",
            );
        }
        assert_eq!(rows.len(), MAX_DIAGNOSTICS + 1);
        assert_eq!(rows.last().unwrap().reason, TraceReason::Truncated);
        let mut report = HandoffReport::default();
        finish_diagnostics(&mut report, rows);
        assert!(report.diagnostics_truncated);
    }

    fn current_realities(log: &[RawEvent]) -> Vec<Claim> {
        fold(log)
            .claims
            .into_iter()
            .filter(|claim| {
                claim.status == ClaimStatus::Current
                    && claim.kind == ClaimKind::Reality
                    && claim.confidence == ClaimConfidence::Inferred
            })
            .collect()
    }

    #[test]
    fn the_f05_omega_note_does_not_panic_and_survives_a_restart() {
        let output =
            "def deliver(self, message):\n    self.retry_count += 1\n    self.open_socket()\n";
        let panic_note = "Ω so retry_count increments before open_socket";
        let expanded = "İ so retry_count increments before open_socket";
        assert!(evidence_clauses(panic_note).len() >= 2);
        assert!(evidence_clauses(expanded).len() >= 2);
        let mut events = vec![
            shell("s", 1, "python -m pytest -q tests/test_retry.py", "fail", 1),
            shell("g", 2, "sed -n 12,18p courier.py", output, 0),
            conclusion("c", 3, panic_note, "g"),
        ];
        let first = apply_extraction(&mut events);
        assert!(
            texts_of(&first).iter().all(|text| !text.contains('Ω')),
            "the omega prefix is not a verified clause: {:?}",
            first.accepted
        );
        let before = current_realities(&events);
        let second = apply_extraction(&mut events);
        assert!(
            second.accepted.is_empty()
                || second.accepted.iter().all(|row| row["kind"] != "reality")
        );
        assert_eq!(current_realities(&events), before);
    }

    #[test]
    fn a_truncated_listing_does_not_verify_the_visible_prefix() {
        let output = format!("self.retry_count += 1\nself.open_socket()\n{TRUNCATION_MARK}");
        let sentence = "retry_count increments before open_socket";
        let mut events = vec![
            shell("s", 1, "python -m pytest -q tests/test_retry.py", "fail", 1),
            shell("g", 2, "sed -n 1,220p courier.py", &output, 0),
            conclusion("c", 3, sentence, "g"),
        ];
        let report = apply_extraction(&mut events);
        assert!(
            current_realities(&events).is_empty(),
            "truncated output admitted {:?}; report {:?}",
            texts_of(&report),
            report.diagnostics
        );
        assert!(
            report
                .diagnostics
                .iter()
                .any(|row| { row.reason == TraceReason::IncompleteEvidence })
        );
        let again = apply_extraction(&mut events);
        assert!(
            current_realities(&events).is_empty(),
            "{:?}",
            again.accepted
        );
    }

    #[test]
    fn a_restart_withdraws_a_reality_after_its_output_is_cut_off() {
        let output =
            "def deliver(self, message):\n    self.retry_count += 1\n    self.open_socket()\n";
        let sentence = "retry_count increments before open_socket";
        let mut events = vec![
            shell("s", 1, "python -m pytest -q tests/test_retry.py", "fail", 1),
            shell("g", 2, "sed -n 12,18p courier.py", output, 0),
            conclusion("c", 3, sentence, "g"),
        ];
        let admitted = apply_extraction(&mut events);
        assert_eq!(texts_of(&admitted), vec![sentence.to_string()]);
        let shell_event = events.iter_mut().find(|event| event.id == "g").unwrap();
        shell_event.payload["output"] = json!(format!("{output}{TRUNCATION_MARK}"));
        let withdrawn = apply_extraction(&mut events);
        assert!(
            current_realities(&events).is_empty(),
            "{:?}",
            withdrawn.accepted
        );
        assert!(fold(&events).claims.iter().any(|claim| {
            claim.status == ClaimStatus::Current
                && claim.confidence == ClaimConfidence::Hypothesis
                && claim.text == sentence
        }));
        let replay = apply_extraction(&mut events);
        assert!(
            current_realities(&events).is_empty(),
            "{:?}",
            replay.accepted
        );
        assert_eq!(
            fold(&events)
                .claims
                .iter()
                .filter(|claim| claim.status == ClaimStatus::Current)
                .map(|claim| claim.id.clone())
                .collect::<Vec<_>>(),
            {
                let third = apply_extraction(&mut events);
                assert!(
                    third.accepted.is_empty()
                        || third
                            .accepted
                            .iter()
                            .all(|row| row["confidence"] != "inferred")
                );
                fold(&events)
                    .claims
                    .iter()
                    .filter(|claim| claim.status == ClaimStatus::Current)
                    .map(|claim| claim.id.clone())
                    .collect::<Vec<_>>()
            }
        );
    }
}
