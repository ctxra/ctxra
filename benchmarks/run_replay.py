#!/usr/bin/env python3
"""Replays multi-turn coding-agent sessions with and without `ctxra proxy`.

Every request is sent twice to a local stand-in provider: directly, and through
the proxy. No API is called and nothing leaves this computer.

  cargo build --release --manifest-path engine/Cargo.toml
  python3 benchmarks/run_replay.py                                  # the scripted session
  python3 benchmarks/run_replay.py --claude-log ~/.claude/projects/<folder>/<session>.jsonl ...

Where the token numbers come from:
  scripted session   simulated from text sizes and a simple prompt-cache model
  Claude Code logs   the usage the provider really reported, replayed as recorded

  python3 benchmarks/run_replay.py --handoff [--until <ISO time>] ~/.claude/projects/<folder> ...
                     compares coming back after 60+ idle minutes with a new session
                     from the packet `ctxra handoff auto` really writes at that point

Text from your logs is replaced by filler of the same length before anything is
sent, so prompts, code and secrets stay inside this process. Equal texts get equal
filler, so repeats stay repeats. Only totals are printed. Python 3.9+, no packages.
"""
import argparse
import hashlib
import http.client
import http.server
import json
import multiprocessing
import os
import platform
import re
import shutil
import statistics
import subprocess
import sys
import tempfile
import threading
import time
from datetime import date, datetime
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
NON_ASCII = re.compile(r"[^\x00-\x7f]")
USAGE_FIELDS = ("input_tokens", "output_tokens", "cache_read_input_tokens", "cache_creation_input_tokens")


# ---------------------------------------------------------------- sessions

def filler(text):
    """Meaningless text of the same length and script mix; equal input gives equal output."""
    if not text:
        return ""
    digest = hashlib.sha256(text.encode("utf-8", "surrogatepass")).hexdigest()
    body = (digest * (len(text) // len(digest) + 1))[: len(text)]
    if text.isascii():
        return body
    chars = list(body)
    for match in NON_ASCII.finditer(text):
        chars[match.start()] = "가"
    return "".join(chars)


def clean_block(block):
    kind = block.get("type")
    if kind == "text":
        return {"type": "text", "text": filler(block.get("text", ""))}
    if kind == "tool_use":
        raw = json.dumps(block.get("input"), sort_keys=True, ensure_ascii=False)
        return {"type": "tool_use", "id": block["id"], "name": filler(block["name"])[:12], "input": {"x": filler(raw)}}
    if kind == "tool_result":
        content = block.get("content")
        if isinstance(content, list):
            content = "".join(b.get("text", "") for b in content if b.get("type") == "text")
        return {"type": "tool_result", "tool_use_id": block["tool_use_id"], "content": filler(content or "")}
    if kind in ("thinking", "redacted_thinking"):
        return {"type": "text", "text": filler(block.get("thinking") or block.get("data") or "")}
    return {"type": "text", "text": "[" + str(len(json.dumps(block))) + "]"}  # images and other blocks: size only


def as_blocks(content):
    return [{"type": "text", "text": content}] if isinstance(content, str) else content or []


class Request:
    def __init__(self, body, usage, status=200, starts_turn=False):
        self.body = json.dumps(body, ensure_ascii=False).encode("utf-8", "replace")
        self.usage = usage
        self.status = status
        self.starts_turn = starts_turn  # first request after a user prompt


def load_claude_log(path):
    """One request per response in a Claude Code session log, with the usage it recorded."""
    messages, requests, order, last = [], [], {}, None
    fresh_turn = True
    with open(path, encoding="utf-8", errors="replace") as log:
        rows = []
        for line in log:
            try:
                rows.append(json.loads(line))
            except ValueError:
                continue
    final = {}  # the last copy of a response carries its final output count
    for row in rows:
        if row.get("type") == "assistant":
            usage = row["message"].get("usage") or {}
            known = final.get(row["message"].get("id"))
            if known is None or usage.get("output_tokens", 0) >= known.get("output_tokens", 0):
                final[row["message"].get("id")] = usage
    for row in rows:
        if row.get("type") == "system" and row.get("subtype") == "compact_boundary":
            messages, last = [], None
        message = row.get("message")
        if not isinstance(message, dict) or row.get("isSidechain"):
            continue
        if row.get("type") == "user":
            blocks = [clean_block(b) for b in as_blocks(message.get("content")) if isinstance(b, dict)]
            if not any(b["type"] == "tool_result" for b in blocks):
                fresh_turn = True
            messages.append({"role": "user", "content": blocks})
            last = None
        elif row.get("type") == "assistant" and message.get("model") != "<synthetic>":
            ident = message.get("id")
            if ident not in order:
                order[ident] = True
                body = {"model": message["model"], "max_tokens": 32000, "stream": True, "messages": list(messages)}
                requests.append(Request(body, final[ident], starts_turn=fresh_turn))
                fresh_turn = False
            if last != ident:
                messages.append({"role": "assistant", "content": []})
                last = ident
            messages[-1]["content"].extend(clean_block(b) for b in as_blocks(message.get("content")))
    return requests


def load_scenario(path):
    """Expands a scripted session. Usage is simulated: about 4 characters per token, and
    everything already sent is read from a 1-hour prompt cache."""
    spec = json.loads(Path(path).read_text())
    messages, requests, cached, count = [], [], 0, 0
    system, tools = filler("system" * spec["system_chars"])[: spec["system_chars"]], [
        {"name": "tools", "description": filler("tools" * spec["tools_chars"])[: spec["tools_chars"]], "input_schema": {}}
    ]
    user_text, fresh_turn = "", True

    def text(size, key=None):
        nonlocal count
        count += 1
        return filler((key or f"unique {count}") + " " * size)[:size]

    def send(output_chars, status=200):
        nonlocal cached, fresh_turn
        body = {"model": spec["model"], "max_tokens": 32000, "stream": True, "system": system, "tools": tools, "messages": list(messages)}
        prompt = len(json.dumps(body)) // 4
        written = prompt - cached
        usage = {
            "input_tokens": 0,
            "output_tokens": output_chars // 4,
            "cache_read_input_tokens": cached,
            "cache_creation_input_tokens": written,
            "cache_creation": {"ephemeral_5m_input_tokens": 0, "ephemeral_1h_input_tokens": written},
        }
        requests.append(Request(body, usage, status, starts_turn=fresh_turn))
        fresh_turn = False
        if status == 200:
            cached = prompt

    for step in spec["steps"]:
        if "user" in step:
            user_text = user_text if step.get("same_user") else text(step["user"])
            messages.append({"role": "user", "content": user_text})
            fresh_turn = True
        elif "error" in step:
            for _ in range(step["times"]):
                send(0, step["error"])
        elif "answer" in step:
            send(step["answer"])
            messages.append({"role": "assistant", "content": text(step["answer"])})
        else:
            for _ in range(step.get("times", 1)):
                send(step["output"])
                ident = f"toolu_{len(messages)}"
                call = {"x": text(step["input"], step.get("same_call"))}
                result = text(step["result"], step.get("same_result"))
                messages.append({"role": "assistant", "content": [{"type": "tool_use", "id": ident, "name": step["tool"], "input": call}]})
                messages.append({"role": "user", "content": [{"type": "tool_result", "tool_use_id": ident, "content": result}]})
    return requests


# ------------------------------------------------------- stand-in provider

def sse_answer(usage):
    start = {k: v for k, v in usage.items() if k in USAGE_FIELDS or k == "cache_creation"}
    events = [
        {"type": "message_start", "message": {"id": "msg", "role": "assistant", "content": [], "usage": {**start, "output_tokens": 1}}},
        {"type": "content_block_delta", "index": 0, "delta": {"type": "text_delta", "text": "ok"}},
        {"type": "message_delta", "delta": {"stop_reason": "end_turn"}, "usage": {"output_tokens": usage.get("output_tokens", 0)}},
        {"type": "message_stop"},
    ]
    return "".join(f"event: {e['type']}\ndata: {json.dumps(e)}\n\n" for e in events).encode()


def provider(answers, port_pipe):
    class Handler(http.server.BaseHTTPRequestHandler):
        protocol_version = "HTTP/1.1"
        disable_nagle_algorithm = True
        wbufsize = -1

        def do_POST(self):
            self.rfile.read(int(self.headers["content-length"]))
            status, body = answers[int(self.headers["x-replay-index"])]
            self.send_response(status)
            self.send_header("content-type", "text/event-stream" if status == 200 else "application/json")
            self.send_header("content-length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)

        def log_message(self, *_):
            pass

    server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Handler)
    port_pipe.send(server.server_address[1])
    server.serve_forever()


# ------------------------------------------------------------------ replay

class Client:
    def __init__(self, port):
        self.connection = http.client.HTTPConnection("127.0.0.1", port, timeout=60)

    def send(self, index, request):
        headers = {"content-type": "application/json", "x-replay-index": str(index), "x-claude-code-session-id": "replay"}
        started = time.perf_counter()
        self.connection.request("POST", "/v1/messages", request.body, headers)
        response = self.connection.getresponse()
        body = response.read()
        return response.status, response.headers, body, (time.perf_counter() - started) * 1000


def start_proxy(binary, folder, upstream_port):
    process = subprocess.Popen(
        [*binary, "proxy", "--port", "0", "--upstream", f"http://127.0.0.1:{upstream_port}",
         "--daily-usd", "1e9", "--monthly-usd", "1e9", "--daily-tokens", "1e15", "--monthly-tokens", "1e15"],
        cwd=folder, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, text=True)
    for line in process.stdout:
        found = re.search(r"listening\s+http://127\.0\.0\.1:(\d+)", line)
        if found:
            # Keep reading the log so the proxy never waits on a full pipe.
            threading.Thread(target=lambda: [None for _ in process.stdout], daemon=True).start()
            return process, int(found.group(1))
    raise SystemExit("ctxra proxy did not start")


def cost_usd(prices, model, usage):
    """List price of one request, computed here rather than taken from the proxy."""
    row = prices[max((name for name in prices if model.startswith(name)), key=len, default="default")]
    read, written = usage.get("cache_read_input_tokens", 0), usage.get("cache_creation_input_tokens", 0)
    long = row.get("longContext")
    if long and usage.get("input_tokens", 0) + read + written > long["overPromptTokens"]:
        row = long
    hour = (usage.get("cache_creation") or {}).get("ephemeral_1h_input_tokens", 0)
    return (usage.get("input_tokens", 0) * row["inputPerMTok"] + usage.get("output_tokens", 0) * row["outputPerMTok"]
            + read * row["cacheReadPerMTok"] + (written - hour) * row["cacheWritePerMTok"] + hour * 2 * row["inputPerMTok"]) / 1e6


def add_up(requests, sent, prices):
    total = {field: 0 for field in USAGE_FIELDS}
    usd = 0.0
    for index in sent:
        request = requests[index]
        if request.status != 200:
            continue
        for field in USAGE_FIELDS:
            total[field] += request.usage.get(field, 0) or 0
        usd += cost_usd(prices, json.loads(request.body)["model"], request.usage)
    return {"requests": len(sent), **total, "usd": usd}


def replay(requests, binary, repeat):
    answers = [(r.status, sse_answer(r.usage) if r.status == 200 else b'{"type":"error"}') for r in requests]
    ours, theirs = multiprocessing.Pipe()
    server = multiprocessing.Process(target=provider, args=(answers, theirs), daemon=True)
    server.start()
    upstream_port = ours.recv()
    direct_ms, proxy_ms, added_ms, outcome = [], [], [], None
    try:
        for _ in range(repeat):
            folder = tempfile.mkdtemp(prefix="ctxra-replay-")
            subprocess.run([*binary, "init"], cwd=folder, check=True, stdout=subprocess.DEVNULL, env={**os.environ, "HOME": folder, "CLAUDE_CONFIG_DIR": folder})
            prices = json.loads(Path(folder, ".ctxra", "config.json").read_text())["prices"]
            process, proxy_port = start_proxy(binary, folder, upstream_port)
            try:
                direct, proxied = Client(upstream_port), Client(proxy_port)
                sent, warned, blocked, skipped, stopped = [], 0, 0, 0, False
                for index, request in enumerate(requests):
                    if request.starts_turn:
                        stopped = False
                    if stopped:  # the agent was stopped, so its next steps never happen
                        skipped += 1
                        direct.send(index, request)
                        continue
                    # Swap the order every time so neither path always goes first.
                    if index % 2:
                        d = direct.send(index, request)
                        p = proxied.send(index, request)
                    else:
                        p = proxied.send(index, request)
                        d = direct.send(index, request)
                    if p[0] == 429 and b"ctxra_blocked" in p[2]:
                        blocked += 1
                        stopped = True
                        continue
                    if p[2] != d[2]:
                        raise SystemExit("the proxy changed a response")
                    sent.append(index)
                    warned += p[1].get("x-ctxra-action") == "warn"
                    direct_ms.append(d[3])
                    proxy_ms.append(p[3])
                    added_ms.append(p[3] - d[3])
                proxied.connection.request("GET", "/metrics")
                metrics = json.loads(proxied.connection.getresponse().read())
            finally:
                process.terminate()
                process.wait()
                shutil.rmtree(folder, ignore_errors=True)
            after = add_up(requests, sent, prices)
            if abs(metrics["costUsd"] - after["usd"]) > 1e-6 or metrics["tokens"]["output"] != after["output_tokens"]:
                raise SystemExit(f"the proxy metered ${metrics['costUsd']}, the provider served ${after['usd']}")
            outcome = {"before": add_up(requests, range(len(requests)), prices), "after": after,
                       "warned": warned, "blocked": blocked, "skippedAfterBlock": skipped}
    finally:
        server.terminate()
    bodies = [r.body for r in requests]
    outcome["identicalRequests"] = len(bodies) - len(set(bodies))
    outcome["bodyKb"] = [len(body) / 1024 for body in bodies]
    outcome["models"] = sorted({json.loads(b)["model"] for b in bodies})
    outcome["userTurns"] = sum(r.starts_turn for r in requests)
    outcome["latency"] = {"direct": direct_ms, "proxy": proxy_ms, "added": added_ms}
    return outcome


# ------------------------------------------------------------------ report

def percentile(values, share):
    ordered = sorted(values)
    return ordered[min(len(ordered) - 1, int(round((len(ordered) - 1) * share)))]


def hardware():
    if sys.platform == "darwin":
        cpu = subprocess.run(["sysctl", "-n", "machdep.cpu.brand_string"], capture_output=True, text=True).stdout.strip()
        return f"{cpu}, {os.cpu_count()} cores, macOS {platform.mac_ver()[0]}"
    names = re.findall(r"model name\s*:\s*(.+)", Path("/proc/cpuinfo").read_text()) if Path("/proc/cpuinfo").exists() else []
    return f"{names[0] if names else platform.machine()}, {os.cpu_count()} cores, {platform.system()} {platform.release()}"


def table(head, rows):
    return "\n".join(["| " + " | ".join(head) + " |", "|" + " --- |" * len(head), *("| " + " | ".join(r) + " |" for r in rows), ""])


def report(name, source, result, repeat):
    before, after = result["before"], result["after"]
    whole = lambda n: f"{n:,.0f}"
    usd = lambda n: f"${n:,.4f}" if n < 10 else f"${n:,.2f}"
    rows = [("Requests sent to the provider", "requests", whole), ("Uncached input tokens", "input_tokens", whole),
            ("Cache-write tokens", "cache_creation_input_tokens", whole), ("Cache-read tokens", "cache_read_input_tokens", whole),
            ("Output tokens", "output_tokens", whole), ("Cost at API list prices", "usd", usd)]
    lines = [f"### {name}\n",
             table(["Condition", "Value"], [
                 ["Token numbers", source], ["Models", ", ".join(result["models"])],
                 ["User turns / requests", f"{result['userTurns']} / {before['requests']}"],
                 ["Request size", f"median {statistics.median(result['bodyKb']):,.0f} KB, max {max(result['bodyKb']):,.0f} KB"],
                 ["Date", date.today().isoformat()], ["Hardware", hardware()]]),
             table(["", "Direct", "Through Ctxra"], [[label, fmt(before[key]), fmt(after[key])] for label, key, fmt in rows]),
             table(["Guard", "Count"], [
                 ["Requests identical to an earlier one", whole(result["identicalRequests"])], ["Warned", whole(result["warned"])],
                 ["Blocked by the loop guard", whole(result["blocked"])],
                 ["Later steps of the stopped turn that were never sent", whole(result["skippedAfterBlock"])]]),
             table([f"Latency ({len(result['latency']['added'])} pairs, {repeat} passes)", "p50", "p95", "p99"], [
                 [label, *(f"{percentile(result['latency'][key], p):.2f} ms" for p in (0.5, 0.95, 0.99))]
                 for label, key in (("Direct", "direct"), ("Through Ctxra", "proxy"), ("**Added by Ctxra**", "added"))])]
    return "\n".join(lines)


def merge(results):
    """One total over several sessions."""
    total = results[0]
    for other in results[1:]:
        for side in ("before", "after"):
            for key in total[side]:
                total[side][key] += other[side][key]
        for key in ("warned", "blocked", "skippedAfterBlock", "identicalRequests", "userTurns"):
            total[key] += other[key]
        for key in total["latency"]:
            total["latency"][key] += other["latency"][key]
        total["models"] = sorted({*total["models"], *other["models"]})
        total["bodyKb"] += other["bodyKb"]
    return total


# ------------------------------------------------------- coming back late

IDLE_SECONDS = 3600  # the longest prompt-cache lifetime
MIN_EXTRA_USD = 1.0  # the guard's default
WARM_UP_REQUESTS = 10


def parse_time(text):
    return datetime.fromisoformat(text.replace("Z", "+00:00")).timestamp()


def prompt_tokens(usage):
    return sum(usage.get(field, 0) or 0 for field in USAGE_FIELDS if field != "output_tokens")


def write_usage(tokens, hour_share=1.0):
    """A prompt written to the cache; by default all of it for 1 hour, the dearest way to send it."""
    return {"cache_creation_input_tokens": tokens, "cache_creation": {"ephemeral_1h_input_tokens": tokens * hour_share}}


def read_responses(path, seen, until):
    """The billed responses of one log as (line number, time, model, usage, copied), and the lines of compactions."""
    found, compactions = {}, []
    with open(path, encoding="utf-8", errors="replace") as log:
        for number, line in enumerate(log):
            try:
                row = json.loads(line)
            except ValueError:
                continue
            if row.get("type") == "system" and row.get("subtype") == "compact_boundary":
                compactions.append(number)
            message = row.get("message")
            if row.get("type") != "assistant" or row.get("isSidechain") or not isinstance(message, dict):
                continue
            ident, usage = message.get("id"), message.get("usage")
            if not usage or message.get("model") == "<synthetic>" or parse_time(row["timestamp"]) > until:
                continue
            at = found.get(ident, (number, parse_time(row["timestamp"])))[:2]
            # The last copy has the final output count. A resumed session copies its history from another log.
            found[ident] = (*at, message["model"], usage, ident in seen)
    seen.update(found)
    return sorted(found.values(), key=lambda response: response[0]), compactions


def late_returns(responses, compactions, prices):
    """(line, model, cost of the rewrite) of requests that wrote their old context to the cache again."""
    for before, now in zip(responses, responses[1:]):
        if now[4] or now[1] - before[1] <= IDLE_SECONDS or any(before[0] < line < now[0] for line in compactions):
            continue
        usage = now[3]
        tokens = min(usage.get("cache_creation_input_tokens", 0) or 0,
                     max(0, prompt_tokens(before[3]) - (usage.get("cache_read_input_tokens", 0) or 0)))
        hour = (usage.get("cache_creation") or {}).get("ephemeral_1h_input_tokens", 0)
        rewrite = cost_usd(prices, now[2], write_usage(tokens, hour / max(1, usage.get("cache_creation_input_tokens", 0) or 0)))
        extra = rewrite - cost_usd(prices, now[2], {"cache_read_input_tokens": tokens})
        if extra >= MIN_EXTRA_USD:
            yield now[0], now[2], rewrite


def packet_tokens(binary, path, line, folder):
    """Size of the packet `ctxra handoff auto` writes from the log as it was at `line`."""
    cut = Path(folder, "session.jsonl")
    with open(path, encoding="utf-8", errors="replace") as log, open(cut, "w", encoding="utf-8") as out:
        out.writelines(text for number, text in enumerate(log) if number < line)
    run = subprocess.run([*binary, "handoff", "auto", "--session", str(cut), "--format", "json"],
                         cwd=folder, capture_output=True, text=True)
    return json.loads(run.stdout)["tokenBudget"]["used"] if run.returncode == 0 else None


def compare_handoff(folders, binary, prices, until):
    seen, returns, starts, warm_ups = set(), [], [], []
    for path in sorted(log for folder in folders for log in Path(folder).expanduser().glob("*.jsonl")):
        responses, compactions = read_responses(path, seen, until)
        returns += [(path, *found) for found in late_returns(responses, compactions, prices)]
        if responses and not responses[0][4]:
            starts.append(prompt_tokens(responses[0][3]))
            if len(responses) >= WARM_UP_REQUESTS:
                warm_ups.append([response[3] for response in responses[1:WARM_UP_REQUESTS]])
    if not returns or not warm_ups:
        raise SystemExit("No expensive late return, or no session long enough to compare with, in these logs.")
    start = statistics.median(starts)
    sizes, old, first, typical, high = [], 0.0, 0.0, 0.0, 0.0
    with tempfile.TemporaryDirectory() as folder:
        for path, line, model, rewrite in returns:
            size = packet_tokens(binary, path, line, folder)
            if size is None:
                raise SystemExit("`ctxra handoff auto` failed on one of the logs.")
            sizes.append(size)
            old += rewrite
            first += cost_usd(prices, model, write_usage(start + size))
            costs = [sum(cost_usd(prices, model, usage) for usage in session) for session in warm_ups]
            typical += percentile(costs, 0.5)
            high += percentile(costs, 0.75)
    usd = lambda n: f"${n:,.2f}"
    against = lambda n: f"{usd(old - n)} less" if n <= old else f"{usd(n - old)} more"
    print("\n".join([
        "### Coming back late: continue, or `ctxra handoff auto` and a new session\n",
        table(["Condition", "Value"], [
            [f"Returns after 60+ idle minutes that cost ${MIN_EXTRA_USD:.0f}+ extra", str(len(returns))],
            ["Model calls to write the packets", "0"],
            ["Packet size, really written from each log", f"median {statistics.median(sizes):,.0f} tokens, max {max(sizes):,}"],
            ["First request of a new session in these logs", f"median {start:,.0f} tokens"],
            [f"New sessions with {WARM_UP_REQUESTS}+ requests, used for the warm-up cost", str(len(warm_ups))]]),
        table(["", "Cost at API list prices", "Against continuing"], [
            ["Continue: write the old context to the cache again (recorded)", usd(old), ""],
            ["New session: first request with the packet", usd(first), against(first)],
            [f"... and a typical warm-up: requests 2 to {WARM_UP_REQUESTS} of a new session, median", usd(first + typical), against(first + typical)],
            ["... and an expensive warm-up, 75th percentile", usd(first + high), against(first + high)]]),
    ]))


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--scenario", default=str(ROOT / "benchmarks" / "scenarios" / "coding-agent.json"))
    parser.add_argument("--claude-log", nargs="+", metavar="FILE", help="Claude Code session logs to replay instead (1 to 5 is plenty)")
    parser.add_argument("--handoff", nargs="+", metavar="FOLDER", help="log folders: compare late returns with `ctxra handoff auto`")
    parser.add_argument("--until", help="with --handoff: ignore responses after this ISO time")
    parser.add_argument("--proxy", default=str(ROOT / "engine" / "target" / "release" / "ctxra"), help="ctxra binary, or dist/cli.js")
    parser.add_argument("--repeat", type=int, default=3, help="passes over each session (default 3)")
    args = parser.parse_args()
    binary = ["node", os.path.abspath(args.proxy)] if args.proxy.endswith(".js") else [os.path.abspath(args.proxy)]
    if not Path(binary[-1]).exists():
        raise SystemExit(f"{binary[-1]} not found. Build it first: cargo build --release --manifest-path engine/Cargo.toml")
    if args.handoff:
        with tempfile.TemporaryDirectory() as folder:
            subprocess.run([*binary, "init"], cwd=folder, check=True, capture_output=True, env={**os.environ, "HOME": folder, "CLAUDE_CONFIG_DIR": folder})
            prices = json.loads(Path(folder, ".ctxra", "config.json").read_text())["prices"]
        compare_handoff(args.handoff, binary, prices, parse_time(args.until) if args.until else float("inf"))
    elif args.claude_log:
        sessions = [s for s in map(load_claude_log, args.claude_log) if s]
        if not sessions:
            raise SystemExit("No responses found in these logs.")
        result = merge([replay(s, binary, args.repeat) for s in sessions])
        print(report(f"{len(sessions)} real Claude Code session(s)", "recorded by the provider", result, args.repeat))
    else:
        result = replay(load_scenario(args.scenario), binary, args.repeat)
        print(report("Scripted session", "**simulated** from text sizes, not measured", result, args.repeat))


if __name__ == "__main__":
    main()
