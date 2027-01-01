#!/usr/bin/env python3
"""Stage 200 gate checks: order validation and diff-audit (pure Python 3 stdlib)."""
from __future__ import annotations
import argparse, os, re, subprocess, sys
from pathlib import Path

LIFECYCLE_PROD_SCRIPTS = {"scripts/codex-pane-launch.sh", "scripts/agy-shim.sh", "scripts/agent-shim.sh"}
HIGH_RISK_PATTERNS = (
    re.compile(r"(^|[/_-])(auth|login|oauth|token|rbac|perm|permission|keyring|credential|secret)([/_.-]|$)", re.I),
    re.compile(r"(^|[/_-])migrations?([/_.-]|$)", re.I),
    re.compile(r"^crates/codinghub-mail/src/", re.I),
    re.compile(r"(^|[/_-])(release|publish)[^/]*\.(sh|py|rs|mjs)$", re.I),
)
TOP_LEVEL_IT_RE = re.compile(r"^crates/[^/]+/tests/([^/]+)\.rs$")
RS_TEST_FILE_RE = re.compile(r"(^|/)tests?\.rs$|_tests?\.rs$|(^|/)test_[^/]+\.rs$")
PLACEHOLDER_RE = re.compile(r"^(none|null|n/a|na|tbd|todo|待定|无|暂无|-)$", re.I)
PATH_TOKEN_RE = re.compile(
    r"(?:^|[\s`\"'(,])((?:crates|agent-panel|scripts|web|tests|\.agents|initializer|config|docs|deploy)/"
    r"[A-Za-z0-9._/*{}\[\]-]+|(?:install|uninstall)\.sh)"
)
CFG_TEST_RE = re.compile(r"^#\[cfg\(test\)\]$")
MOD_DECL_RE = re.compile(r"^(?:pub(?:\([^)]*\))?\s+)?mod\s+[A-Za-z_][A-Za-z0-9_]*;$")
CFG_TEST_MOD_INLINE_RE = re.compile(r"^#\[cfg\(test\)\]\s+(?:pub(?:\([^)]*\))?\s+)?mod\s+[A-Za-z_][A-Za-z0-9_]*;$")

def is_rs_test_path(rel_path: str) -> bool:
    p = rel_path.strip().lstrip("./")
    return "/tests/" in f"/{p}" or bool(RS_TEST_FILE_RE.search(p))

def is_lifecycle_prod_path(rel_path: str) -> bool:
    p = rel_path.strip().lstrip("./")
    if p in LIFECYCLE_PROD_SCRIPTS:
        return True
    if p.startswith(("crates/codinghub-lifecycle/src/", "crates/codinghub-engines/src/", "agent-panel/src/")):
        return not is_rs_test_path(p)
    return False

def is_high_risk_path(rel_path: str) -> bool:
    p = rel_path.strip().lstrip("./")
    return any(rx.search(p) for rx in HIGH_RISK_PATTERNS)

def is_new_top_level_integration_test(rel_path: str) -> bool:
    m = TOP_LEVEL_IT_RE.match(rel_path.strip().lstrip("./"))
    return bool(m and m.group(1) != "it")

def extract_whitelist_paths(text: str) -> list[str]:
    in_wl, wl_lines = False, []
    for line in text.splitlines():
        if re.search(r"白名单|whitelist|allowed_paths|独占修改", line, re.I):
            in_wl = True
            wl_lines.append(line)
        elif in_wl:
            if re.match(r"^#{1,6}\s+", line):
                in_wl = False
            else:
                wl_lines.append(line)
    paths, seen = [], set()
    for m in PATH_TOKEN_RE.finditer("\n".join(wl_lines) if wl_lines else text):
        tok = m.group(1).rstrip(".,;:)`\"'")
        if tok not in seen:
            seen.add(tok)
            paths.append(tok)
    return paths

def has_valid_real_run_action(text: str) -> bool:
    if re.search(r"real_run_cmd\s*[:：]\s*`?doc-only`?", text, re.I):
        return True
    for rx in (re.compile(r"real_run_cmd\s*[:：]\s*(.+)", re.I),
               re.compile(r"(?:真跑命令|真跑动作|human\s*点哪几下)\s*[:：]\s*(.+)", re.I)):
        for m in rx.finditer(text):
            val = m.group(1).strip().strip("`").strip()
            if val and not PLACEHOLDER_RE.match(val):
                return True
    heading_rx = re.compile(r"^(?:#{1,6}\s*|[-*]\s*\*\*)(?:真跑命令|真跑动作|human\s*点哪几下)", re.I)
    lines = text.splitlines()
    for i, line in enumerate(lines):
        if heading_rx.search(line):
            for nxt in lines[i + 1 : i + 6]:
                s = nxt.strip().lstrip("-*").strip().strip("`").strip()
                if not s or s.startswith("```"):
                    continue
                if re.match(r"^#{1,6}\s+", nxt):
                    break
                if not PLACEHOLDER_RE.match(s):
                    return True
    return False

def has_12_cell_matrix_spec(text: str) -> bool:
    has_12 = bool(re.search(r"(?:12\s*格|全格矩阵|launch_seam_matrix|三入口.*四引擎|四引擎.*12)", text, re.I))
    has_eng = bool(re.search(r"(?:三引擎|四引擎|各引擎)", text) or (
        re.search(r"\bclaude\b", text, re.I) and re.search(r"\bcodex\b", text, re.I) and re.search(r"\bagy\b", text, re.I)
    ))
    return has_12 and has_eng

def extract_line_limit(text: str) -> int | None:
    for rx in (re.compile(r"(?:改动行数|新增代码|行数上限|max_lines)\s*(?:<=|≤|[:：]\s*(?:<=|≤)?)\s*`?(\d+)`?", re.I),
               re.compile(r"(?:<=|≤)\s*`?(\d+)`?\s*行")):
        m = rx.search(text)
        if m:
            return int(m.group(1))
    return None

def parse_duration_seconds(text: str, label_pattern: str) -> float | None:
    m = re.search(
        rf"(?:{label_pattern})\s*[:：]?\s*`?(\d+(?:\.\d+)?)\s*(小时|hrs?|h|分钟|分|mins?|m|秒|secs?|s)?`?",
        text, re.I,
    )
    if not m:
        return None
    val = float(m.group(1))
    unit = (m.group(2) or "s").lower()
    if unit in ("小时", "hr", "hrs", "h"):
        return val * 3600.0
    if unit in ("分钟", "分", "min", "mins", "m"):
        return val * 60.0
    return val

def cmd_order(args: argparse.Namespace) -> int:
    p = Path(args.order_md)
    if not p.is_file():
        print(f"ERROR: order file not found: {p}", file=sys.stderr)
        return 2
    text, errors = p.read_text(encoding="utf-8"), []
    if not has_valid_real_run_action(text):
        errors.append("missing non-empty real-run action (real_run_cmd / 真跑命令 / 真跑动作 / human 点哪几下)")
    wl = extract_whitelist_paths(text)
    prod_hits = [x for x in wl if is_lifecycle_prod_path(x)]
    if prod_hits and not has_12_cell_matrix_spec(text):
        errors.append(f"lifecycle/engine production paths ({', '.join(prod_hits[:3])}) require explicit 12-cell matrix")
    if args.fast_fix:
        non_ren = [x for x in wl if "R100" not in x]
        if not non_ren or len(non_ren) > 3:
            errors.append(f"--fast-fix requires 1..3 whitelist files (found {len(non_ren)})")
        lim = extract_line_limit(text)
        if lim is None or lim > 80:
            errors.append(f"--fast-fix requires stated line limit <= 80 (found: {lim})")
        repo_roots = {
            m.group(1).lower()
            for m in re.finditer(
                r"(?:^|[\s`\"'(,])(?:(?:\.\./)+)?([A-Za-z0-9._-]+)/(?:crates|scripts|web|src|tests|initializer)/",
                text,
            )
        }
        if len(repo_roots) > 1:
            errors.append("--fast-fix must target a single repository")
        risk = [x for x in wl if is_high_risk_path(x)]
        if risk:
            errors.append(f"--fast-fix forbidden on high-risk paths: {', '.join(risk)}")
        if re.search(r"(?:公开发版|登录鉴权|权限放宽|不可逆迁移|删改用户数据)", text):
            if not re.search(r"(?:不涉|非|禁)[^\n]*(?:公开发版|登录鉴权|权限放宽|不可逆迁移)", text):
                errors.append("--fast-fix forbidden on high-risk scope")
    if errors:
        for e in errors:
            print(f"GATE_FAIL: {e}", file=sys.stderr)
        return 2
    print("GATE_OK: order checks passed")
    return 0

def run_git(repo_dir: Path, git_args: list[str]) -> str:
    proc = subprocess.run(["git", "-C", str(repo_dir), *git_args], capture_output=True, text=True, check=False)
    if proc.returncode != 0:
        raise RuntimeError(f"git {' '.join(git_args)} failed ({proc.returncode}): {proc.stderr.strip()}")
    return proc.stdout

def is_cfg_test_mod_mount_only_diff(repo_dir: Path, base_ref: str, rel_path: str) -> bool:
    if not rel_path.endswith(".rs"):
        return False
    diff_out = run_git(repo_dir, ["diff", "-U0", base_ref, "--", rel_path])
    added: list[str] = []
    for raw in diff_out.splitlines():
        if raw.startswith(("--- ", "+++ ", "@@", "diff ", "index ")):
            continue
        if raw.startswith("-"):
            if raw[1:].strip():
                return False
        elif raw.startswith("+"):
            s = raw[1:].strip()
            if s:
                added.append(s)
    if not added:
        return False
    i, saw_mount = 0, False
    while i < len(added):
        if CFG_TEST_MOD_INLINE_RE.match(added[i]):
            saw_mount = True
            i += 1
        elif CFG_TEST_RE.match(added[i]) and i + 1 < len(added) and MOD_DECL_RE.match(added[i + 1]):
            saw_mount = True
            i += 2
        else:
            return False
    return saw_mount

def parse_name_status(out: str) -> list[tuple[str, str, str | None]]:
    res = []
    for raw in out.splitlines():
        if not raw.strip():
            continue
        parts = raw.split("\t")
        if parts[0].startswith(("R", "C")) and len(parts) >= 3:
            res.append((parts[0], parts[2], parts[1]))
        elif len(parts) >= 2:
            res.append((parts[0], parts[1], None))
    return res

def parse_numstat_total(out: str) -> int:
    total = 0
    for raw in out.splitlines():
        parts = raw.split("\t")
        if len(parts) >= 2:
            total += sum(int(c) for c in (parts[0], parts[1]) if c.isdigit())
    return total

def count_file_lines(path: Path) -> int:
    if not path.is_file():
        return 0
    data = path.read_bytes()
    return 0 if not data else data.count(b"\n") + (0 if data.endswith(b"\n") else 1)

def audit_submission(sub_path: Path, touches_lifecycle_prod: bool) -> list[str]:
    if not sub_path.is_file():
        return [f"submission file not found: {sub_path}"]
    text, errs = sub_path.read_text(encoding="utf-8"), []
    code_s = parse_duration_seconds(text, r"写码耗时")
    test_s = parse_duration_seconds(text, r"(?:测验|测试)耗时")
    if code_s is None or test_s is None:
        errs.append("submission missing numeric coding/testing duration (写码耗时 & 测验耗时)")
    elif test_s > code_s:
        rm = re.search(r"(?:原因|说明|测超写因)\s*[:：]\s*(.+)", text)
        if not rm or PLACEHOLDER_RE.match(rm.group(1).strip().strip("`")):
            errs.append(f"submission has test_time ({test_s}s) > code_time ({code_s}s) without non-empty reason")
    if touches_lifecycle_prod:
        if not has_12_cell_matrix_spec(text):
            errs.append("lifecycle/engine production diff requires 12-cell real-run record in submission")
        if re.search(r"(?:人工(?:代)?点信任|手动补软链|手动催看门狗)[^\n]{0,20}(?:算通过|通过|pass|豁免)", text, re.I):
            errs.append("submission contains forbidden manual-bypass pass claim")
    return errs

def cmd_diff_audit(args: argparse.Namespace) -> int:
    repo_dir, errors = Path(args.repo), []
    try:
        tracked = parse_name_status(run_git(repo_dir, ["diff", "-M", "--name-status", args.base]))
        untracked = [ln.strip() for ln in run_git(repo_dir, ["ls-files", "--others", "--exclude-standard"]).splitlines() if ln.strip()]
        numstat = run_git(repo_dir, ["diff", "-M", "--numstat", args.base])
    except RuntimeError as exc:
        print(f"GATE_FAIL: {exc}", file=sys.stderr)
        return 2
    for st, path, _ in tracked:
        if st.startswith(("A", "C", "R")) and is_new_top_level_integration_test(path):
            errors.append(f"forbidden new top-level integration test binary: {path} (merge into tests/it/)")
    for u in untracked:
        if is_new_top_level_integration_test(u):
            errors.append(f"forbidden untracked top-level integration test binary: {u} (merge into tests/it/)")
    non_r100 = [p for st, p, _ in tracked if st != "R100"] + untracked
    if args.fast_fix:
        if len(non_r100) > 3:
            errors.append(f"--fast-fix changed file count exceeds 3 (found {len(non_r100)})")
        total_lines = parse_numstat_total(numstat) + sum(count_file_lines(repo_dir / u) for u in untracked)
        if total_lines > 80:
            errors.append(f"--fast-fix total changed lines exceeds 80 (found {total_lines})")
        risk = [p for p in non_r100 if is_high_risk_path(p)]
        if risk:
            errors.append(f"--fast-fix touched high-risk paths: {', '.join(risk)}")
    touches_prod = False
    for st, path, _ in tracked:
        if is_lifecycle_prod_path(path):
            if st.startswith("M") and is_cfg_test_mod_mount_only_diff(repo_dir, args.base, path):
                continue
            touches_prod = True
    if any(is_lifecycle_prod_path(u) for u in untracked):
        touches_prod = True
    if args.submission:
        errors.extend(audit_submission(Path(args.submission), touches_prod))
    if errors:
        for e in errors:
            print(f"GATE_FAIL: {e}", file=sys.stderr)
        return 2
    print(f"GATE_OK: diff-audit passed (tracked={len(tracked)}, untracked={len(untracked)}, lifecycle_prod={touches_prod})")
    return 0

def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description="CodingHub Stage 200 gate checks")
    sub = parser.add_subparsers(dest="subcommand", required=True)
    p_o = sub.add_parser("order")
    p_o.add_argument("order_md")
    p_o.add_argument("--fast-fix", action="store_true")
    p_o.set_defaults(func=cmd_order)
    p_d = sub.add_parser("diff-audit")
    p_d.add_argument("--repo", required=True)
    p_d.add_argument("--base", required=True)
    p_d.add_argument("--submission")
    p_d.add_argument("--fast-fix", action="store_true")
    p_d.set_defaults(func=cmd_diff_audit)
    args = parser.parse_args(argv)
    return args.func(args)

if __name__ == "__main__":
    sys.exit(main())
