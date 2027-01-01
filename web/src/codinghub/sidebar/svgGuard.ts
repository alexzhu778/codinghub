const LEADING_XML_OR_COMMENT_RE = /^(?:\s*(?:<\?xml\b[\s\S]*?\?>|<!--[\s\S]*?-->))*\s*/i;
const UNSAFE_SVG_RE = /<script\b|<foreignobject\b|<iframe\b|<object\b|<embed\b|\bon[a-z]+\s*=|javascript:|data:\s*text\/html|&#/i;

export function isSafeInlineSvg(raw: string): boolean {
  const stripped = raw.replace(LEADING_XML_OR_COMMENT_RE, "").trim();
  const lower = stripped.toLowerCase();
  if (!lower.startsWith("<svg") || !lower.endsWith("</svg>")) return false;
  return !UNSAFE_SVG_RE.test(stripped);
}
