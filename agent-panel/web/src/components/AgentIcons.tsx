import { useId } from 'react';
import { Terminal } from 'lucide-react';
import type { AgentKind } from '../types/api';

export interface AgentIconProps {
  size?: number;
  className?: string;
}

/**
 * Google Antigravity official arched-A app icon with multi-layer Google 4-color gradient.
 */
export function AntigravityIcon({ size = 18, className = '' }: AgentIconProps) {
  const uid = useId().replace(/:/g, '');
  const baseGradId = `agy-base-${uid}`;
  const crownGradId = `agy-crown-${uid}`;

  const pathD =
    'M4.4 20.6C3.5 21.1 2.7 20.3 3.2 19.3C5.3 15.2 6.8 9.2 8.7 5.2C10.1 2.3 13.9 2.3 15.3 5.2C17.2 9.2 18.7 15.2 20.8 19.3C21.3 20.3 20.5 21.1 19.6 20.6C17.4 19.3 15.9 16.5 14.7 14.4C13.4 12.1 10.6 12.1 9.3 14.4C8.1 16.5 6.6 19.3 4.4 20.6Z';

  return (
    <svg
      width={size}
      height={size}
      viewBox="0 0 24 24"
      fill="none"
      className={`shrink-0 ${className}`.trim()}
      xmlns="http://www.w3.org/2000/svg"
      aria-hidden="true"
    >
      <defs>
        <linearGradient
          id={baseGradId}
          x1="15%"
          y1="95%"
          x2="85%"
          y2="15%"
          gradientUnits="objectBoundingBox"
        >
          <stop offset="0%" stopColor="#2563EB" />
          <stop offset="52%" stopColor="#3B82F6" />
          <stop offset="100%" stopColor="#34A853" />
        </linearGradient>
        <radialGradient
          id={crownGradId}
          cx="46%"
          cy="18%"
          r="56%"
          fx="46%"
          fy="16%"
        >
          <stop offset="0%" stopColor="#EA4335" stopOpacity="0.98" />
          <stop offset="48%" stopColor="#FBBC05" stopOpacity="0.88" />
          <stop offset="100%" stopColor="#FBBC05" stopOpacity="0" />
        </radialGradient>
      </defs>
      <path d={pathD} fill={`url(#${baseGradId})`} />
      <path d={pathD} fill={`url(#${crownGradId})`} />
    </svg>
  );
}

/**
 * Anthropic Claude official starburst icon in terracotta (#D97757).
 */
export function ClaudeIcon({ size = 18, className = '' }: AgentIconProps) {
  return (
    <svg
      width={size}
      height={size}
      viewBox="0 0 1024 1024"
      fill="#D97757"
      className={`shrink-0 ${className}`.trim()}
      xmlns="http://www.w3.org/2000/svg"
      aria-hidden="true"
    >
      <path d="M202.112 678.656l200.64-112.64 3.392-9.792-3.392-5.44h-9.792l-33.6-2.048-114.624-3.072-99.456-4.224-96.384-5.12-24.192-5.12-22.72-29.952 2.304-14.976 20.48-13.696 29.12 2.56 64.576 4.416 96.832 6.72 70.208 4.096 104.064 10.88h16.576l2.304-6.72-5.696-4.16-4.352-4.096-100.224-67.968-108.48-71.744-56.768-41.344-30.72-20.928-15.488-19.584-6.72-42.88 27.84-30.72 37.504 2.56 9.536 2.56 37.952 29.184 81.088 62.784 105.856 77.952 15.488 12.928 6.208-4.352 0.768-3.136L395.264 360l-57.6-104.064-61.44-105.92-27.392-43.904-7.168-26.304c-2.56-10.88-4.48-19.904-4.48-30.976l31.808-43.136L286.592 0l42.304 5.696 17.856 15.488 26.304 60.16 42.624 94.72 66.112 128.896 19.392 38.208 10.24 35.392 3.904 10.88h6.72v-6.208l5.44-72.576 10.048-89.088 9.856-114.688 3.328-32.256 16-38.72 31.808-20.928 24.768 11.904 20.416 29.184-2.88 18.816-12.16 78.72-23.68 123.52-15.552 82.56h9.088l10.304-10.24 41.856-55.552 70.208-87.808 30.976-34.88 36.16-38.464 23.232-18.368h43.904l32.32 48.064-14.464 49.6-45.184 57.28-37.44 48.576-53.76 72.32-33.536 57.856 3.072 4.608 8-0.768 121.408-25.792 65.6-11.904 78.208-13.44 35.392 16.512 3.84 16.832-13.952 34.304-83.648 20.672-98.112 19.648-146.176 34.56-1.792 1.28 2.048 2.56 65.92 6.272 28.096 1.536h68.928l128.384 9.6 33.536 22.144 20.16 27.136-3.392 20.672-51.648 26.304-69.696-16.512-162.688-38.72-55.744-13.952h-7.744v4.672l46.464 45.44 85.184 76.928 106.688 99.2 5.376 24.512-13.632 19.328-14.464-2.048-93.76-70.464-36.16-31.808-81.856-68.928h-5.44v7.232l18.88 27.648 99.648 149.76 5.184 45.952-7.232 14.976-25.856 9.024-28.352-5.12L673.408 856l-60.16-92.16-48.576-82.624-5.952 3.392-28.672 308.544-13.44 15.744-30.976 11.904-25.792-19.648-13.696-31.744 13.696-62.72 16.512-81.92 13.44-65.024 12.16-80.832 7.232-26.88-0.512-1.792-5.952 0.768-60.928 83.648-92.736 125.248-73.344 78.528-17.536 6.976-30.464-15.808 2.816-28.16 17.024-24.96 101.504-129.152 61.184-80 39.552-46.272-0.256-6.72h-2.368L177.6 789.44l-48 6.144-20.736-19.328 2.56-31.744 9.856-10.368 81.088-55.744-0.256 0.256z" />
    </svg>
  );
}

/**
 * OpenAI / Codex official hexagonal knot icon in emerald (#10A37F).
 */
export function CodexIcon({ size = 18, className = '' }: AgentIconProps) {
  return (
    <svg
      width={size}
      height={size}
      viewBox="0 0 1024 1024"
      fill="#10A37F"
      className={`shrink-0 ${className}`.trim()}
      xmlns="http://www.w3.org/2000/svg"
      aria-hidden="true"
    >
      <path d="M431.207059 2.199998C335.414129 13.19899 257.420186 72.593947 219.024215 163.78688l-6.199996 14.797989-19.997985 5.799996C104.233299 210.582846 38.840347 279.776795 15.041364 372.369727c-6.999995 27.39698-8.999993 71.393948-4.199997 99.990927 7.399995 44.996967 26.597981 88.592935 53.795961 121.989911l9.198993 11.399991-5.199996 19.597986c-6.799995 26.597981-8.598994 74.593945-3.799997 103.190924 14.799989 87.392936 75.193945 163.58688 155.587886 196.383857 46.395966 18.998986 95.99193 24.797982 142.187895 16.798987l11.599992-1.999998 18.597986 17.598987c30.396978 28.596979 66.593951 48.395965 108.789921 59.994956 25.998981 6.999995 83.193939 8.999993 111.391918 3.599997 53.194961-9.799993 98.391928-33.797975 137.1889-72.794946 27.996979-28.196979 51.194963-64.393953 59.794956-93.591932 2.199998-6.999995 3.599997-8.599994 8.798993-9.799993 12.798991-2.598998 42.595969-13.39799 56.194959-20.196985 35.996974-17.998987 72.793947-49.195964 94.792931-80.593941 19.797985-28.197979 36.196973-65.993952 44.395967-102.990924 1.799999-7.799994 2.799998-24.997982 2.799998-48.995965 0-33.997975-0.6-38.796972-5.799996-58.995956-9.998993-38.795972-25.997981-71.993947-48.395964-100.190927l-10.198993-12.799991 4.399997-17.597987c26.79698-102.790925-16.798988-217.181841-105.391923-276.576797-30.996977-20.598985-58.194957-31.997977-95.59193-40.196971-22.397984-4.999996-70.993948-5.799996-91.991932-1.799998-12.399991 2.399998-12.99999 2.399998-15.799989-1.599999-4.598997-7.199995-34.795975-31.596977-52.794961-42.995969C548.196973 9.598993 486.603019-4.199997 431.207059 2.199998z m45.395967 67.793951c25.197982 2.399998 40.39697 6.399995 61.394955 16.198988 16.797988 7.799994 41.995969 23.397983 41.995969 25.997981 0 0.799999-45.595967 27.79798-101.390926 59.794956-55.995959 32.196976-104.591923 60.794955-108.19092 63.394954-14.799989 10.998992-14.399989 8.399994-14.59999 97.591928-0.2 43.995968-0.999999 110.389919-1.599998 147.387892l-1.199 67.393951-42.596968-24.397982-42.595969-24.397982 0.599999-134.988902c0.799999-154.386887 0.2-147.987892 19.597986-187.383862 29.797978-60.395956 86.792936-100.191927 151.987889-106.591922 8.199994-0.799999 15.398989-1.599999 15.998988-1.599999 0.6-0.2 9.798993 0.6 20.597985 1.599999z m268.977803 82.992939c73.393946 15.399989 132.189903 74.193946 147.387892 147.987892 3.599997 16.998988 4.599997 62.394954 1.599999 67.79495-1.199999 2.399998-22.797983-9.399993-108.590921-59.394957-105.391923-61.394955-107.191921-62.394954-117.989913-62.394954-10.799992 0-13.19999 1.399999-137.989899 73.593946l-126.989907 73.393946-0.599-49.395963c-0.2-27.19798 0.2-49.995963 1-50.795963 3.799997-3.599997 209.182847-121.189911 223.581836-127.989906 35.796974-16.797988 77.992943-21.397984 118.589913-12.798991z m-537.955606 362.369735c3.199998 4.599997 37.596972 25.398981 130.389904 78.993942 69.393949 39.796971 125.988908 72.993947 125.988908 73.593946 0 0.6-5.599996 4.199997-12.598991 8.199994-6.799995 3.799997-25.997981 14.797989-42.596968 24.397982l-30.196978 17.597987-107.790921-62.194954c-59.194957-34.196975-114.589916-67.393951-122.78991-73.793946-29.397978-22.597983-56.395959-63.793953-66.194952-101.190926-6.199995-24.197982-7.199995-60.794955-2.199998-84.992938 7.599994-36.996973 23.397983-66.994951 49.195964-93.792931 17.398987-17.997987 33.197976-29.396978 55.195959-40.195971l16.997988-8.199994 0.999999 127.589907 0.999999 127.589906 4.599997 6.398996zM750.379825 367.169731c56.394959 32.596976 108.389921 62.994954 115.589916 67.593951 43.396968 28.597979 73.593946 75.793944 81.99294 127.989906 3.599997 21.597984 1.599999 61.994955-3.999997 80.992941-8.998993 31.397977-24.996982 58.995957-47.594966 82.593939-17.598987 18.397987-48.195965 38.995971-65.794951 44.395967l-4.599997 1.399999v-124.189909c0-138.188899 0.4-133.389902-13.59899-143.387895-4.399997-2.999998-62.393954-37.196973-128.988906-75.593944-66.594951-38.596972-121.189911-70.393948-121.189911-70.993948-0.2-0.799999 83.592939-49.795964 85.192938-49.995964 0.4 0 46.595966 26.597981 102.991924 59.194957z m-181.385867 50.195963l54.99596 31.596977v127.989906l-55.19596 31.596977-55.194959 31.797977-39.196971-22.598983c-21.797984-12.398991-46.795966-26.99698-55.994959-32.196977l-16.398988-9.799993 0.399999-63.393953 0.6-63.394954 53.99496-31.396977c29.797978-17.198987 54.79596-31.397977 55.59596-31.397977 0.799999-0.2 26.197981 13.99999 56.394958 31.197977z m147.587892 85.592938l41.39697 23.797982v127.389907c0 139.787898-0.4 146.187893-11.999991 178.384869-11.597992 31.796977-36.595973 65.394952-64.593953 86.592937-6.799995 5.199996-21.397984 13.79899-32.396976 18.997986-51.995962 24.997982-109.59092 25.597981-162.586881 1.799999-12.598991-5.799996-40.39697-23.397983-40.396971-25.797982 0-0.6 46.996966-28.196979 104.191924-61.194955 57.394958-32.996976 107.190921-62.794954 110.789919-66.193951 3.799997-3.799997 7.399995-9.999993 8.799993-15.399989 1.599999-6.398995 2.199998-50.994963 2.199999-151.386889 0-78.392943 0.799999-141.987896 1.599999-141.587896 0.799999 0.2 20.197985 11.398992 42.995968 24.597982zM622.590919 732.139464c-3.799997 3.599997-205.38285 119.189913-221.781838 126.989907-26.597981 12.798991-47.995965 17.397987-79.792941 17.397987-19.798985 0-30.197978-0.999999-43.596968-4.199997-68.59395-16.997988-120.589912-66.193952-140.587897-133.787902-5.599996-18.798986-8.599994-57.395958-5.999996-75.193945l1.399999-9.199993 50.395963 29.197979c174.185872 100.391926 165.185879 95.59193 176.185871 95.591929 9.598993-0.2 16.597988-3.799997 137.1879-73.393946l126.989907-73.393946 0.599999 49.395964c0.2 26.99798-0.2 49.795964-0.999999 50.595963z" />
    </svg>
  );
}

/**
 * Google Gemini official 4-point sparkle star icon with diagonal multi-stop gradient.
 */
export function GeminiIcon({ size = 18, className = '' }: AgentIconProps) {
  const uid = useId().replace(/:/g, '');
  const gradId = `gemini-grad-${uid}`;

  return (
    <svg
      width={size}
      height={size}
      viewBox="0 0 1024 1024"
      fill="none"
      className={`shrink-0 ${className}`.trim()}
      xmlns="http://www.w3.org/2000/svg"
      aria-hidden="true"
    >
      <defs>
        <linearGradient
          id={gradId}
          x1="0%"
          y1="0%"
          x2="100%"
          y2="100%"
          gradientUnits="objectBoundingBox"
        >
          <stop offset="0%" stopColor="#3B82F6" />
          <stop offset="35%" stopColor="#6366F1" />
          <stop offset="70%" stopColor="#A855F7" />
          <stop offset="100%" stopColor="#EC4899" />
        </linearGradient>
      </defs>
      <path
        d="M471.04 824.32Q512 918.4 512 1024q0-106.24.93-199.68.96-93.44 110.08-162.56t162.56-108.8Q918.4 512 1024 512q-106.24 0-199.68-39.68a524.8 524.8 0 0 1-162.56-110.08 524.8 524.8 0 0 1-110.08-162.56Q512 106.24 512 0q0 106.24-40.96 199.68-39.68 93.44-108.8 162.56a524.8 524.8 0 0 1-162.56 110.08Q106.24 512 0 512q106.24 0 199.68 40.96 93.44 39.68 162.56 108.8t108.8 162.56"
        fill={`url(#${gradId})`}
      />
    </svg>
  );
}

/**
 * GitHub Copilot official icon using currentColor with blue/indigo theme adaptation.
 */
export function CopilotIcon({ size = 18, className = '' }: AgentIconProps) {
  return (
    <svg
      width={size}
      height={size}
      viewBox="0 0 24 24"
      fill="currentColor"
      fillRule="evenodd"
      className={`shrink-0 text-blue-700 dark:text-indigo-400 ${className}`.trim()}
      xmlns="http://www.w3.org/2000/svg"
      aria-hidden="true"
    >
      <path d="M19.245 5.364c1.322 1.36 1.877 3.216 2.11 5.817.622 0 1.2.135 1.592.654l.73.964c.21.278.323.61.323.955v2.62c0 .339-.173.669-.453.868C20.239 19.602 16.157 21.5 12 21.5c-4.6 0-9.205-2.583-11.547-4.258-.28-.2-.452-.53-.453-.868v-2.62c0-.345.113-.679.321-.956l.73-.963c.392-.517.974-.654 1.593-.654l.029-.297c.25-2.446.81-4.213 2.082-5.52 2.461-2.54 5.71-2.851 7.146-2.864h.198c1.436.013 4.685.323 7.146 2.864zm-7.244 4.328c-.284 0-.613.016-.962.05-.123.447-.305.85-.57 1.108-1.05 1.023-2.316 1.18-2.994 1.18-.638 0-1.306-.13-1.851-.464-.516.165-1.012.403-1.044.996a65.882 65.882 0 00-.063 2.884l-.002.48c-.002.563-.005 1.126-.013 1.69.002.326.204.63.51.765 2.482 1.102 4.83 1.657 6.99 1.657 2.156 0 4.504-.555 6.985-1.657a.854.854 0 00.51-.766c.03-1.682.006-3.372-.076-5.053-.031-.596-.528-.83-1.046-.996-.546.333-1.212.464-1.85.464-.677 0-1.942-.157-2.993-1.18-.266-.258-.447-.661-.57-1.108-.32-.032-.64-.049-.96-.05zm-2.525 4.013c.539 0 .976.426.976.95v1.753c0 .525-.437.95-.976.95a.964.964 0 01-.976-.95v-1.752c0-.525.437-.951.976-.951zm5 0c.539 0 .976.426.976.95v1.753c0 .525-.437.95-.976.95a.964.964 0 01-.976-.95v-1.752c0-.525.437-.951.976-.951zM7.635 5.087c-1.05.102-1.935.438-2.385.906-.975 1.037-.765 3.668-.21 4.224.405.394 1.17.657 1.995.657h.09c.649-.013 1.785-.176 2.73-1.11.435-.41.705-1.433.675-2.47-.03-.834-.27-1.52-.63-1.813-.39-.336-1.275-.482-2.265-.394zm6.465.394c-.36.292-.6.98-.63 1.813-.03 1.037.24 2.06.675 2.47.968.957 2.136 1.104 2.776 1.11h.044c.825 0 1.59-.263 1.995-.657.555-.556.765-3.187-.21-4.224-.45-.468-1.335-.804-2.385-.906-.99-.088-1.875.058-2.265.394zM12 7.615c-.24 0-.525.015-.84.044.03.16.045.336.06.526l-.001.159a2.94 2.94 0 01-.014.25c.225-.022.425-.027.612-.028h.366c.187 0 .387.006.612.028-.015-.146-.015-.277-.015-.409.015-.19.03-.365.06-.526a9.29 9.29 0 00-.84-.044z" />
    </svg>
  );
}

/**
 * xAI Grok official slash-orbit icon.
 */
export function GrokIcon({ size = 18, className = '' }: AgentIconProps) {
  return (
    <svg
      width={size}
      height={size}
      viewBox="0 0 24 24"
      fill="currentColor"
      fillRule="evenodd"
      className={`shrink-0 text-slate-900 dark:text-zinc-100 ${className}`.trim()}
      xmlns="http://www.w3.org/2000/svg"
      aria-hidden="true"
    >
      <path d="M9.27 15.29l7.978-5.897c.391-.29.95-.177 1.137.272.98 2.369.542 5.215-1.41 7.169-1.951 1.954-4.667 2.382-7.149 1.406l-2.711 1.257c3.889 2.661 8.611 2.003 11.562-.953 2.341-2.344 3.066-5.539 2.388-8.42l.006.007c-.983-4.232.242-5.924 2.75-9.383.06-.082.12-.164.179-.248l-3.301 3.305v-.01L9.267 15.292M7.623 16.723c-2.792-2.67-2.31-6.801.071-9.184 1.761-1.763 4.647-2.483 7.166-1.425l2.705-1.25a7.808 7.808 0 00-1.829-1A8.975 8.975 0 005.984 5.83c-2.533 2.536-3.33 6.436-1.962 9.764 1.022 2.487-.653 4.246-2.34 6.022-.599.63-1.199 1.259-1.682 1.925l7.62-6.815" />
    </svg>
  );
}

/**
 * Moonshot Kimi official two-tone icon with signature #027AFF accent dot.
 */
export function KimiIcon({ size = 18, className = '' }: AgentIconProps) {
  return (
    <svg
      width={size}
      height={size}
      viewBox="0 0 24 24"
      fill="none"
      fillRule="evenodd"
      className={`shrink-0 text-slate-900 dark:text-slate-100 ${className}`.trim()}
      xmlns="http://www.w3.org/2000/svg"
      aria-hidden="true"
    >
      <path
        d="M19.738 5.776c.163-.209.306-.4.457-.585.07-.087.064-.153-.004-.244-.655-.861-.717-1.817-.34-2.787.283-.73.909-1.072 1.674-1.145.477-.045.945.004 1.379.236.57.305.902.77 1.01 1.412.086.512.07 1.012-.075 1.508-.257.878-.888 1.333-1.753 1.448-.718.096-1.446.108-2.17.157-.056.004-.113 0-.178 0z"
        fill="#027AFF"
      />
      <path
        d="M17.962 1.844h-4.326l-3.425 7.81H5.369V1.878H1.5V22h3.87v-8.477h6.824a3.025 3.025 0 002.743-1.75V22h3.87v-8.477a3.87 3.87 0 00-3.588-3.86v-.01h-2.125a3.94 3.94 0 002.323-2.12l2.545-5.689z"
        fill="currentColor"
      />
    </svg>
  );
}

/**
 * ZCode geometric Z badge icon with blue-indigo gradient.
 */
export function ZcodeIcon({ size = 18, className = '' }: AgentIconProps) {
  const uid = useId().replace(/:/g, '');
  const gradId = `zcode-grad-${uid}`;

  return (
    <svg
      width={size}
      height={size}
      viewBox="0 0 24 24"
      fill="none"
      className={`shrink-0 ${className}`.trim()}
      xmlns="http://www.w3.org/2000/svg"
      aria-hidden="true"
    >
      <defs>
        <linearGradient
          id={gradId}
          x1="0%"
          y1="0%"
          x2="100%"
          y2="100%"
          gradientUnits="objectBoundingBox"
        >
          <stop offset="0%" stopColor="#4F46E5" />
          <stop offset="55%" stopColor="#2563EB" />
          <stop offset="100%" stopColor="#06B6D4" />
        </linearGradient>
      </defs>
      <rect x="2" y="2" width="20" height="20" rx="5.5" fill={`url(#${gradId})`} />
      <path
        d="M7.2 7.6H16.8L7.6 16.4H16.8"
        stroke="#FFFFFF"
        strokeWidth="2.35"
        strokeLinecap="round"
        strokeLinejoin="round"
      />
    </svg>
  );
}

/**
 * Cognition Devin geometric hexagonal star-ring icon in teal-emerald gradient.
 */
export function DevinIcon({ size = 18, className = '' }: AgentIconProps) {
  const uid = useId().replace(/:/g, '');
  const gradId = `devin-grad-${uid}`;

  return (
    <svg
      width={size}
      height={size}
      viewBox="0 0 24 24"
      fill="none"
      className={`shrink-0 ${className}`.trim()}
      xmlns="http://www.w3.org/2000/svg"
      aria-hidden="true"
    >
      <defs>
        <linearGradient
          id={gradId}
          x1="10%"
          y1="5%"
          x2="90%"
          y2="95%"
          gradientUnits="objectBoundingBox"
        >
          <stop offset="0%" stopColor="#14B8A6" />
          <stop offset="50%" stopColor="#06B6D4" />
          <stop offset="100%" stopColor="#10B981" />
        </linearGradient>
      </defs>
      <path
        fillRule="evenodd"
        d="M12 2L20.66 7V17L12 22L3.34 17V7L12 2ZM12 5.2L6.1 8.6V15.4L12 18.8L17.9 15.4V8.6L12 5.2Z"
        fill={`url(#${gradId})`}
      />
      <path
        d="M12 7.2L13.25 10.75L16.8 12L13.25 13.25L12 16.8L10.75 13.25L7.2 12L10.75 10.75L12 7.2Z"
        fill={`url(#${gradId})`}
      />
    </svg>
  );
}

/**
 * Meta Muse Code wave-M / infinity ribbon icon in sky-azure gradient.
 */
export function MuseIcon({ size = 18, className = '' }: AgentIconProps) {
  const uid = useId().replace(/:/g, '');
  const gradId = `muse-grad-${uid}`;

  return (
    <svg
      width={size}
      height={size}
      viewBox="0 0 24 24"
      fill="none"
      className={`shrink-0 ${className}`.trim()}
      xmlns="http://www.w3.org/2000/svg"
      aria-hidden="true"
    >
      <defs>
        <linearGradient
          id={gradId}
          x1="0%"
          y1="20%"
          x2="100%"
          y2="80%"
          gradientUnits="objectBoundingBox"
        >
          <stop offset="0%" stopColor="#38BDF8" />
          <stop offset="50%" stopColor="#0EA5E9" />
          <stop offset="100%" stopColor="#2563EB" />
        </linearGradient>
      </defs>
      <path
        d="M3.2 15.8C3.2 10.2 5.2 6.4 7.7 6.4C9.8 6.4 10.9 10.2 12 13.1C13.1 10.2 14.2 6.4 16.3 6.4C18.8 6.4 20.8 10.2 20.8 15.8C20.8 17.3 19.6 18.2 18.3 17.5C16.8 16.7 15.9 13.3 15 11.4"
        stroke={`url(#${gradId})`}
        strokeWidth="2.4"
        strokeLinecap="round"
        strokeLinejoin="round"
      />
      <circle cx="12" cy="17.5" r="1.6" fill={`url(#${gradId})`} />
    </svg>
  );
}

/**
 * OpenCode (SST) terminal-chevron icon in coral-orange gradient.
 */
export function OpencodeIcon({ size = 18, className = '' }: AgentIconProps) {
  const uid = useId().replace(/:/g, '');
  const gradId = `opencode-grad-${uid}`;

  return (
    <svg
      width={size}
      height={size}
      viewBox="0 0 24 24"
      fill="none"
      className={`shrink-0 ${className}`.trim()}
      xmlns="http://www.w3.org/2000/svg"
      aria-hidden="true"
    >
      <defs>
        <linearGradient
          id={gradId}
          x1="0%"
          y1="0%"
          x2="100%"
          y2="100%"
          gradientUnits="objectBoundingBox"
        >
          <stop offset="0%" stopColor="#F97316" />
          <stop offset="55%" stopColor="#EA580C" />
          <stop offset="100%" stopColor="#DC2626" />
        </linearGradient>
      </defs>
      <rect
        x="2"
        y="2"
        width="20"
        height="20"
        rx="5.5"
        fill={`url(#${gradId})`}
      />
      <path
        d="M6.6 8.2L10.4 12L6.6 15.8"
        stroke="#FFFFFF"
        strokeWidth="2.2"
        strokeLinecap="round"
        strokeLinejoin="round"
      />
      <path
        d="M12.8 16.4H17.4"
        stroke="#FFFFFF"
        strokeWidth="2.2"
        strokeLinecap="round"
      />
    </svg>
  );
}

/**
 * Pi (@mariozechner/pi-coding-agent) mathematical π icon in rose-magenta gradient.
 */
export function PiIcon({ size = 18, className = '' }: AgentIconProps) {
  const uid = useId().replace(/:/g, '');
  const gradId = `pi-grad-${uid}`;

  return (
    <svg
      width={size}
      height={size}
      viewBox="0 0 24 24"
      fill="none"
      className={`shrink-0 ${className}`.trim()}
      xmlns="http://www.w3.org/2000/svg"
      aria-hidden="true"
    >
      <defs>
        <linearGradient
          id={gradId}
          x1="0%"
          y1="0%"
          x2="100%"
          y2="100%"
          gradientUnits="objectBoundingBox"
        >
          <stop offset="0%" stopColor="#F43F5E" />
          <stop offset="55%" stopColor="#EC4899" />
          <stop offset="100%" stopColor="#A855F7" />
        </linearGradient>
      </defs>
      <path
        d="M4.4 9.2C5.2 7.2 6.8 6.2 9.1 6.2H19.4V8.6H16V16.4C16 17.5 16.5 18.1 17.4 18.1C18 18.1 18.5 17.9 18.9 17.5L19.7 19.4C18.8 20.1 17.7 20.5 16.5 20.5C14.3 20.5 13.3 19.1 13.3 16.7V8.6H10.2L9.3 16.5C9 18.8 8 20.1 6.4 20.5L5.1 18.9C6.1 18.2 6.6 17 6.8 15.4L7.6 8.6H6.6C5.9 8.6 5.4 8.9 4.9 9.7L4.4 9.2Z"
        fill={`url(#${gradId})`}
      />
    </svg>
  );
}

/**
 * OMP (oh-my-pi) vibrant coral-orange π + spark icon.
 */
export function OmpIcon({ size = 18, className = '' }: AgentIconProps) {
  const uid = useId().replace(/:/g, '');
  const gradId = `omp-grad-${uid}`;

  return (
    <svg
      width={size}
      height={size}
      viewBox="0 0 24 24"
      fill="none"
      className={`shrink-0 ${className}`.trim()}
      xmlns="http://www.w3.org/2000/svg"
      aria-hidden="true"
    >
      <defs>
        <linearGradient
          id={gradId}
          x1="0%"
          y1="0%"
          x2="100%"
          y2="100%"
          gradientUnits="objectBoundingBox"
        >
          <stop offset="0%" stopColor="#F97316" />
          <stop offset="55%" stopColor="#EF4444" />
          <stop offset="100%" stopColor="#F59E0B" />
        </linearGradient>
      </defs>
      <path
        d="M3.4 11.2C4.1 9.5 5.4 8.6 7.4 8.6H15.6V10.7H13.1V17.1C13.1 18 13.5 18.5 14.3 18.5C14.8 18.5 15.2 18.3 15.6 18L16.3 19.7C15.5 20.3 14.5 20.6 13.5 20.6C11.6 20.6 10.7 19.4 10.7 17.3V10.7H8.2L7.4 17.1C7.1 19.1 6.3 20.2 5 20.6L3.9 19.2C4.7 18.6 5.2 17.6 5.4 16.2L6.1 10.7H5.2C4.6 10.7 4.2 11 3.8 11.6L3.4 11.2Z"
        fill={`url(#${gradId})`}
      />
      <path
        d="M18.6 2.6L19.45 4.95L21.8 5.8L19.45 6.65L18.6 9L17.75 6.65L15.4 5.8L17.75 4.95L18.6 2.6Z"
        fill={`url(#${gradId})`}
      />
    </svg>
  );
}

export function AgentBrandIcon({
  agent,
  size = 18,
  className = '',
}: {
  agent?: AgentKind | string | null;
  size?: number;
  className?: string;
}) {
  const normalized = typeof agent === 'string' ? agent.trim().toLowerCase() : '';

  switch (normalized) {
    case 'antigravity':
      return <AntigravityIcon size={size} className={className} />;
    case 'claude':
      return <ClaudeIcon size={size} className={className} />;
    case 'codex':
      return <CodexIcon size={size} className={className} />;
    case 'gemini':
      return <GeminiIcon size={size} className={className} />;
    case 'copilot':
      return <CopilotIcon size={size} className={className} />;
    case 'grok':
      return <GrokIcon size={size} className={className} />;
    case 'zcode':
      return <ZcodeIcon size={size} className={className} />;
    case 'kimi':
      return <KimiIcon size={size} className={className} />;
    case 'devin':
      return <DevinIcon size={size} className={className} />;
    case 'muse':
      return <MuseIcon size={size} className={className} />;
    case 'pi':
      return <PiIcon size={size} className={className} />;
    case 'omp':
      return <OmpIcon size={size} className={className} />;
    case 'opencode':
    case 'opencode-cli':
      return <OpencodeIcon size={size} className={className} />;
    default:
      return (
        <Terminal
          width={size}
          height={size}
          className={`shrink-0 text-slate-500 dark:text-slate-400 ${className}`.trim()}
          aria-hidden="true"
        />
      );
  }
}
