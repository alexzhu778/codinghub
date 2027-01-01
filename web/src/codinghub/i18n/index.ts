import type { Language } from "../../lib/i18n/language.ts";
import { en } from "./en.ts";
import { EXTRA211_EN, EXTRA211_ZH } from "./extra211.ts";
import { zh } from "./zh.ts";

const S230_EN: Record<string, string> = {
  "mcp.title": "MCP",
  "mcp.description": "Configure MCP tools available to agents. Frontend placeholder only.",
  "mcp.empty": "No MCP tools available yet",
  "agents.codexDragLabel": "Codex drag select & scroll",
  "agents.codexDragDesc": "When on, Codex handles selection and copying itself; turn it off if copying fails, or hold Shift while dragging. Falls back to web selection automatically when the browser cannot write to the clipboard.",
  "runtime.checking": "Checking…",
  "runtime.running": "Running",
  "runtime.notRunning": "Not running",
  "runtime.notRunningOrError": "Not running / error",
  "runtime.unavailable": "Unavailable",
  "runtime.connected": "connected",
  "runtime.disconnected": "disconnected",
  "runtime.terminals": "Terminals: {count}",
  "runtime.session": "session {session}",
  "runtime.missingCore": "Missing codinghubCore in response",
  "runtime.chDesc": "Live status of CodingHub core (/_portal/api/runtime-status).",
  "runtime.herdrDesc": "Live status of herdr-core (/api/health).",
  "about.version": "CodingHub {version}",
};

const S230_ZH: Record<string, string> = {
  "mcp.title": "MCP",
  "mcp.description": "配置可供 Agent 调用的 MCP 工具，当前仅预留前端位置。",
  "mcp.empty": "还没有可用的 MCP 工具",
  "agents.codexDragLabel": "Codex 拖拽选择滚动",
  "agents.codexDragDesc": "打开后由 Codex 自己选、自己复制；复制不出来就关掉，或按住 Shift 拖。普通 HTTP 等浏览器无法写入剪贴板时会自动退回网页选择。",
  "runtime.checking": "检查中…",
  "runtime.running": "运行中",
  "runtime.notRunning": "未运行",
  "runtime.notRunningOrError": "未运行 / 异常",
  "runtime.unavailable": "查不到",
  "runtime.connected": "已连接",
  "runtime.disconnected": "未连接",
  "runtime.terminals": "终端数: {count}",
  "runtime.session": "会话 {session}",
  "runtime.missingCore": "状态响应缺少 codinghubCore",
  "runtime.chDesc": "CodingHub 核心服务实时状态（/_portal/api/runtime-status）。",
  "runtime.herdrDesc": "终端运行核心实时状态（/api/health）。",
  "about.version": "CodingHub 版本 {version}",
};

const S230_JA: Record<string, string> = {
  "mcp.title": "MCP",
  "mcp.description": "エージェントが利用できる MCP ツールを設定します（現在はフロントエンドのプレースホルダーです）。",
  "mcp.empty": "利用可能な MCP ツールはまだありません",
  "agents.codexDragLabel": "Codex ドラッグ選択とスクロール",
  "agents.codexDragDesc": "オンにすると Codex 自身が選択とコピーを行います。コピーできない場合はオフにするか、Shift を押しながらドラッグしてください。HTTP などクリップボードに書き込めない環境では自動的にウェブ選択に戻ります。",
  "runtime.checking": "確認中…",
  "runtime.running": "実行中",
  "runtime.notRunning": "停止中",
  "runtime.notRunningOrError": "停止中 / エラー",
  "runtime.unavailable": "取得不可",
  "runtime.connected": "接続済み",
  "runtime.disconnected": "未接続",
  "runtime.terminals": "ターミナル数: {count}",
  "runtime.session": "セッション {session}",
  "runtime.missingCore": "応答に codinghubCore がありません",
  "runtime.chDesc": "CodingHub コアのリアルタイム状態（/_portal/api/runtime-status）。",
  "runtime.herdrDesc": "herdr-core のリアルタイム状態（/api/health）。",
  "about.version": "CodingHub バージョン {version}",
};

const S230_KO: Record<string, string> = {
  "mcp.title": "MCP",
  "mcp.description": "에이전트가 사용할 MCP 도구를 설정합니다(현재는 프런트엔드 자리 표시자입니다).",
  "mcp.empty": "사용 가능한 MCP 도구가 아직 없습니다",
  "agents.codexDragLabel": "Codex 드래그 선택 및 스크롤",
  "agents.codexDragDesc": "켜면 Codex가 직접 선택하고 복사합니다. 복사가 안 되면 끄거나 Shift를 누른 채 드래그하세요. 일반 HTTP 등 클립보드에 쓸 수 없는 환경에서는 자동으로 웹 선택으로 전환됩니다.",
  "runtime.checking": "확인 중…",
  "runtime.running": "실행 중",
  "runtime.notRunning": "실행 중이 아님",
  "runtime.notRunningOrError": "실행 중이 아님 / 오류",
  "runtime.unavailable": "확인 불가",
  "runtime.connected": "연결됨",
  "runtime.disconnected": "연결 끊김",
  "runtime.terminals": "터미널 수: {count}",
  "runtime.session": "세션 {session}",
  "runtime.missingCore": "응답에 codinghubCore가 없습니다",
  "runtime.chDesc": "CodingHub 코어 실시간 상태(/_portal/api/runtime-status).",
  "runtime.herdrDesc": "herdr-core 실시간 상태(/api/health).",
  "about.version": "CodingHub 버전 {version}",
};

export const CODINGHUB_EN: Record<string, string> = { ...en, ...EXTRA211_EN, ...S230_EN };
export const CODINGHUB_ZH: Record<string, string> = { ...zh, ...EXTRA211_ZH, ...S230_ZH };
export const CODINGHUB_EN_KEYS = new Set(Object.keys(CODINGHUB_EN));

export function lookupCodingHubTranslation(language: Language, key: string): string | undefined {
  if (language === "zh") return CODINGHUB_ZH[key];
  if (language === "ja" && key in S230_JA) return S230_JA[key];
  if (language === "ko" && key in S230_KO) return S230_KO[key];
  return CODINGHUB_EN[key];
}
