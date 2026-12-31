//! `ctxra connect claude` and its undo: the only code that writes the Claude Code settings.

use crate::util::iso_string;
use serde_json::{json, Map, Value};
use std::collections::HashMap;
use std::fs::{self, OpenOptions};
use std::io::{self, ErrorKind, Write};
use std::path::{Path, PathBuf};

type Settings = Map<String, Value>;

/// Marks the hook as ours: it is part of the message the hook shows.
const UNDO: &str = "ctxra disconnect claude";
const BASE_URL: &str = "ANTHROPIC_BASE_URL";
const HOOK: &str = "UserPromptSubmit";
const OTHER_PROVIDERS: [&str; 3] = [
    "CLAUDE_CODE_USE_BEDROCK",
    "CLAUDE_CODE_USE_VERTEX",
    "CLAUDE_CODE_USE_FOUNDRY",
];

/// The address for Claude Code, or `None` when the proxy does not listen on this computer only. The
/// config file can come with a cloned project, so no other host may reach the user's settings.
pub fn local_proxy_url(host: &str, port: u16) -> Option<String> {
    match host {
        "127.0.0.1" | "0.0.0.0" => Some(format!("http://127.0.0.1:{port}")),
        "localhost" => Some(format!("http://localhost:{port}")),
        _ => None,
    }
}

/// Without this check Claude Code waits for minutes without a word when the proxy is off. Plain
/// shell, so that it still explains itself after Ctxra was uninstalled. One failed check proves
/// nothing: with real use it failed twice within a second while the proxy was on. So it blocks only
/// after five in about two seconds.
fn check_command(url: &str) -> String {
    let reason = format!("The Ctxra proxy does not answer at {url} (curl exit CODE). Start it in another terminal: ctxra proxy. To work without it: {UNDO}, then restart Claude Code.");
    let block = json!({ "decision": "block", "reason": reason }).to_string();
    let block = block.replacen("CODE", "'\"$code\"'", 1);
    format!("command -v curl >/dev/null || exit 0; for wait in 0.5 0.5 0.5 0.5 0; do curl -q -sf --noproxy '*' -m 1 -o /dev/null {url}/health && exit 0; code=$?; sleep $wait; done; echo '{block}'")
}

fn read_settings(file: &Path) -> Result<Option<Settings>, String> {
    let bytes = match fs::read(file) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
        Err(_) => return Err(format!("Could not read {}.", file.display())),
    };
    let settings: Value = serde_json::from_slice(&bytes)
        .map_err(|_| format!("{} is not valid JSON. Fix it first.", file.display()))?;
    let hooks = &settings["hooks"];
    let sound = (settings["env"].is_null() || settings["env"].is_object())
        && (hooks.is_null() || hooks.is_object())
        && (hooks[HOOK].is_null() || hooks[HOOK].is_array());
    match settings {
        Value::Object(settings) if sound => Ok(Some(settings)),
        _ => Err(format!("{} has an unexpected structure.", file.display())),
    }
}

fn object(settings: &Settings, key: &str) -> Settings {
    let value = settings.get(key).and_then(Value::as_object);
    value.cloned().unwrap_or_default()
}

fn hook_groups(settings: &Settings) -> Vec<Value> {
    let groups = settings
        .get("hooks")
        .and_then(|hooks| hooks[HOOK].as_array());
    groups.cloned().unwrap_or_default()
}

fn group_hooks(group: &Value) -> &[Value] {
    group["hooks"].as_array().map_or(&[], Vec::as_slice)
}

fn is_ours(hook: &Value) -> bool {
    hook["command"].as_str().is_some_and(|c| c.contains(UNDO))
}

/// The proxy address that `connect` wrote, or `None` when Claude Code is not connected.
fn connected_url(settings: &Settings) -> Option<String> {
    let groups = hook_groups(settings);
    let hook = groups.iter().flat_map(group_hooks).find(|h| is_ours(h))?;
    let url = regex::Regex::new(r"(http://[a-z0-9.]+:[0-9]+)/health").expect("a valid pattern");
    let found = url.captures(hook["command"].as_str()?);
    Some(found.map(|m| m[1].to_string()).unwrap_or_default())
}

/// The settings without our address and hook, and without containers that are empty then.
fn without_ctxra(settings: &Settings, url: &str) -> Settings {
    let mut left = settings.clone();
    let mut env = object(settings, "env");
    if env.get(BASE_URL).and_then(Value::as_str) == Some(url) {
        env.shift_remove(BASE_URL);
    }
    let mut groups = hook_groups(settings);
    groups.retain_mut(|group| {
        let ours = group_hooks(group).iter().any(is_ours);
        if ours {
            if let Some(hooks) = group["hooks"].as_array_mut() {
                hooks.retain(|hook| !is_ours(hook));
            }
        }
        !ours || !group_hooks(group).is_empty()
    });
    let mut hooks = object(settings, "hooks");
    if groups.is_empty() {
        hooks.shift_remove(HOOK);
    } else {
        hooks.insert(HOOK.to_string(), Value::Array(groups));
    }
    for (key, value) in [("env", env), ("hooks", hooks)] {
        if value.is_empty() {
            left.shift_remove(key); // the other keys keep their place
        } else {
            left.insert(key.to_string(), Value::Object(value));
        }
    }
    left
}

/// Replaces the file in one step and keeps its mode; a symlink (dotfiles) stays a symlink.
fn replace_file(file: &Path, bytes: &[u8]) -> io::Result<()> {
    let target = fs::canonicalize(file).unwrap_or_else(|_| file.to_path_buf());
    let mut temp = target.clone().into_os_string();
    temp.push(".ctxra-tmp");
    let mut options = OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    options.open(&temp)?.write_all(bytes)?;
    if let Ok(meta) = fs::metadata(&target) {
        fs::set_permissions(&temp, meta.permissions())?;
    }
    fs::rename(&temp, &target)
}

fn to_text(settings: &Settings) -> String {
    let text = serde_json::to_string_pretty(settings).expect("JSON values always serialize");
    format!("{text}\n")
}

/// A set value of an environment variable; settings may hold numbers and booleans too.
fn setting(settings_env: &Settings, env: &HashMap<String, String>, name: &str) -> Option<String> {
    match settings_env.get(name) {
        None | Some(Value::Null) => env.get(name).cloned(),
        Some(Value::String(text)) => Some(text.clone()),
        Some(value) => Some(value.to_string()),
    }
}

pub struct Connected {
    pub file: PathBuf,
    /// False when Claude Code was connected already; nothing was written then.
    pub changed: bool,
    pub backup: Option<PathBuf>,
}

/// Points Claude Code at the proxy. Fails and changes nothing when that is not safe.
pub fn connect_claude(
    config_dir: &Path,
    url: &str,
    env: &HashMap<String, String>,
    now: i64,
) -> Result<Connected, String> {
    let file = config_dir.join("settings.json");
    let existing = read_settings(&file)?;
    let mut settings = existing.clone().unwrap_or_default();
    let mut settings_env = object(&settings, "env");
    let command = check_command(url);
    if connected_url(&settings).is_some() {
        let groups = hook_groups(&settings);
        let mut hooks = groups.iter().flat_map(group_hooks);
        let up_to_date = hooks.any(|hook| hook["command"] == command.as_str());
        let address = settings_env.get(BASE_URL).and_then(Value::as_str);
        if up_to_date && address == Some(url) {
            return Ok(Connected {
                file,
                changed: false,
                backup: None,
            });
        }
        return Err(format!(
            "Claude Code is connected to another address or by another version. Run this first: {UNDO}"
        ));
    }

    let address = setting(&settings_env, env, BASE_URL).unwrap_or_default();
    if !address.is_empty() && address != url {
        return Err("ANTHROPIC_BASE_URL already points to another address. To meter it, set that address as proxy.upstreamUrl in .ctxra/config.json and remove the variable.".to_string());
    }
    for name in OTHER_PROVIDERS {
        let value = setting(&settings_env, env, name).unwrap_or_default();
        if !["", "0", "false"].contains(&value.to_lowercase().as_str()) {
            return Err(format!(
                "{name} is set, so Claude Code does not use the Anthropic address."
            ));
        }
    }
    if settings.get("disableAllHooks") == Some(&Value::Bool(true)) {
        return Err("disableAllHooks is on. Without a hook, Claude Code would hang whenever the proxy is off.".to_string());
    }

    let failed = |error: io::Error| error.to_string();
    fs::create_dir_all(config_dir).map_err(failed)?;
    let backup = existing.map(|_| {
        let stamp = iso_string(now).replace(['-', ':', '.'], "");
        config_dir.join(format!("settings.json.ctxra-backup-{stamp}"))
    });
    if let Some(backup) = &backup {
        if backup.exists() {
            return Err(format!("{} exists already.", backup.display()));
        }
        fs::copy(&file, backup).map_err(failed)?;
    }
    settings_env.insert(BASE_URL.to_string(), json!(url));
    let mut groups = hook_groups(&settings);
    groups.push(json!({ "hooks": [{ "type": "command", "command": command, "timeout": 10 }] }));
    let mut hooks = object(&settings, "hooks");
    hooks.insert(HOOK.to_string(), Value::Array(groups));
    settings.insert("env".to_string(), Value::Object(settings_env));
    settings.insert("hooks".to_string(), Value::Object(hooks));
    replace_file(&file, to_text(&settings).as_bytes()).map_err(failed)?;
    Ok(Connected {
        file,
        changed: true,
        backup,
    })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Undo {
    NotConnected,
    /// The original bytes are back.
    Restored,
    /// Only our parts went, because the file changed in between.
    Removed,
}

pub struct Disconnected {
    pub file: PathBuf,
    pub result: Undo,
    /// The backup that was kept because the file is not the original one.
    pub backup: Option<PathBuf>,
}

/// Undoes [`connect_claude`].
pub fn disconnect_claude(config_dir: &Path) -> Result<Disconnected, String> {
    let failed = |error: io::Error| error.to_string();
    let file = config_dir.join("settings.json");
    let done = |file, result, backup| {
        Ok(Disconnected {
            file,
            result,
            backup,
        })
    };
    let settings = read_settings(&file)?.unwrap_or_default();
    let Some(url) = connected_url(&settings) else {
        return done(file, Undo::NotConnected, None);
    };

    let left = without_ctxra(&settings, &url);
    let backup = fs::read_dir(config_dir)
        .map_err(failed)?
        .flatten()
        .filter(|entry| {
            let name = entry.file_name();
            name.to_string_lossy()
                .starts_with("settings.json.ctxra-backup-")
        })
        .map(|entry| entry.path())
        .max();
    if let Some(copy) = &backup {
        // An unreadable backup is kept and not used.
        let bytes = fs::read(copy).unwrap_or_default();
        if let Ok(Value::Object(original)) = serde_json::from_slice(&bytes) {
            if without_ctxra(&original, &url) == left {
                replace_file(&file, &bytes).map_err(failed)?;
                fs::remove_file(copy).map_err(failed)?; // the same bytes are in settings.json now
                return done(file, Undo::Restored, None);
            }
        }
    }
    if left.is_empty() {
        fs::remove_file(&file).map_err(failed)?; // there was no settings file before
        return done(file, Undo::Restored, backup);
    }
    replace_file(&file, to_text(&left).as_bytes()).map_err(failed)?;
    done(file, Undo::Removed, backup)
}
