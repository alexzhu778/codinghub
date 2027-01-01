#!/usr/bin/env python3
"""Stage 200 rename- and untracked-aware max effective lines ratchet."""
from __future__ import annotations
import argparse, json, subprocess, sys
from pathlib import Path

DEFAULT_MAX_LINES = 600

def is_in_scope(rel_path: str) -> bool:
    p = rel_path.strip().lstrip("./")
    if p.endswith(".sh"):
        return False
    return (
        (p.startswith(("crates/", "agent-panel/src/")) and p.endswith(".rs"))
        or (p.startswith("web/src/") and p.endswith((".ts", ".tsx")))
        or (p.startswith("tests/") and p.endswith((".mjs", ".js", ".py")))
    )

def count_effective_lines_text(text: str, rel_path: str = "") -> int:
    # Only Python uses `#` line comments; Rust `#[...]` / `#![...]` attributes are real code lines.
    comment_prefix = "#" if rel_path.endswith(".py") else "//"
    return sum(1 for ln in text.splitlines() if (s := ln.strip()) and not s.startswith(comment_prefix))

def run_git(repo_dir: Path, git_args: list[str]) -> str:
    proc = subprocess.run(["git", "-C", str(repo_dir), *git_args], capture_output=True, text=True, check=False)
    if proc.returncode != 0:
        raise RuntimeError(f"git {' '.join(git_args)} failed ({proc.returncode}): {proc.stderr.strip()}")
    return proc.stdout

def count_at_ref(repo_dir: Path, base_ref: str, rel_path: str) -> int | None:
    proc = subprocess.run(["git", "-C", str(repo_dir), "show", f"{base_ref}:{rel_path}"], capture_output=True, text=True, check=False)
    return None if proc.returncode != 0 else count_effective_lines_text(proc.stdout, rel_path)

def load_baseline(path: Path) -> dict[str, int]:
    if not path.is_file():
        return {}
    raw = json.loads(path.read_text(encoding="utf-8"))
    src = raw["files"] if isinstance(raw, dict) and isinstance(raw.get("files"), dict) else raw
    return {str(k): int(v) for k, v in src.items() if isinstance(v, (int, float))} if isinstance(src, dict) else {}

def cmd_generate(args: argparse.Namespace) -> int:
    repo_dir = Path(args.repo).resolve()
    base_ref = args.base or "HEAD"
    resolved_commit = run_git(repo_dir, ["rev-parse", base_ref]).strip()
    files_map: dict[str, int] = {}
    ls_out = run_git(repo_dir, ["ls-tree", "-r", "--name-only", resolved_commit])
    for rel in sorted(ln.strip() for ln in ls_out.splitlines() if ln.strip()):
        if not is_in_scope(rel):
            continue
        eff = count_at_ref(repo_dir, resolved_commit, rel)
        if eff is not None and eff > args.max_lines:
            files_map[rel] = eff
    out = Path(args.output)
    out.parent.mkdir(parents=True, exist_ok=True)
    out.write_text(
        json.dumps({"base_commit": resolved_commit, "max_lines": args.max_lines, "files": files_map}, indent=2, ensure_ascii=False) + "\n",
        encoding="utf-8",
    )
    print(f"RATCHET_GENERATED: {len(files_map)} files > {args.max_lines} effective lines at {resolved_commit} -> {out}")
    return 0

def cmd_check(args: argparse.Namespace) -> int:
    repo_dir = Path(args.repo).resolve()
    baseline = load_baseline(Path(args.baseline) if args.baseline else repo_dir / "config" / "max-lines-baseline.json")
    try:
        ns_out = run_git(repo_dir, ["diff", "-M", "--name-status", args.base])
        untracked = run_git(repo_dir, ["ls-files", "--others", "--exclude-standard"]).splitlines()
    except RuntimeError as exc:
        print(f"RATCHET_FAIL: {exc}", file=sys.stderr)
        return 2
    candidates: list[tuple[str, str, str | None]] = []
    for raw in ns_out.splitlines():
        parts = raw.split("\t")
        if not parts[0] or parts[0].startswith("D"):
            continue
        if parts[0].startswith(("R", "C")) and len(parts) >= 3:
            candidates.append((parts[0], parts[2], parts[1]))
        elif len(parts) >= 2:
            candidates.append((parts[0], parts[1], None))
    candidates.extend(("?", u.strip(), None) for u in untracked if u.strip())
    violations, checked = [], 0
    for st, rel, old in candidates:
        fp = repo_dir / rel
        if not is_in_scope(rel) or not fp.is_file():
            continue
        checked += 1
        eff = count_effective_lines_text(fp.read_text(encoding="utf-8", errors="replace"), rel)
        if st.startswith("R") and old is not None:
            if rel in baseline:
                limit = baseline[rel]
            elif old in baseline:
                limit = baseline[old]
            else:
                old_eff = count_at_ref(repo_dir, args.base, old)
                limit = max(args.max_lines, old_eff) if old_eff is not None else args.max_lines
        elif st.startswith(("M", "C")):
            limit = baseline.get(rel, args.max_lines)
        else:
            limit = args.max_lines
        if eff > limit:
            violations.append(f"{rel}: {eff} effective lines > limit {limit} (status={st})")
    if violations:
        for v in violations:
            print(f"RATCHET_FAIL: {v}", file=sys.stderr)
        return 2
    print(f"RATCHET_OK: checked {checked} in-scope files against base {args.base}")
    return 0

def main(argv: list[str] | None = None) -> int:
    p = argparse.ArgumentParser(description="Max effective lines ratchet checker")
    g = p.add_mutually_exclusive_group(required=True)
    g.add_argument("--check", action="store_true")
    g.add_argument("--generate", action="store_true")
    p.add_argument("--base", default="HEAD")
    p.add_argument("--repo", default=".")
    p.add_argument("--baseline")
    p.add_argument("--output", default="config/max-lines-baseline.json")
    p.add_argument("--max-lines", type=int, default=DEFAULT_MAX_LINES)
    args = p.parse_args(argv)
    return cmd_generate(args) if args.generate else cmd_check(args)

if __name__ == "__main__":
    sys.exit(main())
