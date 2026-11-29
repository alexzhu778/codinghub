/// <reference types="vite/client" />
import {
  createContext,
  useCallback,
  useContext,
  useEffect,
  useMemo,
  useRef,
  useState,
  type ReactNode,
} from 'react';

/**
 * 069/S2（T243）：Agent 面板轻量双语底座（零 npm 依赖）。
 *
 * - 零回归键设计（沿 Ovis `t("…")` 范式）：`t('原中文串', vars?)` 以原中文串为键，
 *   中文态原样返回（插值后），英文态查合并词典并替换 `{var}` 占位符；
 *   未命中的键原样透传——绝不出现裸键名或空白文本。
 * - 语言真源：`localStorage["codinghub:lang"]`（取值 `'zh' | 'en'`；未设时按
 *   `navigator.language` 判定 `zh* → 'zh'`、否则 `'en'`），与门户 `i18n.js` 共用同一键。
 * - 实时联动：同源 `storage` 事件 + 门户 `postMessage({ type: 'codinghub:lang', lang })`
 *   双通道监听；`setLang` 写回 localStorage 并向父窗口（iframe 内嵌时）回写同一消息，
 *   驱动 Ovis 原生语言与项目配置面板同步。
 * - 红线：全文件零定时器（零 setInterval 调用，前端零轮询契约）。
 */

export type Lang = 'zh' | 'en';

/** 三面板统一语言持久化键（069/AT1：portal.html / initializer / agent-panel 全站共用） */
export const LANG_STORAGE_KEY = 'codinghub:lang';

export type TranslateVars = Record<string, string | number>;
export type TranslateFn = (text: string, vars?: TranslateVars) => string;

type Dict = Record<string, string>;

// 069/S2：import.meta.glob 编译期静态聚合本目录全部命名空间词典——S2 落位 core.*.json，
// S3 落位 modals.*.json 后由 Vite 自动并入，零文件冲突、零手工登记。
const EN_DICT: Dict = {};
for (const dict of Object.values(
  import.meta.glob('./*.en-US.json', { eager: true, import: 'default' }) as Record<
    string,
    Dict
  >,
)) {
  Object.assign(EN_DICT, dict);
}
const ZH_DICT: Dict = {};
for (const dict of Object.values(
  import.meta.glob('./*.zh-CN.json', { eager: true, import: 'default' }) as Record<
    string,
    Dict
  >,
)) {
  Object.assign(ZH_DICT, dict);
}

function detectInitialLang(): Lang {
  try {
    const saved = localStorage.getItem(LANG_STORAGE_KEY);
    if (saved === 'zh' || saved === 'en') {
      return saved;
    }
  } catch {
    // ignore storage-unavailable environments
  }
  try {
    return (navigator.language || '').toLowerCase().startsWith('zh') ? 'zh' : 'en';
  } catch {
    return 'en';
  }
}

/** `{var}` 占位符插值：未知变量名原样保留，绝不吞字段 */
function interpolate(template: string, vars?: TranslateVars): string {
  if (!vars) return template;
  return template.replace(/\{([A-Za-z0-9_]+)\}/g, (match, key: string) =>
    Object.prototype.hasOwnProperty.call(vars, key) ? String(vars[key]) : match,
  );
}

/** 模块级当前语言（供非组件工具函数 translateText 使用；每次语言变更同步刷新） */
let currentLang: Lang = 'zh';

/**
 * 069/AT2：模块级只读文本翻译辅助（非组件工具函数 / 模块级格式化器用）。
 * 英文态查合并词典（仅处理字典命中的短语），未命中或中文态原样返回原中文串。
 */
export function translateText(text: string, vars?: TranslateVars): string {
  const template = currentLang === 'en' ? (EN_DICT[text] ?? text) : text;
  return interpolate(template, vars);
}

function isValidLang(value: unknown): value is Lang {
  return value === 'zh' || value === 'en';
}

export interface I18nContextValue {
  lang: Lang;
  setLang: (lang: Lang) => void;
  toggleLang: () => void;
  t: TranslateFn;
}

const I18nContext = createContext<I18nContextValue | null>(null);

export function I18nProvider({ children }: { children: ReactNode }) {
  const [lang, setLangState] = useState<Lang>(() => {
    const initial = detectInitialLang();
    currentLang = initial;
    return initial;
  });
  const langRef = useRef(lang);
  langRef.current = lang;

  // 069/AT2：跨面板实时同步——同源 storage 事件（多标签/iframe）+ 门户
  // postMessage({ type: 'codinghub:lang', lang }) 双通道；两路都严格校验取值域。
  useEffect(() => {
    const onStorage = (event: StorageEvent) => {
      if (event.key === LANG_STORAGE_KEY && isValidLang(event.newValue)) {
        currentLang = event.newValue;
        setLangState(event.newValue);
      }
    };
    const onMessage = (event: MessageEvent) => {
      if (event.origin !== window.location.origin) return;
      const data = event.data as { type?: unknown; lang?: unknown } | null;
      if (
        data &&
        typeof data === 'object' &&
        data.type === 'codinghub:lang' &&
        isValidLang(data.lang)
      ) {
        currentLang = data.lang;
        setLangState(data.lang);
      }
    };
    window.addEventListener('storage', onStorage);
    window.addEventListener('message', onMessage);
    return () => {
      window.removeEventListener('storage', onStorage);
      window.removeEventListener('message', onMessage);
    };
  }, []);

  const setLang = useCallback((next: Lang) => {
    currentLang = next;
    setLangState(next);
    try {
      localStorage.setItem(LANG_STORAGE_KEY, next);
    } catch {
      // ignore
    }
    // 069/AT1：嵌在门户 iframe 内时向上回写，驱动 Ovis 原生语言 / 项目配置面板同步
    try {
      if (window.parent && window.parent !== window) {
        window.parent.postMessage(
          { type: 'codinghub:lang', lang: next },
          window.location.origin,
        );
      }
    } catch {
      // ignore
    }
  }, []);

  const toggleLang = useCallback(() => {
    setLang(langRef.current === 'zh' ? 'en' : 'zh');
  }, [setLang]);

  // t 直接绑定模块级 translateText（恒定读取当前语言），身份恒定 ⇒ 任何 useCallback/
  // effect 闭包捕获的 t 永不陈旧；组件重渲染由 context value（lang 字段）驱动。
  const value = useMemo<I18nContextValue>(
    () => ({ lang, setLang, toggleLang, t: translateText }),
    [lang, setLang, toggleLang],
  );

  return <I18nContext.Provider value={value}>{children}</I18nContext.Provider>;
}

export function useI18n(): I18nContextValue {
  const ctx = useContext(I18nContext);
  if (!ctx) {
    throw new Error('useI18n must be used within I18nProvider');
  }
  return ctx;
}

/** 便捷取 t：`const t = useT()`（S2/S3 页面与组件统一入口） */
export function useT(): TranslateFn {
  return useI18n().t;
}
