#!/usr/bin/env bash
# Read-only check for leftover isolated test directories and processes (Erratum 5: no --clean).
set -euo pipefail

PROJECT_ROOT="${PROJECT_ROOT:-}"
while [ $# -gt 0 ]; do
  case "$1" in
    --check) shift ;;
    --project-root)
      [ $# -ge 2 ] || { echo "usage: $0 [--check] [--project-root DIR]" >&2; exit 2; }
      PROJECT_ROOT="$2"; shift 2 ;;
    *)
      echo "usage: $0 [--check] [--project-root DIR] (read-only; --clean is not supported)" >&2
      exit 2 ;;
  esac
done

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
if [ -z "$PROJECT_ROOT" ]; then
  d="$SCRIPT_DIR"
  while [ "$d" != "/" ] && [ ! -f "$d/ledger/roster.md" ]; do d="$(dirname "$d")"; done
  if [ -f "$d/ledger/roster.md" ]; then PROJECT_ROOT="$d"; else PROJECT_ROOT="$PWD"; fi
fi
PROJECT_ROOT="$(cd "$PROJECT_ROOT" 2>/dev/null && pwd || printf '%s' "$PROJECT_ROOT")"

dirs=()
if [ -d "$HOME/tmp/codinghub-test" ]; then
  while IFS= read -r entry; do dirs+=("$entry"); done < <(find "$HOME/tmp/codinghub-test" -mindepth 1 -maxdepth 1 2>/dev/null | LC_ALL=C sort)
fi
if [ -d "$PROJECT_ROOT/tmp" ]; then
  for entry in "$PROJECT_ROOT/tmp"/*; do
    [ -d "$entry" ] || continue
    case "${entry##*/}" in iso-*) dirs+=("$entry"); continue ;; esac
    [ -f "$entry/logs/before.sha256" ] && [ -d "$entry/home" ] && dirs+=("$entry")
  done
fi

skip=" $$ "; p="$PPID"
while [ -n "$p" ] && [ "$p" -gt 1 ] 2>/dev/null; do
  skip+="$p "
  p="$(awk '/^PPid:/{print $2}' "/proc/$p/status" 2>/dev/null || true)"
done

procs=()
patterns=("/tmp/ch-iso-" "/tmp/chtest-" "$HOME/tmp/codinghub-test/" "$PROJECT_ROOT/tmp/iso-")
for d in /proc/[0-9]*; do
  p="${d##*/}"
  case "$skip" in *" $p "*) continue ;; esac
  [ -O "$d" ] || continue
  hit=0; sock=""
  if [ -r "$d/environ" ]; then
    while IFS= read -r -d '' kv; do
      case "$kv" in
        HC_SOCKET=*|HERDR_CORE_SOCKET=*|CODINGHUB_CORE_SOCK=*) sock="$kv" ;;
      esac
      for pat in "${patterns[@]}"; do
        case "$kv" in *"$pat"*) hit=1 ;; esac
      done
    done < "$d/environ" 2>/dev/null || true
  fi
  cmd=""
  if [ -r "$d/cmdline" ]; then
    cmd="$(tr '\0' ' ' < "$d/cmdline" 2>/dev/null || true)"
    for pat in "${patterns[@]}"; do
      case "$cmd" in *"$pat"*) hit=1 ;; esac
    done
  fi
  if [ "$hit" = "1" ]; then
    procs+=("PID=$p CMD=${cmd% } SOCK=${sock:-none}")
  fi
done

if [ "${#dirs[@]}" -eq 0 ] && [ "${#procs[@]}" -eq 0 ]; then
  echo "RESIDUE_CHECK_OK: dirs=0 procs=0"
  exit 0
fi
for entry in "${dirs[@]}"; do echo "RESIDUE_DIR: $entry"; done
for entry in "${procs[@]}"; do echo "RESIDUE_PROC: $entry"; done
echo "RESIDUE_CHECK_FAILED: dirs=${#dirs[@]} procs=${#procs[@]}"
exit 1
