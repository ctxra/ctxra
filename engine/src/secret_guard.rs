//! Layer B — Secret guard (open-core seam).
//!
//! v0.1 ships `RegexSecretGuard`: dependency-free pattern matching for the most
//! common credential shapes, with an in-memory vault so `redact()` output can
//! be `restore()`d in the same process (used before text is persisted or handed
//! to another agent). The Scale plan swaps in a guard that adds entropy
//! scoring, org-specific policies, and a managed vault so raw secrets never
//! live in process memory.

use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::HashMap;
use std::sync::{Arc, OnceLock};

#[derive(Clone)]
pub struct SecretPattern {
    pub id: String,
    pub label: String,
    pub regex: Arc<Regex>,
}

impl SecretPattern {
    pub fn new(id: &str, label: &str, pattern: &str) -> Self {
        SecretPattern {
            id: id.to_string(),
            label: label.to_string(),
            regex: Arc::new(Regex::new(pattern).expect("valid secret-guard regex")),
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct SecretFinding {
    pub pattern_id: String,
    pub label: String,
    pub index: usize,
    pub length: usize,
    /// A short, partially masked preview — never the full secret.
    pub preview: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub placeholder: Option<String>,
}

#[derive(Clone, Debug)]
pub struct RedactionResult {
    pub text: String,
    pub findings: Vec<SecretFinding>,
}

const PLACEHOLDER_PREFIX: &str = "[CTXRA_SECRET_";
const PLACEHOLDER_PATTERN: &str = r"\[CTXRA_SECRET_\d+\]";

fn placeholder_re() -> &'static regex::Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(PLACEHOLDER_PATTERN).expect("valid placeholder regex"))
}

/// The eleven default credential families. Written with the JavaScript regex
/// semantics of the TypeScript v0.1 guard (`\b` is ASCII-only; the URL rule consumes the trailing
/// `@` instead of using a lookahead, which keeps the same matches).
const DEFAULT_PATTERN_SOURCES: [(&str, &str, &str); 11] = [
    (
        "private_key_block",
        "PEM private key",
        r"(?s)-----BEGIN [A-Z0-9 ]*PRIVATE KEY-----.*?-----END [A-Z0-9 ]*PRIVATE KEY-----",
    ),
    (
        "anthropic_key",
        "Anthropic API key",
        r"(?-u:\b)sk-ant-[A-Za-z0-9_-]{20,}",
    ),
    (
        "openai_key",
        "OpenAI API key",
        r"(?-u:\b)sk-(?:proj-|svcacct-|admin-)?[A-Za-z0-9_-]{20,}",
    ),
    (
        "github_token",
        "GitHub token",
        r"(?-u:\b)(?:gh[pousr]_[A-Za-z0-9]{20,}|github_pat_[A-Za-z0-9_]{20,})",
    ),
    (
        "aws_access_key",
        "AWS access key ID",
        r"(?-u:\b)(?:AKIA|ASIA)[0-9A-Z]{16}(?-u:\b)",
    ),
    (
        "google_api_key",
        "Google API key",
        r"(?-u:\b)AIza[0-9A-Za-z_-]{35}(?-u:\b)",
    ),
    (
        "slack_token",
        "Slack token",
        r"(?-u:\b)xox[abprs]-[A-Za-z0-9-]{10,}(?-u:\b)",
    ),
    (
        "jwt",
        "JWT",
        r"(?-u:\b)eyJ[A-Za-z0-9_-]{8,}\.eyJ[A-Za-z0-9_-]{8,}\.[A-Za-z0-9_-]{8,}(?-u:\b)",
    ),
    (
        "bearer_token",
        "Bearer token",
        r"(?-u:\b)Bearer\s+[A-Za-z0-9._~+/-]{16,}=*",
    ),
    (
        "url_credentials",
        "URL with embedded password",
        r"(?<prefix>(?-u:\b)[a-z][a-z0-9+.-]*://[^/\s:@]+:)(?<secret>[^/\s@]+)@",
    ),
    (
        "env_assignment",
        ".env secret assignment",
        r#"(?m)(?<prefix>^[ \t]*(?:\d+[\t→])?[ \t]*(?:export[ \t]+)?[A-Z][A-Z0-9_]*(?:SECRET|TOKEN|PASSWORD|PASSWD|API_KEY|APIKEY|ACCESS_KEY|ACCESSKEY|PRIVATE_KEY|CREDENTIAL)[A-Z0-9_]*[ \t]*=[ \t]*)(?<secret>"[^"\n]*"|'[^'\n]*'|[^\s#\n]+)"#,
    ),
];

/// The default pattern set (compiled once per process).
pub fn default_patterns() -> Vec<SecretPattern> {
    static PATTERNS: OnceLock<Vec<SecretPattern>> = OnceLock::new();
    PATTERNS
        .get_or_init(|| {
            DEFAULT_PATTERN_SOURCES
                .iter()
                .map(|(id, label, source)| SecretPattern::new(id, label, source))
                .collect()
        })
        .clone()
}

/// A value that was already masked, for example in a pasted handoff packet.
pub(crate) fn is_placeholder(value: &str) -> bool {
    value
        .strip_prefix(['"', '\''])
        .unwrap_or(value)
        .starts_with(PLACEHOLDER_PREFIX)
}

/// Real keys are long random text. Without a digit or capital it is a name, such as the CSS class
/// `sk-circle-fade-dot-animation`.
fn is_plain_name(pattern: &SecretPattern, found: &str) -> bool {
    matches!(pattern.id.as_str(), "anthropic_key" | "openai_key")
        && !found
            .bytes()
            .any(|b| b.is_ascii_uppercase() || b.is_ascii_digit())
}

fn mask_preview(value: &str) -> String {
    let trimmed = value.trim();
    let len = value.encode_utf16().count();
    let trimmed_len = trimmed.encode_utf16().count();
    if trimmed_len <= 8 {
        let first: String = trimmed.chars().take(1).collect();
        format!("{}…({} chars)", first, len)
    } else {
        let first: String = trimmed.chars().take(4).collect();
        let last: String = {
            let chars: Vec<char> = trimmed.chars().collect();
            chars[chars.len() - 2..].iter().collect()
        };
        format!("{}…{} ({} chars)", first, last, len)
    }
}

#[derive(Clone)]
pub struct RegexSecretGuard {
    patterns: Vec<SecretPattern>,
    placeholder_by_value: HashMap<String, String>,
    value_by_placeholder: HashMap<String, String>,
    counter: u64,
}

impl Default for RegexSecretGuard {
    fn default() -> Self {
        create_secret_guard()
    }
}

pub fn create_secret_guard() -> RegexSecretGuard {
    RegexSecretGuard::new(default_patterns())
}

impl RegexSecretGuard {
    pub fn new(patterns: Vec<SecretPattern>) -> Self {
        RegexSecretGuard {
            patterns,
            placeholder_by_value: HashMap::new(),
            value_by_placeholder: HashMap::new(),
            counter: 0,
        }
    }

    pub fn guard_name(&self) -> &'static str {
        "regex-secret-guard"
    }

    pub fn pattern_ids(&self) -> Vec<String> {
        self.patterns.iter().map(|p| p.id.clone()).collect()
    }

    fn placeholder_for(&mut self, value: &str) -> String {
        if let Some(existing) = self.placeholder_by_value.get(value) {
            return existing.clone();
        }
        self.counter += 1;
        let placeholder = format!("{}{}]", PLACEHOLDER_PREFIX, self.counter);
        self.placeholder_by_value
            .insert(value.to_string(), placeholder.clone());
        self.value_by_placeholder
            .insert(placeholder.clone(), value.to_string());
        placeholder
    }

    /// Report matches without modifying the text or the vault.
    pub fn patterns(&self) -> &[SecretPattern] {
        &self.patterns
    }

    /// Where each rule matches, as (rule number, byte range of the secret), in text order.
    pub(crate) fn matches(&self, text: &str) -> Vec<(usize, std::ops::Range<usize>)> {
        let mut found = Vec::new();
        for (rule, pattern) in self.patterns.iter().enumerate() {
            for caps in pattern.regex.captures_iter(text) {
                if is_plain_name(pattern, &caps[0]) {
                    continue;
                }
                let secret = caps.name("secret").filter(|s| !s.as_str().is_empty());
                if let Some(hit) = secret.or_else(|| caps.get(0)) {
                    found.push((rule, hit.range()));
                }
            }
        }
        found.sort_by_key(|(_, range)| range.start);
        found
    }

    pub fn scan(&self, text: &str) -> Vec<SecretFinding> {
        self.matches(text)
            .into_iter()
            .map(|(rule, range)| {
                let secret = &text[range.clone()];
                SecretFinding {
                    pattern_id: self.patterns[rule].id.clone(),
                    label: self.patterns[rule].label.clone(),
                    index: text[..range.start].encode_utf16().count(),
                    length: secret.encode_utf16().count(),
                    preview: mask_preview(secret),
                    placeholder: None,
                }
            })
            .collect()
    }

    /// Replace matches with placeholders and keep the originals in memory.
    pub fn redact(&mut self, text: &str) -> RedactionResult {
        let mut findings: Vec<SecretFinding> = Vec::new();
        if text.is_empty() {
            return RedactionResult {
                text: text.to_string(),
                findings,
            };
        }
        let mut current = text.to_string();
        let patterns = self.patterns.clone();

        for pattern in &patterns {
            let mut out = String::with_capacity(current.len());
            let mut cursor = 0usize;
            let mut matched_spans: Vec<(usize, usize)> = Vec::new();
            let mut batch: Vec<SecretFinding> = Vec::new();

            for caps in pattern.regex.captures_iter(&current) {
                let m = match caps.get(0) {
                    Some(m) => m,
                    None => continue,
                };
                if m.start() < cursor || is_plain_name(pattern, m.as_str()) {
                    continue;
                }
                let (sec_start, sec_end) =
                    match caps.name("secret").filter(|s| !s.as_str().is_empty()) {
                        Some(secret) => (secret.start(), secret.end()),
                        None => (m.start(), m.end()),
                    };
                let secret = current[sec_start..sec_end].to_string();
                let placeholder = self.placeholder_for(&secret);
                batch.push(SecretFinding {
                    pattern_id: pattern.id.clone(),
                    label: pattern.label.clone(),
                    index: current[..sec_start].encode_utf16().count(),
                    length: secret.encode_utf16().count(),
                    preview: mask_preview(&secret),
                    placeholder: Some(placeholder.clone()),
                });
                out.push_str(&current[cursor..sec_start]);
                out.push_str(&placeholder);
                cursor = sec_end;
                matched_spans.push((sec_start, sec_end));
            }
            let _ = matched_spans;
            if !batch.is_empty() {
                out.push_str(&current[cursor..]);
                current = out;
                findings.extend(batch);
            }
        }

        findings.sort_by_key(|f| f.index);
        RedactionResult {
            text: current,
            findings,
        }
    }

    /// Put the original values back for placeholders created by this guard.
    pub fn restore(&self, text: &str) -> String {
        let re = placeholder_re();
        let mut out = String::with_capacity(text.len());
        let mut cursor = 0usize;
        for m in re.find_iter(text) {
            out.push_str(&text[cursor..m.start()]);
            let whole = m.as_str();
            match self.value_by_placeholder.get(whole) {
                Some(original) => out.push_str(original),
                None => out.push_str(whole),
            }
            cursor = m.end();
        }
        out.push_str(&text[cursor..]);
        out
    }

    /// Forget every stored original (e.g. at the end of a short-lived CLI run).
    pub fn clear(&mut self) {
        self.placeholder_by_value.clear();
        self.value_by_placeholder.clear();
        self.counter = 0;
    }
}

/// Apply `guard.redact` to every string inside a JSON-like value (object keys
/// are left untouched). Used before handoff packets are persisted.
pub fn redact_deep(value: &Value, guard: &mut RegexSecretGuard) -> (Value, Vec<SecretFinding>) {
    let mut findings: Vec<SecretFinding> = Vec::new();
    let out = walk(value, guard, &mut findings);
    (out, findings)
}

fn walk(node: &Value, guard: &mut RegexSecretGuard, findings: &mut Vec<SecretFinding>) -> Value {
    match node {
        Value::String(s) => {
            let result = guard.redact(s);
            if !result.findings.is_empty() {
                findings.extend(result.findings);
            }
            Value::String(result.text)
        }
        Value::Array(items) => Value::Array(
            items
                .iter()
                .map(|item| walk(item, guard, findings))
                .collect(),
        ),
        Value::Object(map) => {
            let mut out = serde_json::Map::new();
            for (key, item) in map.iter() {
                out.insert(key.clone(), walk(item, guard, findings));
            }
            Value::Object(out)
        }
        other => other.clone(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// Fixtures are assembled at runtime from parts so push-protection style
    /// scanners never see a literal credential in this file.
    fn openai_key() -> String {
        ["sk", "proj", "AbCdEfGhIjKlMnOpQrStUvWx"].join("-")
    }
    fn anthropic_key() -> String {
        ["sk", "ant", "api03", "ZZZZyyyyXXXXwwwwVVVVuuuuTTTT"].join("-")
    }
    fn github_token() -> String {
        ["ghp", "16CharactersLongToken1234567890abcd"].join("_")
    }
    fn aws_key() -> String {
        ["AKIA", "IOSFODNN7EXAMPLE"].join("")
    }
    fn slack_token() -> String {
        ["xoxb", "123456789012", "abcdefghijklmnop"].join("-")
    }
    fn jwt() -> String {
        [
            "eyJhbGciOiJIUzI1NiIsInR5cCI6IkpXVCJ9",
            "eyJzdWIiOiIxMjM0NTY3ODkwIn0",
            "dozjgNryP4J3jVmNHl0w5N_XgL0n3I9PlFUP0THsR8U",
        ]
        .join(".")
    }
    fn pem_block() -> String {
        [
            format!("-----BEGIN {} PRIVATE KEY-----", "RSA"),
            "MIIEowIBAAKCAQEA1234567890abcdefghijklmnopqrstuvwxyz".to_string(),
            format!("-----END {} PRIVATE KEY-----", "RSA"),
        ]
        .join("\n")
    }

    #[test]
    fn scan_finds_api_keys_cloud_credentials_and_tokens() {
        let openai = openai_key();
        let anthropic = anthropic_key();
        let github = github_token();
        let aws = aws_key();
        let slack = slack_token();
        let jwt_text = jwt();
        let text = format!(
            "openai: {openai}\nanthropic: {anthropic}\ngithub: {github}\naws: {aws}\nslack: {slack}\njwt: {jwt_text}"
        );

        let findings = create_secret_guard().scan(&text);
        let ids: Vec<String> = findings.iter().map(|f| f.pattern_id.clone()).collect();
        for required in [
            "openai_key",
            "anthropic_key",
            "github_token",
            "aws_access_key",
            "slack_token",
            "jwt",
        ] {
            assert!(
                ids.iter().any(|id| id == required),
                "missing {required}: {ids:?}"
            );
        }
        for finding in &findings {
            assert!(finding.preview.len() < 40);
            assert!(!finding.preview.contains(&openai));
        }
    }

    #[test]
    fn names_that_start_like_a_key_are_left_alone() {
        let mut g = create_secret_guard();
        for name in [
            ".sk-circle-fade-dot-animation { color: red }",
            "npm i sk-learn-pipeline-helpers-extended",
            "<sk-ant-design-table-cell-wrapper>",
        ] {
            assert!(g.scan(name).is_empty(), "{name}");
            assert_eq!(g.redact(name).text, name);
        }
        let mixed = format!(".sk-circle-fade-dot-animation {}", openai_key());
        assert_eq!(g.scan(&mixed).len(), 1);
        assert_eq!(
            g.redact(&mixed).text,
            ".sk-circle-fade-dot-animation [CTXRA_SECRET_1]"
        );
    }

    #[test]
    fn scan_does_not_modify_state() {
        let g = create_secret_guard();
        let text = format!("token={}", openai_key());
        assert!(!g.scan(&text).is_empty());
        assert_eq!(g.restore(&text), text);
    }

    #[test]
    fn redact_replaces_every_match_and_keeps_ordering() {
        let aws = aws_key();
        let github = github_token();
        let mut g = create_secret_guard();
        let result = g.redact(&format!("first {aws} then {github}"));

        assert!(!result.text.contains(&aws));
        assert!(!result.text.contains(&github));
        assert!(result.text.contains("[CTXRA_SECRET_1]"));
        assert!(result.text.contains("[CTXRA_SECRET_2]"));
        assert!(result.findings[0].index < result.findings[1].index);
        let ids: Vec<&str> = result
            .findings
            .iter()
            .map(|f| f.pattern_id.as_str())
            .collect();
        assert_eq!(ids, vec!["aws_access_key", "github_token"]);
    }

    #[test]
    fn redact_and_restore_round_trip() {
        let openai = openai_key();
        let aws = aws_key();
        let mut g = create_secret_guard();
        let text = format!("OPENAI={openai}\nAWS={aws}");
        let redacted = g.redact(&text);
        assert_ne!(redacted.text, text);
        assert_eq!(g.restore(&redacted.text), text);
    }

    #[test]
    fn redact_reuses_one_placeholder_for_the_same_secret() {
        let aws = aws_key();
        let mut g = create_secret_guard();
        let result = g.redact(&format!("{aws} and again {aws}"));
        let placeholders: Vec<&str> = result
            .text
            .match_indices("[CTXRA_SECRET_")
            .map(|(i, _)| {
                let rest = &result.text[i..];
                let end = rest.find(']').unwrap() + 1;
                &rest[..end]
            })
            .collect();
        assert_eq!(placeholders.len(), 2);
        assert_eq!(placeholders[0], placeholders[1]);
        assert_eq!(result.findings.len(), 2);
        assert_eq!(g.restore(&result.text), format!("{aws} and again {aws}"));
    }

    #[test]
    fn scan_stays_fast_on_a_long_conversation() {
        let text = "const total = rows.map((row) => row.cost); // sum of all rows\n".repeat(32_000);
        let started = std::time::Instant::now();
        assert!(create_secret_guard().scan(&text).is_empty());
        // About 2 MB. The backtracking engine used before needed minutes.
        assert!(started.elapsed().as_secs() < 5, "{:?}", started.elapsed());
    }

    #[test]
    fn redact_env_assignments_keep_the_key_name() {
        let mut g = create_secret_guard();
        let original = format!(
            "DATABASE_PASSWORD=\"{}\"\nDEBUG=true",
            "hunter2-not-a-known-pattern-kind-of-long"
        );
        let result = g.redact(&original);
        assert!(
            result.text.contains("DATABASE_PASSWORD=[CTXRA_SECRET_1]"),
            "{}",
            result.text
        );
        assert!(!result.text.contains("hunter2"));
        assert!(result.text.contains("DEBUG=true"));
        assert_eq!(g.restore(&result.text), original);
    }

    #[test]
    fn redact_url_embedded_passwords_keep_scheme_and_user() {
        let mut g = create_secret_guard();
        let url = format!(
            "postgres://app:{}@db.internal:5432/ctxra",
            ["sup3r", "s3cret"].join("")
        );
        let result = g.redact(&url);
        assert!(!result.text.contains("sup3rs3cret"));
        assert!(
            result
                .text
                .starts_with("postgres://app:[CTXRA_SECRET_1]@db.internal:5432/ctxra"),
            "{}",
            result.text
        );
    }

    #[test]
    fn redact_bearer_tokens_and_pem_private_keys() {
        let bearer_value = "abcdefghijklmnopqrstuvwxyz012345".to_string();
        let mut g = create_secret_guard();
        let header = g.redact(&format!("Authorization: Bearer {bearer_value}"));
        assert!(!header.text.contains(&bearer_value));
        assert!(
            header.text.contains("Authorization: [CTXRA_SECRET_1]"),
            "{}",
            header.text
        );

        let mut g2 = create_secret_guard();
        let pem = pem_block();
        let result = g2.redact(&format!("key:\n{pem}\ndone"));
        assert!(!result.text.contains("MIIEowIBAAKCAQEA"));
        assert!(result.text.contains("[CTXRA_SECRET_1]"));
        assert!(result.text.contains("done"));
        assert_eq!(result.findings[0].pattern_id, "private_key_block");
    }

    #[test]
    fn redact_leaves_ordinary_text_untouched() {
        let mut g = create_secret_guard();
        let text = "Refactor src/core/finops.ts and run pnpm test. No secrets here.";
        let result = g.redact(text);
        assert!(result.findings.is_empty());
        assert_eq!(result.text, text);
        assert_eq!(g.redact("").text, "");
    }

    #[test]
    fn restore_leaves_unknown_placeholders_and_clear_forgets_the_vault() {
        let mut g = create_secret_guard();
        let result = g.redact(&aws_key());
        assert!(result.text.contains("CTXRA_SECRET"));
        assert_eq!(g.restore("[CTXRA_SECRET_99]"), "[CTXRA_SECRET_99]");
        g.clear();
        assert_eq!(g.restore(&result.text), result.text);
    }

    #[test]
    fn redact_deep_masks_strings_inside_objects_and_arrays_but_not_keys() {
        let mut g = create_secret_guard();
        let aws = aws_key();
        let github = github_token();
        let openai = openai_key();
        let payload = json!({
            "goal": format!("rotate {aws}"),
            "decisions": [{"decision": "keep", "rationale": format!("leaked {github}")}],
            "nested": {"list": ["clean", format!("bad {openai}")]},
            "count": 3,
            "ok": true
        });
        let (value, findings) = redact_deep(&payload, &mut g);
        let serialized = serde_json::to_string(&value).unwrap();
        assert!(!serialized.contains(&aws));
        assert!(!serialized.contains(&github));
        assert!(!serialized.contains(&openai));
        assert_eq!(findings.len(), 3);
        assert_eq!(value["count"], 3);
        assert_eq!(value["ok"], true);
        assert!(value.as_object().unwrap().contains_key("goal"));
    }

    #[test]
    fn custom_patterns_can_build_a_guard() {
        let mut custom = RegexSecretGuard::new(vec![SecretPattern::new(
            "internal_ticket",
            "internal ticket",
            r"\bMETA-\d{4,}\b",
        )]);
        let result = custom.redact("see META-1234 for context");
        assert!(!result.text.contains("META-1234"));
        assert_eq!(result.findings[0].pattern_id, "internal_ticket");
        assert_eq!(custom.restore(&result.text), "see META-1234 for context");
    }

    #[test]
    fn default_patterns_cover_documented_credential_families() {
        let patterns = default_patterns();
        let ids: Vec<&str> = patterns.iter().map(|p| p.id.as_str()).collect();
        for required in [
            "private_key_block",
            "anthropic_key",
            "openai_key",
            "github_token",
            "aws_access_key",
            "google_api_key",
            "slack_token",
            "jwt",
            "bearer_token",
            "url_credentials",
            "env_assignment",
        ] {
            assert!(ids.contains(&required), "missing {required}");
        }
        assert_eq!(patterns.len(), 11);
        for pattern in &patterns {
            assert!(!pattern.regex.is_match(""));
        }
    }
}
