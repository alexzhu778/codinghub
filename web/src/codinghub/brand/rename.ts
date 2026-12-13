export interface BrandRenameException {
  token: string;
  reason: string;
}

export const BRAND_RENAME_EXCEPTIONS: readonly BrandRenameException[] = [
  { token: "https://ovis.sh/", reason: "URL protocol and domain" },
  { token: "ovis.sh", reason: "domain name" },
  { token: "ovis-server", reason: "upstream CLI command name" },
  { token: "`ovis`", reason: "upstream CLI command in a code span" },
  { token: "ovis.json", reason: "upstream configuration file name" },
  { token: "~/.config/ovis/", reason: "upstream configuration path" },
  { token: ".ovis/", reason: "upstream configuration directory" },
  { token: "Copyright (c) 2026 devswha", reason: "third-party acknowledgement retained verbatim in licence notices, not in UI text" },
];

const PROTECTED_PATTERNS: readonly RegExp[] = [
  /https?:\/\/[^\s"'<>)\]]+/g,
  /`[^`]*ovis[^`]*`/gi,
  /\b(?:[\w-]+\.)*ovis\.(?:sh|com|io|dev|org)\b[^\s"'<>]*/gi,
  /\bovis[-_][\w.-]*/gi,
  /\b[\w.-]*[-_]ovis\b/gi,
  /(?:~|\/|\.)[^\s"'<>]*ovis[^\s"'<>]*/gi,
  /\bovis\.(?:json|toml|yaml|yml|db|sqlite|log|md)\b/gi,
];

export function renameBrandText(text: string): string {
  const protectedChunks: string[] = [];
  let result = text;
  for (const pattern of PROTECTED_PATTERNS) {
    result = result.replace(pattern, (match) => {
      const marker = `\u0000${protectedChunks.length}\u0000`;
      protectedChunks.push(match);
      return marker;
    });
  }
  result = result.replace(/\bOvis\b/g, "CodingHub");
  for (let index = 0; index < protectedChunks.length; index += 1) {
    result = result.replace(`\u0000${index}\u0000`, protectedChunks[index]!);
  }
  return result;
}
