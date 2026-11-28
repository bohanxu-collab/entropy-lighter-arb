#!/usr/bin/env python3
"""Push engine alerts to ntfy (https://ntfy.sh). Standard library only.

Watches, every few seconds:
  * each engine's console log (logs/console-<SYM>.log) for halts, risk actions,
    venue outages, reconcile mismatches, errors and tracebacks
  * each engine's systemd unit (entropy-lighter@<SYM>) for stops and crash loops

The same alert is not repeated within --dedup seconds.

    python3 notify/ntfy_alerts.py --topic <your-secret-topic> --symbols TKN --log-dir /opt/bot/logs

Pick a long random topic name: anyone who knows it can read your alerts.
The topic can also come from the NTFY_TOPIC environment variable.
"""
from __future__ import annotations

import argparse
import os
import re
import subprocess
import time
import urllib.request

LOG_RULES = [   # (regex, title, ntfy priority) - first match wins: specific before generic
    (r"HALTED after|CRITICAL.*HALTED", "engine halted", "urgent"),
    (r"\[MIDLINE\] drift", "midline drifted, re-centred", "default"),
    (r"\[RESUME\]", "halt cooldown over, trading resumed", "default"),
    (r"\[CAP\] .* close-only", "dynamic cap unreadable, close-only", "high"),
    (r"\[RISK\] TOPUP failed", "margin top-up failed", "urgent"),
    (r"\[RISK\] REDUCE (aborted|leg .* err)", "auto-reduce failed", "urgent"),
    (r"\[RISK\] TOPUP", "margin topped up", "high"),
    (r"\[RISK\] REDUCE", "position auto-reduced", "urgent"),
    (r"API unreachable", "venue unreachable, trading paused", "high"),
    (r"reconcile: chain", "on-chain position differs from local", "high"),
    (r"rate limited", "rate limited", "default"),
    (r"margin rejection", "order rejected for margin", "high"),
    (r"startup error:|cannot fetch starting position", "engine failed to start", "urgent"),
    (r"Traceback|CRITICAL", "critical error", "urgent"),
    (r"\bERROR\b", "error", "high"),
]
RULES = [(re.compile(rx), title, prio) for rx, title, prio in LOG_RULES]
RESTART_LOOP_N = 3        # unit restarts within RESTART_LOOP_SEC -> "crash loop" push
RESTART_LOOP_SEC = 900
START_GRACE = 120         # no "stopped" pushes right after this monitor (re)starts


class Notifier:
    def __init__(self, server: str, topic: str, dedup: float, prefix: str = "") -> None:
        self.url = f"{server.rstrip('/')}/{topic}"
        self.dedup = dedup
        self.prefix = prefix
        self.last: dict[str, float] = {}

    def send(self, key: str, title: str, body: str, prio: str = "high") -> None:
        now = time.time()
        if now - self.last.get(key, 0.0) < self.dedup:
            return
        title = self.prefix + title
        print(time.strftime("%H:%M:%S"), title, "|", body.replace("\n", " / "), flush=True)
        for _ in range(2):
            try:
                req = urllib.request.Request(self.url, data=body.encode("utf-8"), headers={
                    "Title": title.encode("utf-8"), "Priority": prio,
                    "Tags": "rotating_light" if prio in ("high", "urgent") else "warning"})
                urllib.request.urlopen(req, timeout=15).read()
                self.last[key] = now   # stamped only when sent, so a failed push is retried
                return
            except Exception as e:
                print("ntfy send failed:", repr(e), flush=True)
                time.sleep(1)


class LogTail:
    """New lines appended to a file since the last call (starts at the current end)."""

    def __init__(self, path: str) -> None:
        self.path = path
        self.pos = os.path.getsize(path) if os.path.exists(path) else 0

    def new_lines(self) -> list[str]:
        if not os.path.exists(self.path):
            return []
        if os.path.getsize(self.path) < self.pos:   # truncated or rotated
            self.pos = 0
        with open(self.path, errors="replace") as fh:
            fh.seek(self.pos)
            data = fh.read()
            self.pos = fh.tell()
        return data.splitlines()


def unit_state(unit: str) -> str:
    """`systemctl is-active <unit>`, retried once ('' = unknown, never alerted on)."""
    for _ in range(2):
        try:
            st = subprocess.run(["systemctl", "is-active", unit], capture_output=True,
                                text=True, timeout=10).stdout.strip()
        except (subprocess.TimeoutExpired, OSError):
            st = ""
        if st:
            return st
        time.sleep(2)
    return ""


def check_log(sym: str, tail: LogTail, n: Notifier) -> None:
    for line in tail.new_lines():
        for rx, title, prio in RULES:
            if rx.search(line):
                n.send(f"log-{sym}-{title}", f"{sym}: {title}", line[-400:], prio)
                break


def check_unit(sym: str, unit: str, n: Notifier, st: dict, started: float) -> None:
    state = unit_state(unit)
    if not state:
        return
    prev = st.get(unit)
    st[unit] = state
    if state == "active":
        if prev and prev != "active":
            restarts = [t for t in st.get(unit + "-restarts", []) if time.time() - t < RESTART_LOOP_SEC]
            restarts.append(time.time())
            st[unit + "-restarts"] = restarts
            if len(restarts) >= RESTART_LOOP_N:
                n.send(f"loop-{sym}", f"{sym}: crash loop",
                       f"{unit} restarted {len(restarts)} times in {RESTART_LOOP_SEC // 60} min", "urgent")
        return
    if time.time() - started < START_GRACE:
        return
    n.send(f"unit-{sym}", f"{sym}: engine not running", f"{unit} is {state}", "urgent")


def main() -> None:
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--topic", default=os.environ.get("NTFY_TOPIC"), help="ntfy topic (or NTFY_TOPIC)")
    ap.add_argument("--symbols", required=True, help="comma-separated, e.g. TKN,ABC")
    ap.add_argument("--server", default=os.environ.get("NTFY_SERVER", "https://ntfy.sh"))
    ap.add_argument("--log-dir", default="logs", help="directory holding console-<SYM>.log")
    ap.add_argument("--unit", default="entropy-lighter@{sym}", help="systemd unit name template ('' = skip)")
    ap.add_argument("--interval", type=float, default=5.0, help="seconds between checks")
    ap.add_argument("--dedup", type=float, default=900.0, help="seconds before the same alert repeats")
    ap.add_argument("--prefix", default="", help="text put before every title, e.g. a server name")
    ap.add_argument("--test", action="store_true", help="send one test push and exit")
    a = ap.parse_args()
    if not a.topic:
        ap.error("--topic or NTFY_TOPIC is required")

    n = Notifier(a.server, a.topic, a.dedup, a.prefix)
    if a.test:
        n.send("test", "test alert", "ntfy_alerts.py can reach your topic.", "default")
        return
    syms = [s.strip() for s in a.symbols.split(",") if s.strip()]
    tails = {s: LogTail(os.path.join(a.log_dir, f"console-{s}.log")) for s in syms}
    st: dict = {}
    started = time.time()
    print(f"watching {', '.join(syms)} -> {a.server}/<topic>", flush=True)
    while True:
        for s in syms:
            try:
                check_log(s, tails[s], n)
                if a.unit:
                    check_unit(s, a.unit.format(sym=s), n, st, started)
            except Exception as e:   # one bad check must not stop the monitor
                print(time.strftime("%H:%M:%S"), f"[WARN] {s}: {e!r}", flush=True)
        time.sleep(a.interval)


if __name__ == "__main__":
    main()
