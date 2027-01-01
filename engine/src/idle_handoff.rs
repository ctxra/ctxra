//! What to offer when a session comes back after its prompt cache expired: a handoff packet
//! drafted from the local session log, and one command that starts a new session with it.

use crate::claude_log::{find_claude_log, fit_session_draft, read_claude_log};
use crate::handoff::{
    create_handoff_packet_with_options, validate_handoff_packet, HandoffCreateOptions,
    HandoffPacket,
};
use crate::handoff_store::HandoffStore;
use crate::secret_guard::{create_secret_guard, redact_deep};
use serde_json::{json, Value};
use std::path::Path;

/// What the user typed last in a request, or an empty string. Claude Code adds blocks of its own,
/// which start with a tag.
pub fn typed_request_of(body: &Value) -> String {
    let last = body["messages"].as_array().and_then(|list| list.last());
    let Some(last) = last.filter(|message| message["role"] == "user") else {
        return String::new();
    };
    let texts: Vec<&str> = match &last["content"] {
        Value::String(text) => vec![text],
        Value::Array(blocks) => blocks
            .iter()
            .filter(|block| block["type"] == "text")
            .filter_map(|block| block["text"].as_str())
            .collect(),
        _ => Vec::new(),
    };
    texts
        .into_iter()
        .map(str::trim)
        .filter(|text| !text.is_empty() && !text.starts_with('<'))
        .collect::<Vec<_>>()
        .join("\n")
}

/// Saves a handoff packet drafted from a session's Claude Code log, like `ctxra handoff auto
/// --session <id>`. Calls no model and leaves the session alone. `None` when its log is not on
/// this computer. `request` is what the user just typed: Claude Code writes it to the log a
/// moment after sending it.
pub fn draft_idle_handoff(
    session_id: &str,
    request: &str,
    claude_dir: &Path,
    store: &HandoffStore,
    now: i64,
) -> Result<Option<HandoffPacket>, String> {
    // The id comes from a request header, so it must not become a path or the word `latest`.
    let is_id = !session_id.is_empty()
        && session_id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-');
    if !is_id || session_id == "latest" {
        return Ok(None);
    }
    let file = find_claude_log(session_id, claude_dir, claude_dir).map_err(|e| e.to_string())?;
    let Some(file) = file else { return Ok(None) };
    let log = std::fs::read(file).map_err(|e| e.to_string())?;
    let Some(mut draft) = read_claude_log(&String::from_utf8_lossy(&log)) else {
        return Ok(None);
    };
    if !request.is_empty() {
        draft.insert("lastRequest".to_string(), json!(request));
    }
    // Mask before shortening: a key that was cut in half no longer looks like a key.
    let mut guard = create_secret_guard();
    let (masked, _) = redact_deep(&Value::Object(draft), &mut guard);
    guard.clear();
    let packet = create_handoff_packet_with_options(
        &fit_session_draft(&masked),
        HandoffCreateOptions {
            now: Some(now),
            id: None,
        },
    )
    .map_err(|e| e.to_string())?;
    let checked = validate_handoff_packet(&serde_json::to_value(&packet).unwrap_or(Value::Null));
    if !checked.valid {
        return Err(checked.errors.join("; "));
    }
    store.save(&packet)?;
    Ok(Some(packet))
}

/// One shell command that opens a new Claude Code session with a packet: the saved one (its id and
/// the data folder), or one drafted on the spot.
pub fn new_session_command(session_id: &str, saved: Option<(&str, &Path)>) -> String {
    let packet = match saved {
        Some((id, data_dir)) => format!(
            "show {id} --data-dir '{}'",
            data_dir.display().to_string().replace('\'', r"'\''")
        ),
        None => format!("auto --session {session_id}"),
    };
    format!("claude \"$(ctxra handoff {packet})\"")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn typed_request_takes_what_the_user_typed_not_the_blocks_claude_code_adds() {
        let of = |role: &str, content: Value| {
            let older = json!({"role": "user", "content": "older"});
            typed_request_of(&json!({"messages": [older, {"role": role, "content": content}]}))
        };
        assert_eq!(of("user", json!("add tests")), "add tests");
        let reminder = json!({"type": "text", "text": "<system-reminder>x</system-reminder>"});
        let typed = json!({"type": "text", "text": " add tests "});
        assert_eq!(of("user", json!([reminder, typed])), "add tests");
        let result = json!([{"type": "tool_result", "tool_use_id": "t", "content": "output"}]);
        assert_eq!(of("user", result), "");
        assert_eq!(of("assistant", json!("add tests")), "");
        for body in [
            json!(null),
            json!({"messages": "x"}),
            json!({"messages": []}),
        ] {
            assert_eq!(typed_request_of(&body), "");
        }
    }

    #[test]
    fn an_id_from_a_header_never_becomes_a_path_or_the_newest_session() {
        let dir = std::env::temp_dir().join(format!("ctxra-idle-id-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let log = json!({"type": "user", "message": {"role": "user", "content": "fix it"}});
        std::fs::write(dir.join("x.jsonl"), log.to_string()).unwrap();
        let store = HandoffStore::new(dir.join("handoffs.jsonl"));
        for id in ["x.jsonl", "../x", "latest", ""] {
            let drafted = draft_idle_handoff(id, "", &dir, &store, 0);
            assert!(drafted.unwrap().is_none(), "{id}");
        }
    }

    #[test]
    fn the_command_quotes_the_data_folder() {
        assert_eq!(
            new_session_command("s1", None),
            "claude \"$(ctxra handoff auto --session s1)\""
        );
        assert_eq!(
            new_session_command("s1", Some(("ho_1", Path::new("/it's here")))),
            r#"claude "$(ctxra handoff show ho_1 --data-dir '/it'\''s here')""#
        );
    }
}
