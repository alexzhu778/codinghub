#!/usr/bin/env python3
"""Scan source or dist bundles for user-visible Ovis / ovis.sh / ovis-sh leaks."""

from __future__ import annotations

import argparse
from pathlib import Path
import re
import sys

REPO_ROOT = Path(__file__).resolve().parent.parent
EXEMPT_REL_PATHS = frozenset({"web/src/codinghub/brand/rename.ts"})

# Legal internal technical identifiers masked before scanning.
# Note: user-facing ovis.sh/privacy, ovis.sh/install.sh, github.com/ovis-sh/ovis,
# and CLI commands (ovis login / ovis pair / ovis status / etc.) are NEVER masked.
MASK_PATTERNS: tuple[re.Pattern[str], ...] = (
    # Deep-link scheme & app bundle ID
    re.compile(r"ovis://[^\s\"'`<>]+", re.IGNORECASE),
    re.compile(r"\bsh\.ovis\.app\b", re.IGNORECASE),
    # Relay & account service protocol endpoints (internal constants, never rendered as links)
    re.compile(r"https://(?:app|app-ap|account)\.ovis\.sh\b", re.IGNORECASE),
    re.compile(r"wss://relay[a-z0-9-]*\.ovis\.sh\b", re.IGNORECASE),
    re.compile(r"https://(?:relay\.)?ovis\.invalid\b", re.IGNORECASE),
    # LocalStorage / dataset / CSS / DOM / telemetry / workspace internal identifiers
    re.compile(r"""(["'`])ovis:\1""", re.IGNORECASE),
    re.compile(r"\bovis:[a-z0-9:._-]+\b", re.IGNORECASE),
    re.compile(r"\bovis-(?!sh\b)[a-z0-9:._-]+\b", re.IGNORECASE),
    re.compile(r"\bovis\.(?!sh\b)[a-zA-Z0-9_]+\b"),
    re.compile(r"\bOVIS_[A-Z0-9_]+\b"),
    re.compile(r"\[\\\\/\]\\\.ovis\[\\\\/\]"),
    # Bundled font & internal bridge/class symbols
    re.compile(r"\bOvisHangulMono[\w.-]*"),
    re.compile(r"\bOvis Hangul Mono\b"),
    re.compile(r"\bOvis(?:Auth|Direct|Push|Clipboard|Layout|Save|Ssh|Mac|Mark|Proxy)\b"),
    re.compile(r"\bwindow\.ovis\w+"),
    re.compile(r"\b__ovis\w+"),
    # Internal enum / attribute / JSX prop / branch / TS union literals (source & minified dist)
    re.compile(r"""(?:\bkind|\bprovider|"data-address-kind"|"data-provider"|\bdata-address-kind|\bdata-provider)\s*[:=]\s*(["'`])ovis\1"""),
    re.compile(r"""(?:===|!==|\|)\s*(["'`])ovis\1"""),
    re.compile(r"""\bcase\s*(["'`])not-ovis\1"""),
    re.compile(r"""(?:,\s*|\b[A-Za-z_$][A-Za-z0-9_$]{0,3}\s*=\s*)(["'`])ovis\1(?=\s*[,;}\)])"""),
    re.compile(r"""(?:\bt|\bupdating)\.ovis\b"""),
    # JSON schema property key "ovis"
    re.compile(r'"ovis"\s*:\s*\{'),
    re.compile(r',"ovis"\]'),
    # Bundled brand/rename.ts regex literals in dist
    re.compile(r"/`\[\^`\]\*ovis\[\^`\]\*`/gi"),
    re.compile(r"/\\b\(\?:\[\\w-\]\+\\\.\)\*ovis\\\.\(\?:sh\|com\|io\|dev\|org\)\\b/gi"),
    re.compile(r'''/\\b\(\?:\[\\w-\]\+\\\.\)\*ovis\\\.\(\?:sh\|com\|io\|dev\|org\)\\b\[\^\\s"'<>\]\*/gi'''),
    re.compile(r"/\\b\[\\w\.-\]\*\[-_\]ovis\\b/gi"),
    re.compile(r"/\(\?:~\|\\/\|\\\.\)\[\^\\s\"'<>\]\*ovis\[\^\\s\"'<>\]\*/gi"),
    re.compile(r"/\\bovis\\\.\("),
    # Developer console logs & minified warned() helper (never matches t()/tt() UI strings)
    re.compile(r"""\bconsole\.(?:warn|error)\(\s*(["'`])Ovis:\s"""),
    re.compile(
        r"""(?<![A-Za-z0-9_$.])(?:warned|(?!tt\b)[A-Za-z_$][A-Za-z0-9_$]+)\(\s*(["'`])Ovis:\s+(?:this |the |a |an |what |whether |could |every |kept |local |pairing )"""
    ),
    # Upstream backend error-string matchers (input comparison only, UI renders CodingHub copy)
    re.compile(r"Choose this PC's Ovis server or a running herdr session\."),
    re.compile(r"Ovis runs here as (?:an installed release|the herdr plugin's compiled server)"),
    re.compile(r"This PC runs its own Ovis"),
    # Internal MCP/agent schema docstrings bundled from web/shared/
    re.compile(r"Ovis supports wait \(also the"),
    re.compile(r"Ovis also takes free text"),
    re.compile(r"Ovis's hook holds only shell"),
)

# Case-insensitive standalone "ovis" (using ASCII boundaries so CJK/Hangul suffixes like Ovis가/Ovisの still match)
# plus explicit domain/org/localized brand strings.
LEAK_PATTERN = re.compile(
    r"(?<![A-Za-z0-9_])ovis(?![A-Za-z0-9_])|ovis\.sh|ovis-sh|正在连接\s*Ovis|Ovis\s*内核|重启\s*Ovis|\[Ovis\]",
    re.IGNORECASE,
)

TEST_FILE_RE = re.compile(r"(?:\.(?:test|spec|fixture)\.[cm]?[jt]sx?$|(?:^|/)__tests__/)")
JS_SUFFIXES = frozenset({".ts", ".tsx", ".js", ".jsx", ".mjs", ".cjs"})
SOURCE_SUFFIXES = JS_SUFFIXES | frozenset({".css", ".html"})
DIST_SUFFIXES = frozenset({".html", ".js", ".css"})


def _blank_preserving_newlines(s: str) -> str:
    return "".join("\n" if ch == "\n" else " " for ch in s)


def strip_js_comments(text: str) -> str:
    """Strip //, /* */, and {/* */} comments while preserving line/column positions and string literals."""
    out: list[str] = []
    i = 0
    n = len(text)
    while i < n:
        ch = text[i]
        if ch in ('"', "'"):
            quote = ch
            out.append(ch)
            i += 1
            while i < n:
                c = text[i]
                if c == "\n":
                    out.append(c)
                    i += 1
                    break
                out.append(c)
                if c == "\\" and i + 1 < n:
                    out.append(text[i + 1])
                    i += 2
                    continue
                i += 1
                if c == quote:
                    break
            continue
        if ch == "`":
            out.append(ch)
            i += 1
            while i < n:
                c = text[i]
                out.append(c)
                if c == "\\" and i + 1 < n:
                    out.append(text[i + 1])
                    i += 2
                    continue
                i += 1
                if c == "`":
                    break
            continue
        if text[i : i + 3] == "{/*":
            end = text.find("*/}", i + 3)
            if end == -1:
                out.append(_blank_preserving_newlines(text[i:]))
                break
            out.append(_blank_preserving_newlines(text[i : end + 3]))
            i = end + 3
            continue
        if text[i : i + 2] == "/*":
            end = text.find("*/", i + 2)
            if end == -1:
                out.append(_blank_preserving_newlines(text[i:]))
                break
            out.append(_blank_preserving_newlines(text[i : end + 2]))
            i = end + 2
            continue
        if text[i : i + 2] == "//":
            end = text.find("\n", i + 2)
            if end == -1:
                out.append(" " * (n - i))
                break
            out.append(" " * (end - i))
            i = end
            continue
        out.append(ch)
        i += 1
    return "".join(out)


def strip_comments(rel_path: str, text: str) -> str:
    suffix = Path(rel_path).suffix.lower()
    if suffix in JS_SUFFIXES:
        return strip_js_comments(text)
    if suffix == ".css":
        return re.sub(r"/\*.*?\*/", lambda m: _blank_preserving_newlines(m.group(0)), text, flags=re.S)
    if suffix == ".html":
        return re.sub(r"<!--.*?-->", lambda m: _blank_preserving_newlines(m.group(0)), text, flags=re.S)
    return text


def mask_allowed(text: str) -> str:
    """Replace allowed internal identifiers with spaces of equal length to preserve columns."""
    masked = text
    for pattern in MASK_PATTERNS:
        masked = pattern.sub(lambda m: " " * len(m.group(0)), masked)
    return masked


def scan_text(rel_path: str, text: str, *, skip_comments: bool = False) -> list[tuple[str, int, int, str]]:
    if rel_path.replace("\\", "/") in EXEMPT_REL_PATHS:
        return []
    raw_lines = text.splitlines()
    scan_src = strip_comments(rel_path, text) if skip_comments else text
    scan_lines = scan_src.splitlines()
    hits: list[tuple[str, int, int, str]] = []
    for lineno, (raw_line, line) in enumerate(zip(raw_lines, scan_lines), start=1):
        masked = mask_allowed(line)
        for match in LEAK_PATTERN.finditer(masked):
            col = match.start() + 1
            start = max(0, match.start() - 24)
            end = min(len(raw_line), match.end() + 24)
            snippet = raw_line[start:end].strip()
            hits.append((rel_path, lineno, col, snippet))
    return hits


def iter_source_files(root: Path) -> list[Path]:
    files: list[Path] = []
    for fixed in ("web/index.html", "web/public/sw.js", "web/shared/agent-catalog.ts"):
        p = root / fixed
        if p.is_file():
            files.append(p)
    src_dir = root / "web" / "src"
    if src_dir.is_dir():
        for p in sorted(src_dir.rglob("*")):
            if not p.is_file() or p.suffix not in SOURCE_SUFFIXES:
                continue
            rel = p.relative_to(root).as_posix()
            if TEST_FILE_RE.search(rel):
                continue
            files.append(p)
    return files


def iter_dist_files(root: Path) -> list[Path]:
    dist_dir = root / "web" / "dist"
    if not dist_dir.is_dir():
        return []
    return [
        p for p in sorted(dist_dir.rglob("*"))
        if p.is_file() and p.suffix in DIST_SUFFIXES
    ]


def scan_files(root: Path, files: list[Path], *, skip_comments: bool = False) -> list[tuple[str, int, int, str]]:
    hits: list[tuple[str, int, int, str]] = []
    for path in files:
        rel = path.relative_to(root).as_posix()
        try:
            text = path.read_text(encoding="utf-8", errors="ignore")
        except OSError as exc:
            print(f"[error] cannot read {rel}: {exc}", file=sys.stderr)
            continue
        hits.extend(scan_text(rel, text, skip_comments=skip_comments))
    return hits


def run_self_test() -> int:
    allowed_cases = [
        ("web/src/a.ts", 'localStorage.getItem("ovis:settings"); let a = "ovis:" + k;', True),
        ("web/src/a.ts", 'className="ovis-mark" id="ovis-relay-resources-v1"', True),
        ("web/src/a.ts", 'fontFamily: "OvisHangulMono-Regular, Ovis Hangul Mono"', True),
        ("web/src/a.ts", "OvisAuth OvisDirect OvisPush OvisClipboard OvisLayout OvisSave OvisSsh OvisMac OvisMark OvisProxy", True),
        ("web/src/a.ts", "window.ovisAccount && window.__ovisState && OVIS_TELEMETRY", True),
        ("web/src/a.ts", 'const url = "ovis://open/pane"; const host = "sh.ovis.app";', True),
        ("web/src/a.ts", 'const r = `wss://relay-ap.ovis.sh`; const a = `https://app-ap.ovis.sh`; const acc = `https://account.ovis.sh`;', False),
        ("web/src/a.ts", 'new URL(t, `https://ovis.invalid`); new URL(t, `https://relay.ovis.invalid`);', False),
        ("web/dist/a.js", 'Oe,{kind:`ovis`,provider:`ovis`,"data-address-kind":`ovis`,"data-provider":`ovis`}', False),
        ("web/dist/a.js", 'case`not-ovis`:e===`ovis`?1:0;var N_=`ovis`;se(p,`ovis`,r);t.ovis&&o.updating.ovis;', False),
        ("web/dist/a.js", 'console.warn(`Ovis: the sign-in did not finish`);R5(`Ovis: this PC was not added`);console.error(`Ovis: uncaught error`);', False),
        ("web/dist/a.js", 'var rie=[/\\b(?:[\\w-]+\\.)*ovis\\.(?:sh|com|io|dev|org)\\b[^\\s"\'<>]*/gi];', False),
        ("web/dist/a.js", '{"ovis":{"type":"string"},"x":["blocking","ovis"]}', False),
        ("web/src/codinghub/brand/rename.ts", 'const s = "Ovis ovis.sh ovis-sh";', True),
        ("web/src/a.tsx", "// Ovis comment\n/* Ovis block */\n{/* Ovis jsx */}", True),
    ]
    blocked_cases = [
        ("web/src/a.ts", 't("Connecting to Ovis…")', True),
        ("web/src/a.ts", 't("Ovis: connection failed")', True),
        ("web/src/a.ts", 'const site = "https://ovis.sh/docs";', True),
        ("web/src/a.ts", 'const privacy = "https://ovis.sh/privacy/";', True),
        ("web/src/a.ts", 'const dl = "https://ovis.sh/";', True),
        ("web/src/a.ts", 'const help = "https://github.com/ovis-sh/ovis/blob/main/CHANGELOG.md";', True),
        ("web/src/a.ts", 'const pkg = "ovis-sh";', True),
        ("web/src/a.ts", 'const cli = "Use ovis in a terminal: ovis login, ovis pair --approve";', True),
        ("web/src/a.ts", 'const desc = "as Ovis\'s own installer may have put there";', True),
        ("web/src/a.ts", 'writeOutput("[Ovis] error");', True),
        ("web/src/a.ts", 'const msg = "正在连接 Ovis";', True),
        ("web/src/a.ts", 'const msg = "Ovis 内核版本 0.5";', True),
        ("web/src/a.ts", 'const msg = "请重启 Ovis";', True),
        ("web/src/a.ts", 'const ko = "그 PC의 Ovis를 업데이트하세요";', True),
        ("web/src/a.ts", 'const ja = "そのPCのOvisを更新してください";', True),
        ("web/dist/a.js", 'const btn = `Sign in to Ovis`;', False),
        ("web/dist/a.js", 'const site = `https://ovis.sh/`;', False),
    ]
    failures: list[str] = []
    for rel, line, skip_c in allowed_cases:
        found = scan_text(rel, line, skip_comments=skip_c)
        if found:
            failures.append(f"FALSE POSITIVE for {rel}: {line!r} -> {found}")
    for rel, line, skip_c in blocked_cases:
        found = scan_text(rel, line, skip_comments=skip_c)
        if not found:
            failures.append(f"FALSE NEGATIVE for {rel}: {line!r}")
    if failures:
        for f in failures:
            print(f, file=sys.stderr)
        return 1
    print(f"self-test OK ({len(allowed_cases)} allowed, {len(blocked_cases)} blocked)")
    return 0


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description="Check for visible Ovis brand leaks.")
    parser.add_argument("--self-test", action="store_true", help="Run built-in positive/negative tests.")
    parser.add_argument("--source", action="store_true", help="Scan web/index.html, web/public/sw.js, web/shared/agent-catalog.ts, web/src/** (non-test).")
    parser.add_argument("--dist", action="store_true", help="Scan web/dist/**/*.{html,js,css}.")
    parser.add_argument("--root", type=Path, default=REPO_ROOT, help="Repository root path.")
    args = parser.parse_args(argv)

    if not (args.self_test or args.source or args.dist):
        parser.error("specify at least one of --self-test, --source, --dist")

    exit_code = 0
    if args.self_test and run_self_test() != 0:
        exit_code = 1

    hits: list[tuple[str, int, int, str]] = []
    if args.source:
        hits.extend(scan_files(args.root, iter_source_files(args.root), skip_comments=True))
    if args.dist:
        hits.extend(scan_files(args.root, iter_dist_files(args.root), skip_comments=False))

    if args.source or args.dist:
        for rel, lineno, col, snippet in hits:
            print(f"{rel}:{lineno}:{col}: {snippet}")
        if hits:
            print(f"found {len(hits)} visible Ovis leak(s)", file=sys.stderr)
            exit_code = 1
    return exit_code


if __name__ == "__main__":
    raise SystemExit(main())
