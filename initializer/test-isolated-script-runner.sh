#!/usr/bin/env bash
# C741 根治：Shell 测试执行 install.sh / uninstall.sh / start.sh 的统一隔离辅助函数。
#
# 用法：
#   source "$REPO_ROOT/initializer/test-isolated-script-runner.sh"
#   HOME="$TMP/home" CODINGHUB_PREFIX="$TMP/home/.local" run_isolated_script "$TMP/bundle/install.sh" --no-apt ...
#
# 强制约束：
#   1. HOME、CODINGHUB_PREFIX（或 --prefix）、XDG_RUNTIME_DIR 必须都在 /tmp 或 /var/tmp 内，
#      且绝不等于或位于真实家目录（passwd / 初始 HOME）内；违规立即报错退出 99、绝不执行。
#   2. 默认设置 CODINGHUB_SKIP_SYSTEMD=1（除非显式传入 CODINGHUB_SKIP_SYSTEMD=0）。

_CODINGHUB_REAL_HOME="$(getent passwd "$(id -un)" 2>/dev/null | awk -F: '{print $6}' || true)"
if [[ -z "$_CODINGHUB_REAL_HOME" ]]; then
  _CODINGHUB_REAL_HOME="${HOME:-}"
fi
_CODINGHUB_REAL_HOME="$(readlink -f "$_CODINGHUB_REAL_HOME" 2>/dev/null || printf '%s' "$_CODINGHUB_REAL_HOME")"

_assert_isolated_tmp_dir() {
  local label="$1"
  local val="$2"
  if [[ -z "$val" || "$val" != /* ]]; then
    echo "[test-isolated-script-runner.sh] 拒绝执行：$label 必须为绝对路径临时目录（实际：$val）" >&2
    return 99
  fi
  local norm
  norm="$(readlink -m "$val" 2>/dev/null || printf '%s' "$val")"
  if [[ -n "$_CODINGHUB_REAL_HOME" && ( "$norm" == "$_CODINGHUB_REAL_HOME" || "$norm" == "$_CODINGHUB_REAL_HOME"/* || "$_CODINGHUB_REAL_HOME" == "$norm"/* ) ]]; then
    echo "[test-isolated-script-runner.sh] 拒绝执行：$label ($norm) 与真实家目录 $_CODINGHUB_REAL_HOME 重叠" >&2
    return 99
  fi
  if [[ "$norm" != /tmp/* && "$norm" != /var/tmp/* ]]; then
    echo "[test-isolated-script-runner.sh] 拒绝执行：$label ($norm) 不在 /tmp 或 /var/tmp 内" >&2
    return 99
  fi
}

run_isolated_script() {
  local script="$1"
  shift
  local base
  base="$(basename "$script")"
  case "$base" in
    install.sh|uninstall.sh|start.sh) ;;
    *)
      echo "[test-isolated-script-runner.sh] 仅支持 install.sh / uninstall.sh / start.sh，收到：$script" >&2
      return 99
      ;;
  esac

  _assert_isolated_tmp_dir "HOME" "${HOME:-}" || return 99
  mkdir -p "$HOME"

  local prefix="${CODINGHUB_PREFIX:-$HOME/.local}"
  local has_prefix_arg=0
  local a
  for a in "$@"; do
    if [[ "$a" == --prefix=* ]]; then
      prefix="${a#--prefix=}"
      has_prefix_arg=1
    fi
  done
  _assert_isolated_tmp_dir "prefix" "$prefix" || return 99

  local xdg="${XDG_RUNTIME_DIR:-$HOME/.xdg-runtime}"
  if [[ "$xdg" == /run/user* ]]; then
    xdg="$HOME/.xdg-runtime"
  fi
  _assert_isolated_tmp_dir "XDG_RUNTIME_DIR" "$xdg" || return 99
  mkdir -p "$xdg"
  chmod 700 "$xdg" 2>/dev/null || true

  local skip_systemd="${CODINGHUB_SKIP_SYSTEMD:-1}"
  local extra_args=()
  if [[ ( "$base" == "install.sh" || "$base" == "uninstall.sh" ) && "$has_prefix_arg" -eq 0 ]]; then
    extra_args+=("--prefix=$prefix")
  fi

  HOME="$HOME" \
  CODINGHUB_PREFIX="$prefix" \
  XDG_RUNTIME_DIR="$xdg" \
  CODINGHUB_SKIP_SYSTEMD="$skip_systemd" \
  bash "$script" "${extra_args[@]}" "$@"
}
