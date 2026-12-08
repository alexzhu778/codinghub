// TOML 子集解析器（阶段 088 · 轨道 2 · S14 / D1.3）—— 零第三方依赖
//
// 用途：解析 `repo/config/agents/*.toml`（一 agent 一份定义表）与 `_sample.toml` 样板。
// 只实现 D1.3 明列的子集；子集外语法一律 fail-closed 报错（带文件名 / 行 / 列），
// 避免「悄悄接受 → 生成 engines.json 时语义漂移」。
//
// 支持：`#` 注释（整行 / 行尾；字符串内的 # 不算）、空行与 CRLF、表头 `[a."b.c".d]`、
//       `键 = 值`（裸键 [A-Za-z0-9_-]+ 或带引号键）、基本字符串（仅 \" \\ \n \t \r \uXXXX）、
//       字面字符串 '…'、十进制整数（可带正负号）、布尔、标量数组（可跨行 / 带注释 / 尾逗号 / 空数组）。
// 不支持（报错）：内联表、[[数组表]]、浮点、日期时间、多行字符串、赋值里的点号键、嵌套数组、
//       重复键 / 重复表、数字下划线分隔、\U 与其它转义。
//
// 表语义：表头路径中的父表可被隐式创建，之后允许显式定义（TOML 规范允许 `[a.b]` 后写 `[a]`）；
// 但同一张表不得显式定义两次，键与表也不得互相重定义。
// 返回值：普通对象（`{}` 原型）。键按文档插入顺序排列（纯十进制数字键受 JS 对象自身规则限制会
// 排在最前——真实数据 engines.json 无整数形键）；`__proto__` 作为普通键安全写入，不污染原型。

const BARE_KEY_CHAR = /^[A-Za-z0-9_-]$/;
const DIGIT = /^[0-9]$/;
const HEX_DIGIT = /^[0-9A-Fa-f]$/;
const ASCII_LETTER = /^[A-Za-z]$/;

/** 子集语法错误：`<file>:<line>:<col>: <原因>`（行 / 列均 1 起）。 */
export class TomlSyntaxError extends Error {
  constructor(file, line, col, reason) {
    super(`${file}:${line}:${col}: ${reason}`);
    this.name = 'TomlSyntaxError';
    this.file = file;
    this.line = line;
    this.col = col;
    this.reason = reason;
  }
}

export function isTomlSyntaxError(err) {
  return err instanceof TomlSyntaxError;
}

function isTable(value) {
  return value !== null && typeof value === 'object' && !Array.isArray(value);
}

function isControlChar(ch) {
  const code = ch.codePointAt(0);
  return (code < 0x20 && ch !== '\t') || code === 0x7f;
}

// `__proto__` 直接赋值会改写原型；用 defineProperty 落成普通自有属性。
function defineKey(obj, key, value) {
  if (key === '__proto__') {
    Object.defineProperty(obj, key, { value, enumerable: true, writable: true, configurable: true });
    return;
  }
  obj[key] = value;
}

class TomlParser {
  constructor(text, file) {
    this.text = text;
    this.file = file;
    this.pos = 0;
    this.line = 1;
    this.col = 1;
    this.root = {};
    this.current = this.root;
    // 显式定义过的表（表头写出过）；隐式父表不在此集合内，故允许随后显式定义。
    this.explicitTables = new WeakSet();
    this.explicitTables.add(this.root);
  }

  parse() {
    for (;;) {
      this.skipGap();
      if (this.eof()) break;
      if (this.peek() === '[') this.parseTableHeader();
      else this.parseKeyValue();
      this.expectLineEnd();
    }
    return this.root;
  }

  // ---------- 基础扫描 ----------

  peek(offset = 0) {
    return this.text[this.pos + offset];
  }

  eof() {
    return this.pos >= this.text.length;
  }

  startsWith(str) {
    return this.text.startsWith(str, this.pos);
  }

  advance(count = 1) {
    let first;
    for (let i = 0; i < count; i += 1) {
      const ch = this.text[this.pos];
      if (ch === undefined) return first;
      if (i === 0) first = ch;
      this.pos += 1;
      if (ch === '\n') {
        this.line += 1;
        this.col = 1;
      } else {
        this.col += 1;
      }
    }
    return first;
  }

  fail(reason) {
    throw new TomlSyntaxError(this.file, this.line, this.col, reason);
  }

  failAt(line, col, reason) {
    throw new TomlSyntaxError(this.file, line, col, reason);
  }

  skipInlineWs() {
    for (;;) {
      const c = this.peek();
      if (c === ' ' || c === '\t') {
        this.advance();
        continue;
      }
      return;
    }
  }

  skipComment() {
    while (!this.eof()) {
      const c = this.peek();
      if (c === '\n') return;
      if (c === '\r' && this.peek(1) === '\n') return;
      this.advance();
    }
  }

  /** 语句之间 / 数组内部的空白、换行与注释。 */
  skipGap() {
    for (;;) {
      const c = this.peek();
      if (c === ' ' || c === '\t') {
        this.advance();
        continue;
      }
      if (c === '#') {
        this.skipComment();
        continue;
      }
      if (c === '\n') {
        this.advance();
        continue;
      }
      if (c === '\r' && this.peek(1) === '\n') {
        this.advance(2);
        continue;
      }
      return;
    }
  }

  /** 一条语句（表头或键值）之后：只允许行内空白、注释与一个换行（或 EOF）。 */
  expectLineEnd() {
    this.skipInlineWs();
    if (this.peek() === '#') this.skipComment();
    if (this.eof()) return;
    const c = this.peek();
    if (c === '\n') {
      this.advance();
      return;
    }
    if (c === '\r' && this.peek(1) === '\n') {
      this.advance(2);
      return;
    }
    if (c === '=') this.fail('表头之后不得再出现键值赋值');
    this.fail(`语句后应为换行或注释，实际遇到 ${JSON.stringify(c)}`);
  }

  // ---------- 键 ----------

  parseKeySegment() {
    const c = this.peek();
    if (c === undefined) this.fail('缺少键名');
    if (c === '"') {
      if (this.startsWith('"""')) this.fail('不支持多行字符串 """…"""');
      return this.parseBasicString();
    }
    if (c === "'") {
      if (this.startsWith("'''")) this.fail("不支持多行字符串 '''…'''");
      return this.parseLiteralString();
    }
    const start = this.pos;
    while (!this.eof() && BARE_KEY_CHAR.test(this.peek())) this.advance();
    if (this.pos === start) this.fail(`非法键名起始字符 ${JSON.stringify(c)}`);
    return this.text.slice(start, this.pos);
  }

  /** 表头用的点号键路径（`a."b.c".d`；允许点号两侧空白）。 */
  parseKeyPath() {
    const segments = [];
    for (;;) {
      this.skipInlineWs();
      segments.push(this.parseKeySegment());
      this.skipInlineWs();
      if (this.peek() === '.') {
        this.advance();
        continue;
      }
      return segments;
    }
  }

  // ---------- 表头 ----------

  parseTableHeader() {
    const line = this.line;
    const col = this.col;
    this.advance(); // '['
    if (this.peek() === '[') this.failAt(line, col, '不支持数组表 [[...]]');
    const segments = this.parseKeyPath();
    this.skipInlineWs();
    if (this.peek() !== ']') this.fail('表头缺少闭合 ]');
    this.advance(); // ']'
    this.enterTable(segments, line, col);
  }

  enterTable(segments, line, col) {
    let cur = this.root;
    const walked = [];
    for (let i = 0; i < segments.length; i += 1) {
      const seg = segments[i];
      walked.push(seg);
      const isLast = i === segments.length - 1;
      if (!Object.prototype.hasOwnProperty.call(cur, seg)) {
        const table = {};
        defineKey(cur, seg, table);
        if (isLast) this.explicitTables.add(table);
        cur = table;
        continue;
      }
      const value = cur[seg];
      if (!isTable(value)) this.failAt(line, col, `表头把已有键当表重定义：${walked.join('.')}`);
      if (isLast) {
        if (this.explicitTables.has(value)) this.failAt(line, col, `重复表定义：${walked.join('.')}`);
        this.explicitTables.add(value);
      }
      cur = value;
    }
    this.current = cur;
  }

  // ---------- 键值 ----------

  parseKeyValue() {
    const keyLine = this.line;
    const keyCol = this.col;
    const key = this.parseKeySegment();
    this.skipInlineWs();
    const c = this.peek();
    if (c === '.') this.fail('不支持赋值里的点号键（请改用 [表头] 分层）');
    if (c !== '=') this.fail(`键 ${JSON.stringify(key)} 后缺少 =`);
    this.advance(); // '='
    this.skipInlineWs();
    const value = this.parseValue();
    if (Object.prototype.hasOwnProperty.call(this.current, key)) {
      const prev = this.current[key];
      if (isTable(prev)) this.failAt(keyLine, keyCol, `把表当键重定义：${JSON.stringify(key)} 已是表`);
      this.failAt(keyLine, keyCol, `重复键：${JSON.stringify(key)}`);
    }
    defineKey(this.current, key, value);
  }

  // ---------- 值 ----------

  parseValue() {
    const c = this.peek();
    if (c === undefined) this.fail('缺少值');
    if (c === '"') {
      if (this.startsWith('"""')) this.fail('不支持多行字符串 """…"""');
      return this.parseBasicString();
    }
    if (c === "'") {
      if (this.startsWith("'''")) this.fail("不支持多行字符串 '''…'''");
      return this.parseLiteralString();
    }
    if (c === '{') this.fail('不支持内联表 { … }');
    if (c === '[') return this.parseArray();
    if (c === 't' || c === 'f') return this.parseBoolean();
    if (c === '+' || c === '-' || DIGIT.test(c)) return this.parseInteger();
    if (c === '.') this.fail('不支持浮点数（以 . 开头）');
    this.fail(`无法识别的值起始字符 ${JSON.stringify(c)}`);
  }

  parseBoolean() {
    const start = this.pos;
    while (!this.eof() && ASCII_LETTER.test(this.peek())) this.advance();
    const word = this.text.slice(start, this.pos);
    if (word === 'true') return true;
    if (word === 'false') return false;
    this.fail(`无法识别的值 ${JSON.stringify(word)}（仅支持 true / false / 整数 / 字符串 / 标量数组）`);
  }

  parseInteger() {
    const line = this.line;
    const col = this.col;
    let sign = '';
    if (this.peek() === '+' || this.peek() === '-') sign = this.advance();
    if (!DIGIT.test(this.peek() ?? '')) this.failAt(line, col, '非法整数：符号后缺少数字');
    const start = this.pos;
    while (!this.eof() && DIGIT.test(this.peek())) this.advance();
    const digits = this.text.slice(start, this.pos);
    const next = this.peek();
    if (next === '.') this.failAt(line, col, '不支持浮点数（小数）');
    if (next === 'e' || next === 'E') this.failAt(line, col, '不支持浮点数（科学计数法）');
    if (next === '-') this.failAt(line, col, '不支持日期 / 时间值');
    if (next === ':') this.failAt(line, col, '不支持时间值');
    if (next === '_') this.failAt(line, col, '不支持数字下划线分隔');
    if (digits.length > 1 && digits[0] === '0') this.failAt(line, col, '整数不得有前导零（TOML 规范；与 tomllib 一致）');
    const value = Number(`${sign}${digits}`);
    if (!Number.isSafeInteger(value)) this.failAt(line, col, `整数超出安全范围：${sign}${digits}`);
    return value;
  }

  parseBasicString() {
    const line = this.line;
    const col = this.col;
    this.advance(); // '"'
    let out = '';
    for (;;) {
      const c = this.peek();
      if (c === undefined) this.failAt(line, col, '基本字符串未闭合');
      if (c === '\n' || (c === '\r' && this.peek(1) === '\n')) {
        this.failAt(line, col, '字符串不得跨行（不支持多行字符串）');
      }
      const ch = this.advance();
      if (ch === '"') return out;
      if (ch === '\\') {
        const esc = this.peek();
        if (esc === undefined) this.failAt(line, col, '基本字符串未闭合（转义符后已到文件尾）');
        if (esc === 'u') {
          this.advance();
          const hexStart = this.pos;
          for (let i = 0; i < 4; i += 1) {
            if (!HEX_DIGIT.test(this.peek() ?? '')) this.fail('\\u 转义需要 4 位十六进制数字');
            this.advance();
          }
          const code = parseInt(this.text.slice(hexStart, this.pos), 16);
          if (code >= 0xd800 && code <= 0xdfff) this.fail('\\u 转义不得落在代理区（U+D800–U+DFFF）');
          out += String.fromCodePoint(code);
          continue;
        }
        if (esc === '"' || esc === '\\' || esc === 'n' || esc === 't' || esc === 'r') {
          this.advance();
          out += { '"': '"', '\\': '\\', n: '\n', t: '\t', r: '\r' }[esc];
          continue;
        }
        this.fail(`不支持的转义 \\${esc}（仅支持 \\" \\\\ \\n \\t \\r \\uXXXX）`);
      }
      if (isControlChar(ch)) this.fail('基本字符串含控制字符（除 tab 外不允许原始控制字符）');
      out += ch;
    }
  }

  parseLiteralString() {
    const line = this.line;
    const col = this.col;
    this.advance(); // "'"
    let out = '';
    for (;;) {
      const c = this.peek();
      if (c === undefined) this.failAt(line, col, '字面字符串未闭合');
      if (c === '\n' || (c === '\r' && this.peek(1) === '\n')) {
        this.failAt(line, col, '字符串不得跨行（不支持多行字符串）');
      }
      const ch = this.advance();
      if (ch === "'") return out;
      if (isControlChar(ch)) this.fail('字面字符串含控制字符');
      out += ch;
    }
  }

  parseArray() {
    const line = this.line;
    const col = this.col;
    this.advance(); // '['
    const items = [];
    for (;;) {
      this.skipGap();
      if (this.eof()) this.failAt(line, col, '数组未闭合（缺少 ]）');
      if (this.peek() === ']') {
        this.advance();
        return items;
      }
      if (this.peek() === '[') this.fail('不支持嵌套数组');
      if (this.peek() === '{') this.fail('不支持内联表 { … }');
      items.push(this.parseValue());
      this.skipGap();
      if (this.peek() === ',') {
        this.advance();
        continue;
      }
      if (this.peek() === ']') {
        this.advance();
        return items;
      }
      if (this.eof()) this.failAt(line, col, '数组未闭合（缺少 ]）');
      this.fail(`数组元素之间应以逗号分隔或以 ] 结束，实际遇到 ${JSON.stringify(this.peek())}`);
    }
  }
}

/**
 * 解析 TOML 子集文本。
 * @param {string} text TOML 文本
 * @param {{ file?: string }} [options] `file` 仅用于错误信息与 `TomlSyntaxError.file`
 * @returns {Record<string, unknown>} 普通对象（插入顺序；`__proto__` 为普通自有属性）
 * @throws {TomlSyntaxError} 子集外语法或语法错误
 */
export function parseToml(text, { file = '<toml>' } = {}) {
  if (typeof text !== 'string') throw new TypeError('parseToml(text)：text 必须是字符串');
  return new TomlParser(text, file).parse();
}
