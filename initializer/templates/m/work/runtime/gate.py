#!/usr/bin/env python3
"""Generic dispatch & submission gate checks for CodingHub projects (stdlib only)."""
from __future__ import annotations
import argparse, json, os, re, subprocess, sys
from datetime import datetime
from pathlib import Path

P = os.environ.get("CODINGHUB_ROOT") or str(Path(__file__).resolve().parents[2])
DEFAULT_STATE = Path(P) / "work/runtime/active-batch.json"
PLACEHOLDER_RE = re.compile(r"^(none|null|n/a|na|tbd|todo|待定|无|暂无|-)$", re.I)
HIGH_RISK_RE = (
    re.compile(r"(^|[/_-])(auth|login|oauth|token|rbac|perm|permission|keyring|credential|secret)([/_.-]|$)", re.I),
    re.compile(r"(^|[/_-])migrations?([/_.-]|$)", re.I),
    re.compile(r"(^|[/_-])(release|publish)[^/]*\.(sh|py|rs|mjs|ts|go)$", re.I),
)
PATH_TOKEN_RE = re.compile(
    r"(?:^|[\s`\"'(,：:、])("
    r"(?!https?://|file://|ftp://)(?:\.?[A-Za-z0-9_-]+/)+[A-Za-z0-9._/*{}\[\]-]*"
    r"|[A-Za-z0-9_.-]+\.(?:rs|py|mjs|cjs|js|ts|tsx|jsx|go|java|kt|c|cc|cpp|h|hpp|sh|bash|zsh|toml|json|ya?ml|md|txt|sql|css|scss|html|xml|ini|cfg|conf|lock|mod|sum|mk|cmake|gradle|rb|php|swift|zig|ex|exs)"
    r"|(?:Makefile|Dockerfile|Justfile|Procfile|Vagrantfile|Jenkinsfile|Brewfile|Gemfile|Rakefile)(?=$|[\s`\"'),;:、])"
    r")"
)

def load_state(path: Path) -> dict | None:
    if not path.is_file():
        return None
    try:
        return json.loads(path.read_text(encoding="utf-8"))
    except Exception:
        return None

def extract_whitelist(text: str) -> list[str]:
    in_wl, lines = False, []
    for line in text.splitlines():
        if re.search(r"白名单|whitelist|allowed_paths|独占修改", line, re.I):
            in_wl = True; lines.append(line)
        elif in_wl:
            if re.match(r"^#{1,6}\s+", line): in_wl = False
            else: lines.append(line)
    out, seen = [], set()
    for m in PATH_TOKEN_RE.finditer("\n".join(lines) if lines else text):
        tok = m.group(1).rstrip(".,;:)`\"'")
        if tok not in seen:
            seen.add(tok); out.append(tok)
    return out

def extract_line_limit(text: str) -> int | None:
    for rx in (
        re.compile(r"(?:改动行数|新增代码|行数上限|max_lines)\s*(?:<=|≤|[:：]\s*(?:<=|≤)?)\s*`?(\d+)`?", re.I),
        re.compile(r"(?:<=|≤)\s*`?(\d+)`?\s*行"),
    ):
        if m := rx.search(text):
            return int(m.group(1))
    return None

def has_real_run(text: str) -> bool:
    if re.search(r"real_run_cmd\s*[:：]\s*`?doc-only`?", text, re.I):
        return True
    for rx in (re.compile(r"real_run_cmd\s*[:：]\s*(.+)", re.I), re.compile(r"(?:真跑命令|真跑动作|human\s*点哪几下)\s*[:：]\s*(.+)", re.I)):
        for m in rx.finditer(text):
            val = m.group(1).strip().strip("`").strip()
            if val and not PLACEHOLDER_RE.match(val):
                return True
    return False

def parse_duration_sec(text: str, label: str) -> float | None:
    m = re.search(rf"(?:{label})\s*[:：]?\s*`?(\d+(?:\.\d+)?)\s*(小时|hrs?|h|分钟|分|mins?|m|秒|secs?|s)?`?", text, re.I)
    if not m:
        return None
    val, unit = float(m.group(1)), (m.group(2) or "s").lower()
    if unit in ("小时", "hr", "hrs", "h"): return val * 3600.0
    if unit in ("分钟", "分", "min", "mins", "m"): return val * 60.0
    return val

def cmd_order(args: argparse.Namespace) -> int:
    p = Path(args.order_md)
    if not p.is_file():
        print(f"GATE_ERROR: order file not found: {p}", file=sys.stderr); return 2
    text = p.read_text(encoding="utf-8")
    state = load_state(Path(args.state))
    if state and not args.fast_lane and not args.stage_blocker:
        batch_id, tasks = str(state.get("batch", "")).strip(), [str(t) for t in state.get("tasks", [])]
        if batch_id and batch_id not in text and not any(t and t in text for t in tasks):
            print(f"GATE_LOCK_REJECT: order not in active locked batch ({batch_id})", file=sys.stderr); return 3
    errors: list[str] = []
    if not re.search(r"(?:时限|截止|deadline|交付时间)", text, re.I): errors.append("missing delivery deadline (时限/deadline)")
    if not re.search(r"(?:base_commit|基线|[0-9a-f]{7,40})", text, re.I): errors.append("missing base commit / baseline")
    wl = extract_whitelist(text)
    if not wl: errors.append("missing file whitelist (白名单/whitelist)")
    lim = extract_line_limit(text)
    if lim is not None and lim > 3000: errors.append(f"line limit exceeds 3000 (found {lim})")
    if re.search(r"(?:同时改两仓|双仓合改|混改多仓)", text): errors.append("single order must not mix multiple repositories")
    if re.search(r"\b(?:cargo|npm\s+run\s+build|pnpm\s+build|pytest)\b", text) and not re.search(r"ch-build", text):
        errors.append("build/test orders must reference ch-build")
    ext_m = re.search(r"external_io\s*[:：]\s*`?([^\n`]+)`?", text, re.I)
    if ext_m and ext_m.group(1).strip().lower() not in ("none", "无"):
        fx = re.search(r"fixture_path\s*[:：]\s*`?([^\n`]+)`?", text, re.I)
        sm = re.search(r"smoke_cmd\s*[:：]\s*`?([^\n`]+)`?", text, re.I)
        if not fx or PLACEHOLDER_RE.match(fx.group(1).strip()): errors.append("external_io != none requires non-empty fixture_path")
        if not sm or PLACEHOLDER_RE.match(sm.group(1).strip()): errors.append("external_io != none requires non-empty smoke_cmd")
    if not has_real_run(text): errors.append("missing non-empty real-run action (real_run_cmd / 真跑命令 / doc-only)")
    if re.search(r"(?:顺手改|夹带额外|顺便修其他)", text): errors.append("order must not bundle unrelated changes")
    if args.fast_fix:
        if not (1 <= len(wl) <= 3): errors.append(f"--fast-fix requires 1..3 whitelist files (found {len(wl)})")
        if lim is None or lim > 80: errors.append(f"--fast-fix requires line limit <= 80 (found {lim})")
        risk = [x for x in wl if any(rx.search(x) for rx in HIGH_RISK_RE)]
        if risk: errors.append(f"--fast-fix forbidden on high-risk paths: {', '.join(risk)}")
    if errors:
        for e in errors: print(f"GATE_FAIL: {e}", file=sys.stderr)
        return 1
    print("GATE_OK: order passed"); return 0

def run_git(repo: Path, git_args: list[str]) -> str:
    proc = subprocess.run(["git", "-C", str(repo), *git_args], capture_output=True, text=True, check=False)
    if proc.returncode != 0: raise RuntimeError(proc.stderr.strip() or f"git exit {proc.returncode}")
    return proc.stdout

def cmd_diff_audit(args: argparse.Namespace) -> int:
    repo, errors = Path(args.repo), []
    try:
        ns = run_git(repo, ["diff", "-M", "--name-status", args.base])
        num = run_git(repo, ["diff", "-M", "--numstat", args.base])
        untracked = [x.strip() for x in run_git(repo, ["ls-files", "--others", "--exclude-standard"]).splitlines() if x.strip()]
    except RuntimeError as exc:
        print(f"GATE_ERROR: {exc}", file=sys.stderr); return 2
    changed = [ln.split("\t")[-1] for ln in ns.splitlines() if ln.strip()] + untracked
    total_lines = sum(int(c) for ln in num.splitlines() for c in ln.split("\t")[:2] if c.isdigit())
    if args.fast_fix:
        if len(changed) > 3: errors.append(f"--fast-fix changed files > 3 (found {len(changed)})")
        if total_lines > 80: errors.append(f"--fast-fix changed lines > 80 (found {total_lines})")
    if args.submission:
        sp = Path(args.submission)
        if not sp.is_file(): errors.append(f"submission not found: {sp}")
        else:
            st = sp.read_text(encoding="utf-8")
            c_s, t_s = parse_duration_sec(st, r"写码耗时"), parse_duration_sec(st, r"(?:测验|测试)耗时")
            if c_s is None or t_s is None: errors.append("submission missing numeric 写码耗时 and 测验耗时")
            elif t_s > c_s:
                rm = re.search(r"(?:原因|说明|测超写因)\s*[:：]\s*(.+)", st)
                if not rm or PLACEHOLDER_RE.match(rm.group(1).strip().strip("`")):
                    errors.append("test duration exceeds coding duration without non-empty reason")
    if errors:
        for e in errors: print(f"GATE_FAIL: {e}", file=sys.stderr)
        return 1
    print(f"GATE_OK: diff-audit passed ({len(changed)} files, {total_lines} lines)"); return 0

def cmd_lock(args: argparse.Namespace) -> int:
    cp = Path(args.contract)
    if not cp.is_file(): print(f"GATE_ERROR: contract not found: {cp}", file=sys.stderr); return 2
    text = cp.read_text(encoding="utf-8")
    tasks = sorted(set(re.findall(r"\bT\d{3,}\b", text)))
    first = next((ln.strip().lstrip("# ") for ln in text.splitlines() if ln.strip()), cp.stem)
    sp = Path(args.state); sp.parent.mkdir(parents=True, exist_ok=True)
    sp.write_text(json.dumps({"batch": first[:80], "contract": str(cp), "tasks": tasks, "locked_at": datetime.now().isoformat(timespec="seconds")}, ensure_ascii=False, indent=2) + "\n", encoding="utf-8")
    print(f"GATE_OK: locked batch ({len(tasks)} tasks)"); return 0

def cmd_unlock(args: argparse.Namespace) -> int:
    sp = Path(args.state)
    if sp.exists(): sp.unlink()
    print("GATE_OK: unlocked"); return 0

def cmd_status(args: argparse.Namespace) -> int:
    st = load_state(Path(args.state))
    print(json.dumps(st, ensure_ascii=False) if st else "GATE_STATUS: unlocked")
    return 0

def cmd_stage(args: argparse.Namespace) -> int:
    try: elapsed_h = (datetime.now() - datetime.fromisoformat(args.start_time)).total_seconds() / 3600.0
    except ValueError: print("GATE_ERROR: invalid ISO start_time", file=sys.stderr); return 2
    if elapsed_h > args.max_hours:
        print(f"GATE_FAIL: stage {args.stage_no} ({args.first_task}) exceeded {args.max_hours}h ({elapsed_h:.2f}h); notify 项目负责人 / human", file=sys.stderr); return 1
    print(f"GATE_OK: stage {args.stage_no} ({args.first_task}) within budget ({elapsed_h:.2f}h / {args.max_hours}h)"); return 0

def main(argv: list[str]) -> int:
    ap = argparse.ArgumentParser(prog="gate.py")
    sub = ap.add_subparsers(dest="cmd", required=True)
    p = sub.add_parser("order"); p.add_argument("order_md"); p.add_argument("--state", default=str(DEFAULT_STATE))
    p.add_argument("--stage-blocker", default=None); p.add_argument("--fast-lane", action="store_true"); p.add_argument("--fast-fix", action="store_true"); p.set_defaults(func=cmd_order)
    p = sub.add_parser("diff-audit"); p.add_argument("--repo", required=True); p.add_argument("--base", required=True)
    p.add_argument("--submission", default=None); p.add_argument("--fast-fix", action="store_true"); p.set_defaults(func=cmd_diff_audit)
    p = sub.add_parser("lock"); p.add_argument("--contract", required=True); p.add_argument("--state", default=str(DEFAULT_STATE)); p.set_defaults(func=cmd_lock)
    p = sub.add_parser("unlock"); p.add_argument("--state", default=str(DEFAULT_STATE)); p.set_defaults(func=cmd_unlock)
    p = sub.add_parser("status"); p.add_argument("--state", default=str(DEFAULT_STATE)); p.set_defaults(func=cmd_status)
    p = sub.add_parser("stage"); p.add_argument("stage_no"); p.add_argument("first_task"); p.add_argument("start_time"); p.add_argument("max_hours", type=float); p.set_defaults(func=cmd_stage)
    args = ap.parse_args(argv)
    return int(args.func(args))

if __name__ == "__main__":
    raise SystemExit(main(sys.argv[1:]))
