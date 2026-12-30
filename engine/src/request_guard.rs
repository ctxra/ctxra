//! Looks for credentials in a request before it leaves this computer.

use crate::config::SecretGuardMode;
use crate::secret_guard::{create_secret_guard, is_placeholder, RegexSecretGuard};
use crate::tokens::sha256_hex;
use crate::util::iso_string;
use serde_json::{json, Value};
use std::collections::HashSet;
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

/// Rules precise enough to stop a request. The others also match harmless text, so they only warn.
const BLOCKING_RULES: [&str; 7] = [
    "private_key_block",
    "anthropic_key",
    "openai_key",
    "github_token",
    "aws_access_key",
    "google_api_key",
    "slack_token",
];

pub struct RequestSecrets {
    pub block: bool,
    /// Rule ids, in the order of the rule table.
    pub rules: Vec<String>,
    /// Different values found.
    pub count: usize,
    /// False when this session's findings were already reported.
    pub is_new: bool,
}

impl RequestSecrets {
    pub fn action(&self) -> &'static str {
        action_name(self.block)
    }
}

fn action_name(block: bool) -> &'static str {
    if block {
        "block"
    } else {
        "warn"
    }
}

#[derive(Default)]
struct State {
    warned: u64,
    blocked: u64,
    reported: HashSet<String>,
    salt: String,
}

type OnError = Box<dyn Fn(&str, &str) + Send + Sync>;

pub struct RequestSecretGuard {
    pub mode: SecretGuardMode,
    audit_path: PathBuf,
    salt_path: PathBuf,
    guard: RegexSecretGuard,
    state: Mutex<State>,
    on_error: OnError,
}

fn each_string<'a>(node: &'a Value, visit: &mut impl FnMut(&'a str)) {
    match node {
        Value::String(text) => visit(text),
        Value::Array(items) => items.iter().for_each(|item| each_string(item, visit)),
        Value::Object(map) => map.values().for_each(|item| each_string(item, visit)),
        _ => {}
    }
}

/// Files only this user can read.
fn private_file(options: &mut OpenOptions) -> &mut OpenOptions {
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(options, 0o600);
    options
}

impl RequestSecretGuard {
    pub fn new(mode: SecretGuardMode, data_dir: &Path, on_error: OnError) -> Self {
        RequestSecretGuard {
            mode,
            audit_path: data_dir.join("security-audit.jsonl"),
            salt_path: data_dir.join("secret-guard.salt"),
            guard: create_secret_guard(),
            state: Mutex::default(),
            on_error,
        }
    }

    /// Requests warned about and stopped since the proxy started.
    pub fn counts(&self) -> (u64, u64) {
        let state = self.state.lock().unwrap();
        (state.warned, state.blocked)
    }

    /// `body` is parsed JSON, or the raw text of any other body.
    pub fn check(
        &self,
        body: &Value,
        session_id: Option<&str>,
        now: i64,
    ) -> Option<RequestSecrets> {
        if self.mode == SecretGuardMode::Off {
            return None;
        }
        let mut found: Vec<(&str, usize)> = Vec::new(); // value, rule
        let mut values: HashSet<&str> = HashSet::new();
        each_string(body, &mut |text| {
            for (rule, range) in self.guard.matches(text) {
                let value = &text[range];
                if !is_placeholder(value) && values.insert(value) {
                    found.push((value, rule));
                }
            }
        });
        if found.is_empty() {
            return None;
        }

        let rules: Vec<String> = (0..self.guard.patterns().len())
            .filter(|rule| found.iter().any(|(_, seen)| seen == rule))
            .map(|rule| self.guard.patterns()[rule].id.clone())
            .collect();
        let block = self.mode == SecretGuardMode::Block
            && rules
                .iter()
                .any(|rule| BLOCKING_RULES.contains(&rule.as_str()));
        let mut state = self.state.lock().unwrap();
        if block {
            state.blocked += 1;
        } else {
            state.warned += 1;
        }
        let is_new = self.audit(&mut state, &found, block, session_id, now);
        Some(RequestSecrets {
            block,
            rules,
            count: found.len(),
            is_new,
        })
    }

    /// The conversation is sent again with every request, so each finding is written once per session.
    fn audit(
        &self,
        state: &mut State,
        found: &[(&str, usize)],
        block: bool,
        session_id: Option<&str>,
        now: i64,
    ) -> bool {
        let action = action_name(block);
        let mut lines = String::new();
        for (value, rule) in found {
            if state.salt.is_empty() {
                state.salt = self.load_salt();
            }
            let hash = sha256_hex(&format!("{}{}", state.salt, value))[..8].to_string();
            if !state
                .reported
                .insert(json!([session_id, action, hash]).to_string())
            {
                continue;
            }
            let record = json!({
                "ts": iso_string(now),
                "action": action,
                "rule": self.guard.patterns()[*rule].id,
                "hash": hash,
                "sessionId": session_id,
            });
            lines.push_str(&format!("{record}\n"));
        }
        if lines.is_empty() {
            return false;
        }
        let written = private_file(OpenOptions::new().create(true).append(true))
            .open(&self.audit_path)
            .and_then(|mut file| file.write_all(lines.as_bytes()));
        if let Err(error) = written {
            (self.on_error)("security audit", &error.to_string());
        }
        true
    }

    /// Without it, a short password could be guessed from its hash.
    fn load_salt(&self) -> String {
        let mut bytes = [0u8; 32];
        getrandom::getrandom(&mut bytes).expect("the system has a random source");
        let fresh = hex::encode(bytes);
        let stored = || -> io::Result<String> {
            if let Some(dir) = self.salt_path.parent() {
                fs::create_dir_all(dir)?;
            }
            if self.salt_path.exists() {
                return fs::read_to_string(&self.salt_path);
            }
            private_file(OpenOptions::new().create_new(true).write(true))
                .open(&self.salt_path)?
                .write_all(fresh.as_bytes())?;
            Ok(fresh.clone())
        };
        stored().unwrap_or_else(|error| {
            (self.on_error)("secret guard salt", &error.to_string());
            fresh.clone()
        })
    }

    pub fn block_message(&self, rules: &[String]) -> String {
        let labels: Vec<&str> = self
            .guard
            .patterns()
            .iter()
            .filter(|p| rules.contains(&p.id) && BLOCKING_RULES.contains(&p.id.as_str()))
            .map(|p| p.label.as_str())
            .collect();
        format!(
            "Ctxra stopped this request before it left this computer. It contains what looks like: {}. The text is part of this conversation, so later requests are stopped too: go back to before it with /rewind, or start a new session. If it is not a real secret, set secretGuard.mode to \"warn\" in .ctxra/config.json and restart the proxy.",
            labels.join(", ")
        )
    }
}
