//! `handoff/v1` packet schema: creation, validation, JSON / Markdown rendering
//! and token-budget estimation.

use crate::tokens::{estimate_tokens, js_string};
use crate::util::{iso_string, js_f64_string, now_ms, parse_iso_ms, utc_yyyymmdd};
use serde::{Deserialize, Serialize};
use serde_json::Value;

pub const HANDOFF_VERSION: u32 = 1;
pub const DEFAULT_HANDOFF_TOKEN_BUDGET: i64 = 2000;

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct TouchedFile {
    pub path: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub change: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub why: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct HandoffDecision {
    pub decision: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rationale: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub alternatives: Option<Vec<String>>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct FailedAttempt {
    pub attempt: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lesson: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct NextStep {
    pub step: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub priority: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct HandoffTokenBudget {
    /// Maximum tokens the receiving agent should spend reading this packet.
    pub limit: i64,
    /// Estimated tokens of the packet body (Markdown, excluding the budget line itself).
    pub used: i64,
    pub remaining: i64,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct HandoffPacket {
    pub version: u32,
    pub id: String,
    pub created_at: String,
    pub from: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub to: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project: Option<String>,
    pub goal: String,
    pub touched_files: Vec<TouchedFile>,
    pub decisions: Vec<HandoffDecision>,
    pub failed_attempts: Vec<FailedAttempt>,
    pub next_steps: Vec<NextStep>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub open_questions: Option<Vec<String>>,
    pub token_budget: HandoffTokenBudget,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HandoffValidation {
    pub valid: bool,
    pub errors: Vec<String>,
    pub warnings: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub estimated_tokens: Option<i64>,
}

#[derive(Clone, Debug, Default)]
pub struct HandoffCreateOptions {
    pub now: Option<i64>,
    pub id: Option<String>,
}

fn clean(value: Option<&Value>) -> Option<String> {
    match value {
        Some(Value::String(s)) => {
            let t = s.trim();
            if t.is_empty() {
                None
            } else {
                Some(t.to_string())
            }
        }
        _ => None,
    }
}

fn clean_str(value: &str) -> Option<String> {
    let t = value.trim();
    if t.is_empty() {
        None
    } else {
        Some(t.to_string())
    }
}

fn clean_list(value: Option<&Value>) -> Vec<String> {
    match value {
        Some(Value::Array(items)) => items.iter().filter_map(|item| clean(Some(item))).collect(),
        _ => Vec::new(),
    }
}

fn normalize_touched_files(value: Option<&Value>) -> Vec<TouchedFile> {
    let items = match value {
        Some(Value::Array(items)) => items,
        _ => return Vec::new(),
    };
    let mut out = Vec::new();
    for item in items {
        if let Value::String(s) = item {
            if let Some(p) = clean_str(s) {
                out.push(TouchedFile {
                    path: p,
                    change: None,
                    why: None,
                });
            }
            continue;
        }
        let obj = match item.as_object() {
            Some(o) => o,
            None => continue,
        };
        let path = match clean(obj.get("path")) {
            Some(p) => p,
            None => continue,
        };
        out.push(TouchedFile {
            path,
            change: clean(obj.get("change")),
            why: clean(obj.get("why")),
        });
    }
    out
}

fn normalize_decisions(value: Option<&Value>) -> Vec<HandoffDecision> {
    let items = match value {
        Some(Value::Array(items)) => items,
        _ => return Vec::new(),
    };
    let mut out = Vec::new();
    for item in items {
        if let Value::String(s) = item {
            if let Some(d) = clean_str(s) {
                out.push(HandoffDecision {
                    decision: d,
                    rationale: None,
                    alternatives: None,
                });
            }
            continue;
        }
        let obj = match item.as_object() {
            Some(o) => o,
            None => continue,
        };
        let decision = match clean(obj.get("decision")) {
            Some(d) => d,
            None => continue,
        };
        let alternatives = clean_list(obj.get("alternatives"));
        out.push(HandoffDecision {
            decision,
            rationale: clean(obj.get("rationale")),
            alternatives: if alternatives.is_empty() {
                None
            } else {
                Some(alternatives)
            },
        });
    }
    out
}

fn normalize_failed_attempts(value: Option<&Value>) -> Vec<FailedAttempt> {
    let items = match value {
        Some(Value::Array(items)) => items,
        _ => return Vec::new(),
    };
    let mut out = Vec::new();
    for item in items {
        if let Value::String(s) = item {
            if let Some(a) = clean_str(s) {
                out.push(FailedAttempt {
                    attempt: a,
                    error: None,
                    lesson: None,
                });
            }
            continue;
        }
        let obj = match item.as_object() {
            Some(o) => o,
            None => continue,
        };
        let attempt = match clean(obj.get("attempt")).or_else(|| clean(obj.get("error"))) {
            Some(a) => a,
            None => continue,
        };
        out.push(FailedAttempt {
            attempt,
            error: clean(obj.get("error")),
            lesson: clean(obj.get("lesson")),
        });
    }
    out
}

fn normalize_next_steps(value: Option<&Value>) -> Vec<NextStep> {
    let items = match value {
        Some(Value::Array(items)) => items,
        _ => return Vec::new(),
    };
    let mut out = Vec::new();
    for item in items {
        if let Value::String(s) = item {
            if let Some(step) = clean_str(s) {
                out.push(NextStep {
                    step,
                    priority: None,
                });
            }
            continue;
        }
        let obj = match item.as_object() {
            Some(o) => o,
            None => continue,
        };
        let step = match clean(obj.get("step")) {
            Some(s) => s,
            None => continue,
        };
        let priority = match obj.get("priority").and_then(|v| v.as_str()) {
            Some(p @ ("high" | "medium" | "low")) => Some(p.to_string()),
            _ => None,
        };
        out.push(NextStep { step, priority });
    }
    out
}

fn read_limit(value: Option<&Value>) -> Result<i64, String> {
    let raw = match value {
        None | Some(Value::Null) => return Ok(DEFAULT_HANDOFF_TOKEN_BUDGET),
        Some(v) => v,
    };
    let limit_val = match raw {
        Value::Object(obj) => obj.get("limit"),
        other => Some(other),
    };
    match limit_val {
        Some(Value::Number(n)) => {
            let f = n.as_f64().unwrap_or(f64::NAN);
            if !f.is_finite() || f <= 0.0 {
                return Err("tokenBudget limit must be a positive number".to_string());
            }
            Ok(f.floor() as i64)
        }
        _ => Err("tokenBudget limit must be a positive number".to_string()),
    }
}

/// `ho_YYYYMMDD_xxxxxx` (UTC date + 3 random bytes).
pub fn generate_handoff_id(now: i64) -> String {
    let date = utc_yyyymmdd(now);
    let mut bytes = [0u8; 3];
    if getrandom::getrandom(&mut bytes).is_err() {
        let seed = (now as u128) ^ ((std::process::id() as u128) << 32);
        bytes = [seed as u8, (seed >> 8) as u8, (seed >> 16) as u8];
    }
    format!("ho_{}_{}", date, hex::encode(bytes))
}

/// Build a standard handoff packet. The token budget is computed from the
/// Markdown body so it reflects what the receiving agent actually reads.
pub fn create_handoff_packet(input: &Value, now: i64) -> Result<HandoffPacket, String> {
    create_handoff_packet_with_options(
        input,
        HandoffCreateOptions {
            now: Some(now),
            id: None,
        },
    )
}

pub fn create_handoff_packet_with_options(
    input: &Value,
    options: HandoffCreateOptions,
) -> Result<HandoffPacket, String> {
    let empty = serde_json::Map::new();
    let record = input.as_object().unwrap_or(&empty);
    let now = options.now.unwrap_or_else(now_ms);

    let goal = clean(record.get("goal"))
        .ok_or_else(|| "Handoff input requires a non-empty \"goal\" string".to_string())?;

    let limit = read_limit(record.get("tokenBudget"))?;
    let from = clean(record.get("from")).unwrap_or_else(|| "claude-code".to_string());
    let id = options
        .id
        .as_deref()
        .and_then(clean_str)
        .or_else(|| clean(record.get("id")))
        .unwrap_or_else(|| generate_handoff_id(now));

    let mut packet = HandoffPacket {
        version: HANDOFF_VERSION,
        id,
        created_at: iso_string(now),
        from,
        to: clean(record.get("to")),
        project: clean(record.get("project")),
        goal,
        touched_files: normalize_touched_files(record.get("touchedFiles")),
        decisions: normalize_decisions(record.get("decisions")),
        failed_attempts: normalize_failed_attempts(record.get("failedAttempts")),
        next_steps: normalize_next_steps(record.get("nextSteps")),
        open_questions: None,
        token_budget: HandoffTokenBudget {
            limit,
            used: 0,
            remaining: limit,
        },
    };

    let open_questions = clean_list(record.get("openQuestions"));
    if !open_questions.is_empty() {
        packet.open_questions = Some(open_questions);
    }

    let used = estimate_handoff_tokens(&packet) as i64;
    packet.token_budget = HandoffTokenBudget {
        limit,
        used,
        remaining: limit - used,
    };
    Ok(packet)
}

fn non_empty(value: &Option<String>) -> Option<&str> {
    value.as_deref().filter(|s| !s.is_empty())
}

fn render_markdown(packet: &HandoffPacket, include_budget: bool) -> String {
    let mut lines: Vec<String> = Vec::new();
    lines.push(format!("# Ctxra handoff packet · {}", packet.id));
    lines.push(String::new());
    let from_line = match &packet.to {
        Some(to) => format!("**From:** {} → {}", packet.from, to),
        None => format!("**From:** {}", packet.from),
    };
    lines.push(from_line);
    if let Some(project) = &packet.project {
        lines.push(format!("**Project:** {}", project));
    }
    lines.push(format!("**Created:** {}", packet.created_at));
    if include_budget {
        let b = &packet.token_budget;
        lines.push(format!(
            "**Token budget:** {} / {} tokens used ({} left)",
            b.used, b.limit, b.remaining
        ));
    }
    lines.push(String::new());

    lines.push("## Goal".to_string());
    lines.push(String::new());
    lines.push(packet.goal.clone());
    lines.push(String::new());

    if !packet.decisions.is_empty() {
        lines.push("## Decisions".to_string());
        lines.push(String::new());
        for (index, d) in packet.decisions.iter().enumerate() {
            let mut line = format!("{}. **{}**", index + 1, d.decision);
            if let Some(rationale) = non_empty(&d.rationale) {
                line.push_str(&format!(" — {}", rationale));
            }
            lines.push(line);
            if let Some(alts) = &d.alternatives {
                if !alts.is_empty() {
                    lines.push(format!("   - Rejected: {}", alts.join("; ")));
                }
            }
        }
        lines.push(String::new());
    }

    if !packet.touched_files.is_empty() {
        lines.push("## Touched files".to_string());
        lines.push(String::new());
        for file in &packet.touched_files {
            let mut line = format!("- `{}`", file.path);
            if let Some(change) = non_empty(&file.change) {
                line.push_str(&format!(" — {}", change));
            }
            if let Some(why) = non_empty(&file.why) {
                line.push_str(&format!(" *(why: {})*", why));
            }
            lines.push(line);
        }
        lines.push(String::new());
    }

    if !packet.failed_attempts.is_empty() {
        lines.push("## Failed attempts (do not repeat)".to_string());
        lines.push(String::new());
        for item in &packet.failed_attempts {
            let mut line = format!("- **{}**", item.attempt);
            if let Some(error) = non_empty(&item.error) {
                line.push_str(&format!(" — {}", error));
            }
            if let Some(lesson) = non_empty(&item.lesson) {
                line.push_str(&format!(" *(lesson: {})*", lesson));
            }
            lines.push(line);
        }
        lines.push(String::new());
    }

    if !packet.next_steps.is_empty() {
        lines.push("## Next steps".to_string());
        lines.push(String::new());
        for (index, item) in packet.next_steps.iter().enumerate() {
            let tag = match non_empty(&item.priority) {
                Some(priority) => format!("**[{}]** ", priority),
                None => String::new(),
            };
            lines.push(format!("{}. {}{}", index + 1, tag, item.step));
        }
        lines.push(String::new());
    }

    if let Some(questions) = &packet.open_questions {
        if !questions.is_empty() {
            lines.push("## Open questions".to_string());
            lines.push(String::new());
            for question in questions {
                lines.push(format!("- {}", question));
            }
            lines.push(String::new());
        }
    }

    let joined = lines.join("\n");
    format!("{}\n", joined.trim_end())
}

/// The packet as Markdown, ready to paste into the next agent's first message.
pub fn handoff_to_markdown(packet: &HandoffPacket) -> String {
    render_markdown(packet, true)
}

pub fn handoff_to_json(packet: &HandoffPacket) -> String {
    format!(
        "{}\n",
        serde_json::to_string_pretty(packet).unwrap_or_else(|_| "{}".to_string())
    )
}

/// Estimated tokens of the packet body (Markdown without the token-budget
/// line, whose digits would otherwise make the estimate self-referential).
pub fn estimate_handoff_tokens(packet: &HandoffPacket) -> u64 {
    estimate_tokens(&render_markdown(packet, false))
}

fn validate_touched_files(value: Option<&Value>, errors: &mut Vec<String>) {
    let items = match value {
        Some(Value::Array(items)) => items,
        _ => {
            errors.push("touchedFiles must be an array".to_string());
            return;
        }
    };
    for (index, item) in items.iter().enumerate() {
        let obj = match item.as_object() {
            Some(o) if matches!(o.get("path"), Some(Value::String(s)) if !s.trim().is_empty()) => o,
            _ => {
                errors.push(format!(
                    "touchedFiles[{index}] must be an object with a non-empty path"
                ));
                continue;
            }
        };
        if let Some(v) = obj.get("change") {
            if !v.is_string() {
                errors.push(format!("touchedFiles[{index}].change must be a string"));
            }
        }
        if let Some(v) = obj.get("why") {
            if !v.is_string() {
                errors.push(format!("touchedFiles[{index}].why must be a string"));
            }
        }
    }
}

fn validate_decisions(value: Option<&Value>, errors: &mut Vec<String>) {
    let items = match value {
        Some(Value::Array(items)) => items,
        _ => {
            errors.push("decisions must be an array".to_string());
            return;
        }
    };
    for (index, item) in items.iter().enumerate() {
        let obj = match item.as_object() {
            Some(o) if matches!(o.get("decision"), Some(Value::String(s)) if !s.trim().is_empty()) => {
                o
            }
            _ => {
                errors.push(format!(
                    "decisions[{index}] must be an object with a non-empty decision"
                ));
                continue;
            }
        };
        if let Some(v) = obj.get("rationale") {
            if !v.is_string() {
                errors.push(format!("decisions[{index}].rationale must be a string"));
            }
        }
        if let Some(v) = obj.get("alternatives") {
            let ok = v
                .as_array()
                .map_or(false, |a| a.iter().all(|x| x.is_string()));
            if !ok {
                errors.push(format!(
                    "decisions[{index}].alternatives must be an array of strings"
                ));
            }
        }
    }
}

fn validate_failed_attempts(value: Option<&Value>, errors: &mut Vec<String>) {
    let items = match value {
        Some(Value::Array(items)) => items,
        _ => {
            errors.push("failedAttempts must be an array".to_string());
            return;
        }
    };
    for (index, item) in items.iter().enumerate() {
        let obj = match item.as_object() {
            Some(o) if matches!(o.get("attempt"), Some(Value::String(s)) if !s.trim().is_empty()) => {
                o
            }
            _ => {
                errors.push(format!(
                    "failedAttempts[{index}] must be an object with a non-empty attempt"
                ));
                continue;
            }
        };
        if let Some(v) = obj.get("error") {
            if !v.is_string() {
                errors.push(format!("failedAttempts[{index}].error must be a string"));
            }
        }
        if let Some(v) = obj.get("lesson") {
            if !v.is_string() {
                errors.push(format!("failedAttempts[{index}].lesson must be a string"));
            }
        }
    }
}

fn validate_next_steps(value: Option<&Value>, errors: &mut Vec<String>) {
    let items = match value {
        Some(Value::Array(items)) => items,
        _ => {
            errors.push("nextSteps must be an array".to_string());
            return;
        }
    };
    for (index, item) in items.iter().enumerate() {
        let obj = match item.as_object() {
            Some(o) if matches!(o.get("step"), Some(Value::String(s)) if !s.trim().is_empty()) => o,
            _ => {
                errors.push(format!(
                    "nextSteps[{index}] must be an object with a non-empty step"
                ));
                continue;
            }
        };
        if let Some(v) = obj.get("priority") {
            match v.as_str() {
                Some("high" | "medium" | "low") => {}
                _ => errors.push(format!(
                    "nextSteps[{index}].priority must be \"high\", \"medium\", or \"low\""
                )),
            }
        }
    }
}

/// Validate a handoff packet JSON value against the v0.1 schema and token budget.
pub fn validate_handoff_packet(input: &Value) -> HandoffValidation {
    let mut errors: Vec<String> = Vec::new();
    let mut warnings: Vec<String> = Vec::new();

    let obj = match input.as_object() {
        Some(o) => o,
        None => {
            return HandoffValidation {
                valid: false,
                errors: vec!["packet must be a JSON object".to_string()],
                warnings,
                estimated_tokens: None,
            }
        }
    };

    if obj.get("version").and_then(|v| v.as_f64()) != Some(HANDOFF_VERSION as f64) {
        errors.push(format!("version must be {}", HANDOFF_VERSION));
    }
    if !matches!(obj.get("id"), Some(Value::String(s)) if !s.trim().is_empty()) {
        errors.push("id must be a non-empty string".to_string());
    }
    let created_ok =
        matches!(obj.get("createdAt"), Some(Value::String(s)) if parse_iso_ms(s).is_some());
    if !created_ok {
        errors.push("createdAt must be an ISO timestamp".to_string());
    }
    if !matches!(obj.get("from"), Some(Value::String(s)) if !s.trim().is_empty()) {
        errors.push("from must be a non-empty string".to_string());
    }
    if let Some(v) = obj.get("to") {
        if !matches!(v, Value::String(s) if !s.trim().is_empty()) {
            errors.push("to must be a non-empty string when present".to_string());
        }
    }
    if let Some(v) = obj.get("project") {
        if !v.is_string() {
            errors.push("project must be a string".to_string());
        }
    }

    match obj.get("goal") {
        Some(Value::String(goal)) if !goal.trim().is_empty() => {
            if goal.encode_utf16().count() > 400 {
                warnings.push(
                    "goal is long — keep it to 1–3 sentences so the packet fits its token budget"
                        .to_string(),
                );
            }
        }
        _ => errors.push("goal must be a non-empty string".to_string()),
    }

    validate_touched_files(obj.get("touchedFiles"), &mut errors);
    validate_decisions(obj.get("decisions"), &mut errors);
    validate_failed_attempts(obj.get("failedAttempts"), &mut errors);
    validate_next_steps(obj.get("nextSteps"), &mut errors);

    if let Some(v) = obj.get("openQuestions") {
        let ok = v.as_array().map_or(false, |a| {
            a.iter()
                .all(|q| matches!(q, Value::String(s) if !s.trim().is_empty()))
        });
        if !ok {
            errors.push("openQuestions must be an array of non-empty strings".to_string());
        }
    }

    if let Some(Value::Array(items)) = obj.get("nextSteps") {
        if items.is_empty() {
            warnings.push("nextSteps is empty — tell the next agent what to do first".to_string());
        }
    }

    let budget = obj.get("tokenBudget");
    let mut limit: Option<f64> = None;
    let mut stored_used: Option<f64> = None;
    let mut stored_remaining: Option<f64> = None;
    match budget.and_then(|b| b.as_object()) {
        None => errors.push(
            "tokenBudget must be an object like { \"limit\": 2000, \"used\": 0, \"remaining\": 2000 }".to_string(),
        ),
        Some(b) => {
            match b.get("limit") {
                Some(Value::Number(n)) if n.as_f64().map_or(false, |f| f.is_finite() && f > 0.0) => {
                    limit = n.as_f64();
                }
                _ => errors.push("tokenBudget.limit must be a positive number".to_string()),
            }
            match b.get("used") {
                Some(Value::Number(n)) if n.as_f64().map_or(false, |f| f.is_finite() && f >= 0.0) => {
                    stored_used = n.as_f64();
                }
                _ => errors.push("tokenBudget.used must be a non-negative number".to_string()),
            }
            match b.get("remaining") {
                Some(Value::Number(n)) if n.as_f64().map_or(false, |f| f.is_finite()) => {
                    stored_remaining = n.as_f64();
                }
                _ => errors.push("tokenBudget.remaining must be a number".to_string()),
            }
        }
    }

    let mut estimated_tokens: Option<i64> = None;
    if errors.is_empty() {
        if let Some(limit_val) = limit {
            if let Ok(packet) = serde_json::from_value::<HandoffPacket>(input.clone()) {
                let estimated = estimate_handoff_tokens(&packet) as i64;
                estimated_tokens = Some(estimated);
                let est_f = estimated as f64;
                if est_f > limit_val {
                    errors.push(format!(
                        "token_budget_exceeded: packet needs ~{} tokens but the limit is {}",
                        estimated,
                        js_f64_string(limit_val)
                    ));
                }
                if let Some(used_val) = stored_used {
                    if used_val != est_f {
                        warnings.push(format!(
                            "tokenBudget.used ({}) is stale — the packet now estimates at ~{} tokens",
                            js_f64_string(used_val),
                            estimated
                        ));
                    }
                }
                if let (Some(remaining_val), Some(used_val)) = (stored_remaining, stored_used) {
                    if remaining_val != limit_val - used_val {
                        warnings
                            .push("tokenBudget.remaining does not equal limit - used".to_string());
                    }
                }
            }
        }
    }

    HandoffValidation {
        valid: errors.is_empty(),
        errors,
        warnings,
        estimated_tokens,
    }
}

/// Keep JSON-ish values untouched when a caller wants to render a raw error.
pub fn json_value_to_string(value: &Value) -> String {
    js_string(value)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::path::PathBuf;

    const NOW: i64 = 1_798_592_400_000; // 2026-12-30T01:00:00.000Z

    fn temp_dir(tag: &str) -> PathBuf {
        static SEQ: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        let tag = format!(
            "{}-{}",
            tag,
            SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        );
        let dir = std::env::temp_dir().join(format!(
            "ctxra-handoff-{}-{}-{}",
            tag,
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn sample_input() -> Value {
        json!({
            "from": "claude-code",
            "to": "cursor",
            "project": "ctxra",
            "goal": "Ship the v0.1 proxy with budget caps and a handoff packet format.",
            "touchedFiles": [
                {"path": "src/proxy/server.ts", "change": "added /metrics and block path"},
                "src/core/finops.ts"
            ],
            "decisions": [
                {"decision": "Use JSONL instead of SQLite", "rationale": "no native build step", "alternatives": ["better-sqlite3", "node:sqlite"]},
                "Keep the proxy dependency-free"
            ],
            "failedAttempts": [
                {"attempt": "sqlite WAL on Node 20", "error": "node:sqlite is experimental", "lesson": "ship JSONL first"},
                "Tried a streaming JSON parser"
            ],
            "nextSteps": [
                {"step": "Add Claude Code integration test", "priority": "high"},
                "Write the 60s demo script"
            ],
            "openQuestions": ["Do we mirror handoffs into Markdown?"]
        })
    }

    #[test]
    fn generate_id_is_date_stamped_and_unique() {
        let a = generate_handoff_id(NOW);
        let b = generate_handoff_id(NOW);
        assert!(a.starts_with("ho_20261230_"), "{a}");
        assert_eq!(a.len(), "ho_20261230_".len() + 6);
        assert!(a["ho_20261230_".len()..]
            .chars()
            .all(|c| c.is_ascii_hexdigit()));
        assert_ne!(a, b);
    }

    #[test]
    fn create_normalizes_strings_computes_budget_and_keeps_defaults() {
        let packet = create_handoff_packet(&sample_input(), NOW).unwrap();
        assert_eq!(packet.version, 1);
        assert_eq!(packet.created_at, "2026-12-30T01:00:00.000Z");
        assert_eq!(packet.from, "claude-code");
        assert_eq!(packet.to.as_deref(), Some("cursor"));
        assert_eq!(packet.project.as_deref(), Some("ctxra"));
        assert_eq!(packet.touched_files.len(), 2);
        assert_eq!(packet.touched_files[1].path, "src/core/finops.ts");
        assert_eq!(
            packet.decisions[1].decision,
            "Keep the proxy dependency-free"
        );
        assert_eq!(
            packet.failed_attempts[0].lesson.as_deref(),
            Some("ship JSONL first")
        );
        assert_eq!(packet.next_steps[0].priority.as_deref(), Some("high"));
        assert_eq!(packet.token_budget.limit, DEFAULT_HANDOFF_TOKEN_BUDGET);
        assert_eq!(
            packet.token_budget.used as u64,
            estimate_handoff_tokens(&packet)
        );
        assert_eq!(
            packet.token_budget.remaining,
            packet.token_budget.limit - packet.token_budget.used
        );
        assert!(
            packet.token_budget.used > 50
                && packet.token_budget.used < DEFAULT_HANDOFF_TOKEN_BUDGET
        );
        assert!(validate_handoff_packet(&serde_json::to_value(&packet).unwrap()).valid);
    }

    #[test]
    fn create_requires_a_goal_and_validates_the_budget() {
        assert!(create_handoff_packet(&json!({"goal": "   "}), NOW)
            .unwrap_err()
            .contains("goal"));
        assert!(
            create_handoff_packet(&json!({"goal": "x", "tokenBudget": 0}), NOW)
                .unwrap_err()
                .contains("positive")
        );
        assert!(
            create_handoff_packet(&json!({"goal": "x", "tokenBudget": -5}), NOW)
                .unwrap_err()
                .contains("positive")
        );
    }

    #[test]
    fn create_minimal_input_produces_empty_but_valid_packet() {
        let packet = create_handoff_packet(&json!({"goal": "Continue the refactor"}), NOW).unwrap();
        assert!(packet.touched_files.is_empty());
        assert_eq!(packet.from, "claude-code");
        assert_eq!(packet.to, None);
        let result = validate_handoff_packet(&serde_json::to_value(&packet).unwrap());
        assert!(result.valid, "{:?}", result.errors);
        assert!(result.warnings.iter().any(|w| w.contains("nextSteps")));
    }

    #[test]
    fn markdown_renders_every_section() {
        let packet = create_handoff_packet(&sample_input(), NOW).unwrap();
        let md = handoff_to_markdown(&packet);

        assert!(md.starts_with("# Ctxra handoff packet · ho_"));
        assert!(md.contains("**From:** claude-code → cursor"));
        assert!(md.contains("## Goal"));
        assert!(md.contains("## Decisions"));
        assert!(md.contains("Rejected: better-sqlite3; node:sqlite"));
        assert!(md.contains("## Touched files"));
        assert!(md.contains("`src/proxy/server.ts`"));
        assert!(md.contains("## Failed attempts (do not repeat)"));
        assert!(md.contains("lesson: ship JSONL first"));
        assert!(md.contains("## Next steps"));
        assert!(md.contains("**[high]**"));
        assert!(md.contains("## Open questions"));
        assert!(md.contains("**Token budget:** ") && md.contains(" / 2000 tokens used"));
        assert!(md.ends_with('\n'));
    }

    #[test]
    fn json_round_trips() {
        let packet = create_handoff_packet(&sample_input(), NOW).unwrap();
        let parsed: HandoffPacket = serde_json::from_str(&handoff_to_json(&packet)).unwrap();
        assert_eq!(parsed, packet);
    }

    #[test]
    fn validate_reports_structural_errors() {
        assert!(!validate_handoff_packet(&Value::Null).valid);
        assert!(!validate_handoff_packet(&json!([])).valid);

        let packet = create_handoff_packet(&sample_input(), NOW).unwrap();
        let mut broken = serde_json::to_value(&packet).unwrap();
        let obj = broken.as_object_mut().unwrap();
        obj.insert("version".into(), json!(2));
        obj.insert("goal".into(), json!(""));
        obj.insert("from".into(), json!(""));
        obj.insert("createdAt".into(), json!("not-a-date"));
        let result = validate_handoff_packet(&broken);
        assert!(!result.valid);
        assert!(result.errors.iter().any(|e| e.contains("version")));
        assert!(result.errors.iter().any(|e| e.contains("goal")));
        assert!(result.errors.iter().any(|e| e.contains("from")));
        assert!(result.errors.iter().any(|e| e.contains("createdAt")));
    }

    #[test]
    fn validate_rejects_packet_over_budget() {
        let mut input = sample_input();
        input
            .as_object_mut()
            .unwrap()
            .insert("tokenBudget".into(), json!(60));
        let packet = create_handoff_packet(&input, NOW).unwrap();
        let result = validate_handoff_packet(&serde_json::to_value(&packet).unwrap());
        assert!(!result.valid);
        assert!(
            result.errors[0].starts_with("token_budget_exceeded"),
            "{:?}",
            result.errors
        );
    }

    #[test]
    fn validate_warns_when_stored_budget_is_stale() {
        let packet = create_handoff_packet(&sample_input(), NOW).unwrap();
        let mut stale = serde_json::to_value(&packet).unwrap();
        stale.as_object_mut().unwrap()["tokenBudget"]["used"] = json!(1);
        let result = validate_handoff_packet(&stale);
        assert!(result.valid);
        assert!(result.warnings.iter().any(|w| w.contains("stale")));
    }

    #[test]
    fn validate_catches_bad_entry_shapes() {
        let packet = create_handoff_packet(&sample_input(), NOW).unwrap();
        let mut altered = serde_json::to_value(&packet).unwrap();
        let obj = altered.as_object_mut().unwrap();
        obj.insert("touchedFiles".into(), json!([{"change": "no path"}]));
        obj.insert(
            "nextSteps".into(),
            json!([{"step": "ok", "priority": "urgent"}]),
        );
        obj.insert("decisions".into(), json!([{"rationale": "no decision"}]));
        obj.insert("failedAttempts".into(), json!([{"error": "no attempt"}]));
        let result = validate_handoff_packet(&altered);
        assert!(!result.valid);
        assert!(result.errors.iter().any(|e| e.contains("touchedFiles[0]")));
        assert!(result
            .errors
            .iter()
            .any(|e| e.contains("nextSteps[0].priority")));
        assert!(result.errors.iter().any(|e| e.contains("decisions[0]")));
        assert!(result
            .errors
            .iter()
            .any(|e| e.contains("failedAttempts[0]")));
    }

    #[test]
    fn handoff_store_save_get_latest_list_and_duplicates() {
        use crate::handoff_store::HandoffStore;
        let dir = temp_dir("store");
        let store = HandoffStore::new(dir.join("handoffs.jsonl"));

        assert!(store.all().is_empty());
        assert!(store.latest().is_none());
        assert!(store.get("nope").is_none());

        let first = create_handoff_packet_with_options(
            &json!({"goal": "first goal"}),
            HandoffCreateOptions {
                now: Some(NOW),
                id: Some("ho_1".into()),
            },
        )
        .unwrap();
        let second = create_handoff_packet_with_options(
            &json!({"goal": "second goal"}),
            HandoffCreateOptions {
                now: Some(NOW + 1000),
                id: Some("ho_2".into()),
            },
        )
        .unwrap();
        store.save(&first).unwrap();
        store.save(&second).unwrap();

        assert_eq!(store.get("ho_1").unwrap().goal, "first goal");
        assert_eq!(store.latest().unwrap().id, "ho_2");
        let listed = store.list(10);
        assert_eq!(listed.len(), 2);
        assert_eq!(listed[0].id, "ho_2");

        assert!(store.save(&first).unwrap_err().contains("already exists"));

        let reopened = HandoffStore::new(dir.join("handoffs.jsonl"));
        assert_eq!(reopened.all().len(), 2);
    }

    #[test]
    fn handoff_store_skips_torn_lines_and_handles_missing_file() {
        use crate::handoff_store::HandoffStore;
        let dir = temp_dir("torn");
        let file = dir.join("handoffs.jsonl");
        assert!(HandoffStore::new(&file).all().is_empty());

        let packet = create_handoff_packet_with_options(
            &json!({"goal": "survives"}),
            HandoffCreateOptions {
                now: Some(NOW),
                id: Some("ho_ok".into()),
            },
        )
        .unwrap();
        let line = serde_json::to_string(&packet).unwrap();
        std::fs::write(&file, format!("{}\n{{ torn\n\n{{\"id\":5}}\n", line)).unwrap();
        let store = HandoffStore::new(&file);
        assert_eq!(store.all().len(), 1);
        assert_eq!(store.get("ho_ok").unwrap().goal, "survives");
    }
}
