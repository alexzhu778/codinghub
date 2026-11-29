import type { ProfileSummary } from '../types/api';
import { useT } from '../i18n';
import { resolveApiVendorInfo } from '../utils/profileOrdering';
import type { ApiVendorId } from '../utils/profileOrdering';

interface VendorGlyphProps {
  vendor: ApiVendorId;
  size?: number;
  className?: string;
}

/**
 * I-073（052）：6 家第三方 API 厂商品牌图标（纯内联 SVG，零外链零位图零 <text>）。
 * 主色一律 currentColor——随厂商标识条 accent 文字色自适应亮/暗主题：
 * 智谱 GLM = 圆角方框 Z 字 · Kimi = 新月+星点 · DeepSeek = 粗体 D 字 ·
 * OpenCode Go = 终端提示符 >_ · 火山引擎 = 火焰 · 自定义 API = 钥匙。
 */
export function VendorBrandGlyph({
  vendor,
  size = 15,
  className = '',
}: VendorGlyphProps) {
  const svgProps = {
    width: size,
    height: size,
    viewBox: '0 0 24 24',
    className: `shrink-0 ${className}`.trim(),
    'aria-hidden': true,
  } as const;
  switch (vendor) {
    case 'zhipu':
      return (
        <svg {...svgProps} fill="none">
          <rect
            x="3.25"
            y="3.25"
            width="17.5"
            height="17.5"
            rx="4.5"
            stroke="currentColor"
            strokeWidth="1.7"
          />
          <path
            d="M7.8 8.2h8.4l-8.4 7.6h8.4"
            stroke="currentColor"
            strokeWidth="2.1"
            strokeLinecap="round"
            strokeLinejoin="round"
          />
        </svg>
      );
    case 'kimi':
      return (
        <svg {...svgProps} fill="currentColor">
          <path d="M21 12.79A9 9 0 1 1 11.21 3 7 7 0 0 0 21 12.79Z" />
          <circle cx="18.4" cy="5.2" r="1.4" />
        </svg>
      );
    case 'deepseek':
      return (
        <svg {...svgProps} fill="currentColor">
          <path
            fillRule="evenodd"
            clipRule="evenodd"
            d="M6.5 4.5h4.6a7.5 7.5 0 0 1 0 15H6.5v-15Zm3 3v9h1.6a4.5 4.5 0 0 0 0-9H9.5Z"
          />
        </svg>
      );
    case 'opencode':
      return (
        <svg {...svgProps} fill="none">
          <path
            d="M5 6.6 10.4 12 5 17.4"
            stroke="currentColor"
            strokeWidth="2.3"
            strokeLinecap="round"
            strokeLinejoin="round"
          />
          <path
            d="M12.6 17.4H19"
            stroke="currentColor"
            strokeWidth="2.3"
            strokeLinecap="round"
          />
        </svg>
      );
    case 'volcengine':
      return (
        <svg {...svgProps} fill="currentColor">
          <path d="M8.5 14.5A2.5 2.5 0 0 0 11 12c0-1.38-.5-2-1-3-1.072-2.143-.224-4.054 2-6 .5 2.5 2 4.9 4 6.5 2 1.6 3 3.5 3 5.5a7 7 0 1 1-14 0c0-1.153.433-2.294 1-3a2.5 2.5 0 0 0 2.5 2.5z" />
        </svg>
      );
    case 'custom':
      return (
        <svg {...svgProps} fill="none">
          <circle cx="8.2" cy="12" r="3.7" stroke="currentColor" strokeWidth="2" />
          <path
            d="M11.9 12H20m-3.2 0v3.1"
            stroke="currentColor"
            strokeWidth="2"
            strokeLinecap="round"
          />
        </svg>
      );
  }
}

export interface ApiVendorBannerProps {
  profile: ProfileSummary;
  /** 紧凑形态：仪表盘 4 列 API 卡片网格（短名 + 小图标）；默认完整形态（全名） */
  compact?: boolean;
}

/**
 * I-073（052）：第三方 API 卡片最顶层厂商标识条——左侧品牌图标 + 醒目厂商名 +
 * 柔和品牌色底/边框（accentClass，VendorBrandGlyph 随文字色亮暗自适应）。
 * 识别与 vendorSortRank 同源（resolveApiVendorInfo → detectApiVendor）；
 * 仅 api_key 卡由页面守卫渲染，OAuth/快照卡不出现。
 */
export function ApiVendorBanner({
  profile,
  compact = false,
}: ApiVendorBannerProps) {
  const t = useT();
  const info = resolveApiVendorInfo(profile);
  return (
    <div
      className={`inline-flex max-w-full items-center rounded-lg border font-semibold ${info.accentClass} ${
        compact ? 'gap-1.5 px-2 py-0.5 text-[11px]' : 'mb-2 gap-2 px-2.5 py-1 text-xs'
      }`}
    >
      <VendorBrandGlyph vendor={info.id} size={compact ? 13 : 15} />
      {/* 069/S2：厂商名（来自 vendorRegistry 中文 label）在渲染点翻译，注册表文件零改动 */}
      <span className="truncate">{t(compact ? info.shortLabel : info.label)}</span>
      {compact ? null : (
        <span className="whitespace-nowrap text-[10px] font-normal opacity-70">
          {t('第三方 API')}
        </span>
      )}
    </div>
  );
}
