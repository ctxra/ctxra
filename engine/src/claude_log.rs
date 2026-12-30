//! Drafts a handoff packet from a Claude Code session log. Every field is copied from
//! the log; nothing is summarized or guessed, and no model is called.

use crate::handoff::{create_handoff_packet_with_options, HandoffCreateOptions};
use crate::tokens::canonical_json;
use serde_json::{json, Map, Value};
use std::collections::HashMap;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

/// The folder Claude Code keeps the logs of `cwd` in.
pub fn claude_project_dir(config_dir: &Path, cwd: &Path) -> PathBuf {
    let name: String = cwd
        .to_string_lossy()
        .encode_utf16()
        .map(|unit| match char::from_u32(unit as u32) {
            Some(c) if c.is_ascii_alphanumeric() => c,
            _ => '-',
        })
        .collect();
    config_dir.join("projects").join(name)
}

/// Finds a session by id in any project, or the newest one of `cwd` for `latest`. A path to a log works too.
pub fn find_claude_log(
    session: &str,
    config_dir: &Path,
    cwd: &Path,
) -> io::Result<Option<PathBuf>> {
    if session.ends_with(".jsonl") {
        return Ok(Some(cwd.join(session)).filter(|file| file.exists()));
    }
    if session == "latest" {
        let dir = claude_project_dir(config_dir, cwd);
        if !dir.exists() {
            return Ok(None);
        }
        let mut newest = None;
        for entry in fs::read_dir(dir)? {
            let file = entry?.path();
            if file.extension().map_or(true, |ext| ext != "jsonl") {
                continue;
            }
            let at = fs::metadata(&file)?.modified()?;
            if newest.as_ref().map_or(true, |(latest, _)| at > *latest) {
                newest = Some((at, file));
            }
        }
        return Ok(newest.map(|(_, file)| file));
    }
    let projects = config_dir.join("projects");
    let is_id = !session.is_empty()
        && session
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-');
    if !is_id || !projects.exists() {
        return Ok(None);
    }
    let mut dirs = fs::read_dir(projects)?
        .map(|entry| entry.map(|e| e.path()))
        .collect::<io::Result<Vec<_>>>()?;
    dirs.sort();
    let name = format!("{session}.jsonl");
    Ok(dirs
        .into_iter()
        .map(|dir| dir.join(&name))
        .find(|file| file.exists()))
}

fn text_of(content: &Value) -> String {
    if let Some(text) = content.as_str() {
        return text.to_string();
    }
    let blocks = content.as_array().map(Vec::as_slice).unwrap_or_default();
    let texts: Vec<&str> = blocks
        .iter()
        .filter(|block| block["type"] == "text")
        .filter_map(|block| block["text"].as_str())
        .collect();
    texts.join("\n")
}

/// What the user typed. Commands, notifications and interruptions are written as user rows too.
fn request_of(row: &Value, content: &Value) -> String {
    if row["isMeta"] == true || row["isCompactSummary"] == true {
        return String::new();
    }
    let text = text_of(content).trim().to_string();
    if text.starts_with('<') || text.starts_with("[Request interrupted") {
        return String::new();
    }
    text
}

struct TouchedFile {
    path: String,
    written: bool,
    edits: u32,
}

/// The draft as a JSON object: project, goal, lastRequest, lastReply, and touchedFiles,
/// failedAttempts and recentCommands (all latest first). `None` when the log holds no user request.
pub fn read_claude_log(log: &str) -> Option<Map<String, Value>> {
    let mut cwd = String::new();
    let mut title = String::new();
    let mut first_request = String::new();
    let mut last_request = String::new();
    let mut last_reply = String::new();
    let mut calls: HashMap<String, (String, Value)> = HashMap::new();
    let mut files: Vec<TouchedFile> = Vec::new(); // latest last
    let mut failures: Vec<(String, Value)> = Vec::new();
    let mut commands: Vec<String> = Vec::new(); // latest last

    for line in log.split('\n') {
        let Ok(row) = serde_json::from_str::<Value>(line) else {
            continue; // an empty or torn line
        };
        if row["isSidechain"] == true {
            continue;
        }
        if let Some(dir) = row["cwd"].as_str().filter(|_| cwd.is_empty()) {
            cwd = dir.to_string();
        }
        if let Some(text) = row["aiTitle"]
            .as_str()
            .filter(|_| row["type"] == "ai-title")
        {
            title = text.to_string();
        }
        let message = &row["message"];
        let content = &message["content"];
        let blocks = content.as_array().map(Vec::as_slice).unwrap_or_default();

        if row["type"] == "assistant" && message["model"] != "<synthetic>" {
            let reply = text_of(content).trim().to_string();
            if !reply.is_empty() {
                last_reply = reply;
            }
            for block in blocks.iter().filter(|block| block["type"] == "tool_use") {
                if let (Some(id), Some(name)) = (block["id"].as_str(), block["name"].as_str()) {
                    calls.insert(id.to_string(), (name.to_string(), block["input"].clone()));
                }
            }
        }
        if row["type"] != "user" {
            continue;
        }
        let request = request_of(&row, content);
        if !request.is_empty() {
            if first_request.is_empty() {
                first_request = request.clone();
            }
            last_request = request;
        }
        for block in blocks.iter().filter(|block| block["type"] == "tool_result") {
            let Some((name, input)) = block["tool_use_id"].as_str().and_then(|id| calls.get(id))
            else {
                continue;
            };
            let key = canonical_json(&json!([name, input]));
            failures.retain(|(failed, _)| *failed != key);
            let command = input["command"].as_str().filter(|_| name == "Bash");
            commands.retain(|seen| Some(seen.as_str()) != command);
            if block["is_error"] == true {
                if row.get("toolDenialKind").is_some() {
                    continue; // the user said no; nothing failed
                }
                let what = ["command", "file_path", "pattern", "url"]
                    .iter()
                    .find_map(|field| input[*field].as_str());
                let attempt = what.map_or(name.clone(), |what| format!("{name}: {what}"));
                let mut failure = json!({ "attempt": attempt });
                let error = text_of(&block["content"])
                    .replace("<tool_use_error>", "")
                    .replace("</tool_use_error>", "");
                if !error.trim().is_empty() {
                    failure["error"] = json!(error.trim());
                }
                failures.push((key, failure));
                continue;
            }
            commands.extend(command.map(str::to_string));
            let path = input["file_path"]
                .as_str()
                .or(input["notebook_path"].as_str());
            let edits = matches!(name.as_str(), "Edit" | "MultiEdit" | "NotebookEdit");
            let Some(path) = path.filter(|_| edits || name == "Write") else {
                continue;
            };
            let seen = files.iter().position(|file| file.path == path);
            let mut file = seen.map(|at| files.remove(at)).unwrap_or(TouchedFile {
                path: path.to_string(),
                written: false,
                edits: 0,
            });
            file.written |= !edits;
            file.edits += edits as u32;
            files.push(file);
        }
    }
    if last_request.is_empty() {
        return None;
    }

    let inside = format!("{cwd}/");
    let touched: Vec<Value> = files
        .iter()
        .rev()
        .map(|file| {
            let mut change: Vec<String> = Vec::new();
            if file.written {
                change.push("written".to_string());
            }
            match file.edits {
                0 => {}
                1 => change.push("edited once".to_string()),
                n => change.push(format!("edited {n} times")),
            }
            let path = file.path.strip_prefix(&inside).filter(|_| !cwd.is_empty());
            json!({ "path": path.unwrap_or(&file.path), "change": change.join(", ") })
        })
        .collect();
    let failed: Vec<Value> = failures
        .into_iter()
        .rev()
        .map(|(_, failure)| failure)
        .collect();

    let mut draft = Map::new();
    let goal = if title.is_empty() {
        first_request
    } else {
        title
    };
    draft.insert("goal".to_string(), json!(goal));
    draft.insert("lastRequest".to_string(), json!(last_request));
    draft.insert("touchedFiles".to_string(), json!(touched));
    draft.insert("failedAttempts".to_string(), json!(failed));
    commands.reverse();
    draft.insert("recentCommands".to_string(), json!(commands));
    if let Some(project) = cwd.rsplit('/').next().filter(|name| !name.is_empty()) {
        draft.insert("project".to_string(), json!(project));
    }
    if !last_reply.is_empty() {
        draft.insert("lastReply".to_string(), json!(last_reply));
    }
    Some(draft)
}

fn clip(text: &Value, max: f64) -> String {
    let text = text.as_str().unwrap_or("");
    let flat = text.split_whitespace().collect::<Vec<_>>().join(" ");
    let max = max as usize;
    if flat.chars().count() <= max {
        return flat;
    }
    let cut: String = flat.chars().take(max).collect();
    format!("{cut}…")
}

/// Shortens a draft until its packet fits the token budget. Mask secrets first: a key
/// that was cut in half no longer looks like a key.
pub fn fit_session_draft(draft: &Value) -> Value {
    let list = |field: &str| draft[field].as_array().cloned().unwrap_or_default();
    let (touched, failed) = (list("touchedFiles"), list("failedAttempts"));
    let commands = list("recentCommands");
    let mut input = Map::new();
    for field in ["from", "to", "project", "tokenBudget"] {
        if let Some(value) = draft.get(field) {
            input.insert(field.to_string(), value.clone());
        }
    }
    for share in [1.0, 0.5, 0.25, 0.1] {
        let shown = touched.len().min((40.0 * share) as usize);
        let more = match touched.len() - shown {
            0 => String::new(),
            omitted => format!("{omitted} more edited files and "),
        };
        let mut next_steps = vec![format!(
            "Continue from the last request: {}",
            clip(&draft["lastRequest"], 1200.0 * share)
        )];
        if draft["lastReply"].is_string() {
            next_steps.push(format!(
                "The last session stopped here, in its own words: {}",
                clip(&draft["lastReply"], 2000.0 * share)
            ));
        }
        if !commands.is_empty() {
            let shown: Vec<String> = commands
                .iter()
                .take((5.0 * share as f64).ceil() as usize)
                .map(|command| format!("`{}`", clip(command, 120.0)))
                .collect();
            next_steps.push(format!(
                "Commands that worked last, latest first: {}",
                shown.join(", ")
            ));
        }
        next_steps.push(format!(
            "Check `git status` first: {more}files changed by shell commands are not listed here."
        ));
        let attempts: Vec<Value> = failed
            .iter()
            .take((5.0 * share as f64).ceil() as usize)
            .map(|item| {
                let mut short = json!({ "attempt": clip(&item["attempt"], 160.0) });
                if item["error"].is_string() {
                    short["error"] = json!(clip(&item["error"], 200.0));
                }
                short
            })
            .collect();
        input.insert(
            "goal".to_string(),
            json!(clip(&draft["goal"], 400.0 * share)),
        );
        input.insert("touchedFiles".to_string(), json!(touched[..shown]));
        input.insert("failedAttempts".to_string(), json!(attempts));
        input.insert("nextSteps".to_string(), json!(next_steps));
        let packet = create_handoff_packet_with_options(
            &Value::Object(input.clone()),
            HandoffCreateOptions::default(),
        );
        if packet.map_or(true, |packet| packet.token_budget.remaining >= 0) {
            break;
        }
    }
    Value::Object(input)
}
