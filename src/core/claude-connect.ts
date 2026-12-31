import fs from 'node:fs';
import path from 'node:path';
import { isDeepStrictEqual } from 'node:util';
import { isRecord } from './tokens.js';

type Settings = Record<string, unknown>;

/** Marks the hook as ours: it is part of the message the hook shows. */
const UNDO = 'ctxra disconnect claude';
const OTHER_PROVIDERS = ['CLAUDE_CODE_USE_BEDROCK', 'CLAUDE_CODE_USE_VERTEX', 'CLAUDE_CODE_USE_FOUNDRY'];

/** Why the settings were left as they are. */
export class ConnectError extends Error {}

/**
 * The address for Claude Code, or null when the proxy does not listen on this computer only. The config
 * file can come with a cloned project, so no other host may reach the user's settings.
 */
export function localProxyUrl(host: string, port: number): string | null {
  const name = host === '0.0.0.0' ? '127.0.0.1' : host;
  return name === '127.0.0.1' || name === 'localhost' ? `http://${name}:${port}` : null;
}

/**
 * Without this check Claude Code waits for minutes without a word when the proxy is off. Plain shell, so
 * that it still explains itself after Ctxra was uninstalled. One failed check proves nothing: with real use it
 * failed twice within a second while the proxy was on. So it blocks only after five in about two seconds.
 */
function checkCommand(url: string): string {
  const reason = `The Ctxra proxy does not answer at ${url} (curl exit CODE). Start it in another terminal: ctxra proxy. To work without it: ${UNDO}, then restart Claude Code.`;
  const block = JSON.stringify({ decision: 'block', reason }).replace('CODE', `'"$code"'`);
  return `command -v curl >/dev/null || exit 0; for wait in 0.5 0.5 0.5 0.5 0; do curl -q -sf --noproxy '*' -m 1 -o /dev/null ${url}/health && exit 0; code=$?; sleep $wait; done; echo '${block}'`;
}

function readSettings(file: string): Settings | null {
  let text: string;
  try {
    text = fs.readFileSync(file, 'utf8');
  } catch (error) {
    if ((error as NodeJS.ErrnoException).code === 'ENOENT') return null;
    throw new ConnectError(`Could not read ${file}.`);
  }
  let settings: unknown;
  try {
    settings = JSON.parse(text);
  } catch {
    throw new ConnectError(`${file} is not valid JSON. Fix it first.`);
  }
  const hooks = isRecord(settings) ? (settings.hooks ?? {}) : null;
  if (!isRecord(settings) || !isRecord(settings.env ?? {}) || !isRecord(hooks) || !Array.isArray(hooks.UserPromptSubmit ?? [])) {
    throw new ConnectError(`${file} has an unexpected structure.`);
  }
  return settings;
}

const isOurs = (hook: unknown): boolean => isRecord(hook) && typeof hook.command === 'string' && hook.command.includes(UNDO);
const hookGroups = (settings: Settings): unknown[] => ((settings.hooks as Settings | undefined)?.UserPromptSubmit as unknown[] | undefined) ?? [];
const groupHooks = (group: unknown): unknown[] => (isRecord(group) && Array.isArray(group.hooks) ? group.hooks : []);

/** The proxy address that `connect` wrote, or null when Claude Code is not connected. */
function connectedUrl(settings: Settings): string | null {
  const hook = hookGroups(settings).flatMap(groupHooks).find(isOurs) as { command: string } | undefined;
  return hook ? (/(http:\/\/[a-z0-9.]+:\d+)\/health/.exec(hook.command)?.[1] ?? '') : null;
}

/** The settings without our address and hook, and without containers that are empty then. */
function withoutCtxra(settings: Settings, url: string): Settings {
  const env = { ...(settings.env as Settings | undefined) };
  if (env.ANTHROPIC_BASE_URL === url) delete env.ANTHROPIC_BASE_URL;
  const groups = hookGroups(settings).flatMap((group) => {
    if (!groupHooks(group).some(isOurs)) return [group];
    const hooks = groupHooks(group).filter((hook) => !isOurs(hook));
    return hooks.length > 0 ? [{ ...(group as Settings), hooks }] : [];
  });
  const hooks: Settings = { ...(settings.hooks as Settings | undefined), UserPromptSubmit: groups };
  if (groups.length === 0) delete hooks.UserPromptSubmit;
  const left: Settings = { ...settings, env, hooks }; // keys that exist keep their place
  if (Object.keys(env).length === 0) delete left.env;
  if (Object.keys(hooks).length === 0) delete left.hooks;
  return left;
}

/** Replaces the file in one step and keeps its mode; a symlink (dotfiles) stays a symlink. */
function replaceFile(file: string, bytes: string | Buffer): void {
  const exists = fs.existsSync(file);
  const target = exists ? fs.realpathSync(file) : file;
  const mode = exists ? fs.statSync(target).mode & 0o777 : 0o600;
  const temp = `${target}.ctxra-tmp`;
  fs.writeFileSync(temp, bytes, { mode });
  fs.chmodSync(temp, mode);
  fs.renameSync(temp, target);
}

const toText = (settings: Settings): string => `${JSON.stringify(settings, null, 2)}\n`;
const isOn = (value: unknown): boolean => value !== undefined && !['', '0', 'false'].includes(String(value).toLowerCase());

export interface Connected {
  file: string;
  /** False when Claude Code was connected already; nothing was written then. */
  changed: boolean;
  backup: string | null;
}

/** Points Claude Code at the proxy. Throws `ConnectError` and changes nothing when that is not safe. */
export function connectClaude(configDir: string, url: string, env: NodeJS.ProcessEnv, now: number): Connected {
  const file = path.join(configDir, 'settings.json');
  const existing = readSettings(file);
  const settings = existing ?? {};
  const current = connectedUrl(settings);
  const settingsEnv = (settings.env ?? {}) as Settings;
  const command = checkCommand(url);
  const upToDate = hookGroups(settings).flatMap(groupHooks).some((hook) => isRecord(hook) && hook.command === command);
  if (upToDate && settingsEnv.ANTHROPIC_BASE_URL === url) return { file, changed: false, backup: null };
  if (current !== null) throw new ConnectError(`Claude Code is connected to another address or by another version. Run this first: ${UNDO}`);

  const address = settingsEnv.ANTHROPIC_BASE_URL ?? env.ANTHROPIC_BASE_URL;
  if (address && address !== url) {
    throw new ConnectError('ANTHROPIC_BASE_URL already points to another address. To meter it, set that address as proxy.upstreamUrl in .ctxra/config.json and remove the variable.');
  }
  const provider = OTHER_PROVIDERS.find((name) => isOn(settingsEnv[name] ?? env[name]));
  if (provider !== undefined) throw new ConnectError(`${provider} is set, so Claude Code does not use the Anthropic address.`);
  if (settings.disableAllHooks === true) {
    throw new ConnectError('disableAllHooks is on. Without a hook, Claude Code would hang whenever the proxy is off.');
  }

  const stamp = new Date(now).toISOString().replace(/[-:.]/g, '');
  const backup = existing === null ? null : `${file}.ctxra-backup-${stamp}`;
  fs.mkdirSync(configDir, { recursive: true });
  if (backup !== null) fs.copyFileSync(file, backup, fs.constants.COPYFILE_EXCL);
  const check = { hooks: [{ type: 'command', command, timeout: 10 }] };
  replaceFile(
    file,
    toText({
      ...settings,
      env: { ...settingsEnv, ANTHROPIC_BASE_URL: url },
      hooks: { ...((settings.hooks ?? {}) as Settings), UserPromptSubmit: [...hookGroups(settings), check] },
    }),
  );
  return { file, changed: true, backup };
}

export interface Disconnected {
  file: string;
  /** `restored`: the original bytes are back. `removed`: only our parts went, because the file changed in between. */
  result: 'not-connected' | 'restored' | 'removed';
  /** The backup that was kept because the file is not the original one. */
  backup: string | null;
}

/** Undoes `connectClaude`. */
export function disconnectClaude(configDir: string): Disconnected {
  const file = path.join(configDir, 'settings.json');
  const settings = readSettings(file);
  const url = settings === null ? null : connectedUrl(settings);
  if (settings === null || url === null) return { file, result: 'not-connected', backup: null };

  const left = withoutCtxra(settings, url);
  const name = fs
    .readdirSync(configDir)
    .filter((entry) => entry.startsWith('settings.json.ctxra-backup-'))
    .sort()
    .at(-1);
  const backup = name === undefined ? null : path.join(configDir, name);
  if (backup !== null) {
    let original: unknown = null;
    try {
      original = JSON.parse(fs.readFileSync(backup, 'utf8'));
    } catch {
      // An unreadable backup is kept and not used.
    }
    if (isRecord(original) && isDeepStrictEqual(withoutCtxra(original, url), left)) {
      replaceFile(file, fs.readFileSync(backup));
      fs.unlinkSync(backup); // the same bytes are in settings.json now
      return { file, result: 'restored', backup: null };
    }
  }
  if (Object.keys(left).length === 0) {
    fs.unlinkSync(file); // there was no settings file before
    return { file, result: 'restored', backup };
  }
  replaceFile(file, toText(left));
  return { file, result: 'removed', backup };
}
