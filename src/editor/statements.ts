// Reads SQL the way the server will: splitting statements at semicolons and finding query parameters, both only
// outside strings, quoted names, comments and Postgres dollar quotes; and finding the one table a plain SELECT
// reads. Pure, so it's tested on its own (statements.test.ts).

export type Dialect = "postgres" | "mysql" | "mariadb" | "sqlite" | "duckdb" | "mssql" | "clickhouse" | "oracle" | "bigquery" | "snowflake" | "athena";
export type Statement = { from: number; to: number; text: string };

/** The engine whose SQL a connection kind speaks: libSQL and Cloudflare D1 are SQLite over HTTP. */
export const sqlKind = (kind: string) => (kind === "libsql" || kind === "d1" ? "sqlite" : kind);

/** The schema a table is in when none is named, for the engines whose tables are listed as `schema.table`; "" for the
 *  rest. */
export const homeSchema = (kind: string | undefined) => (kind === "postgres" ? "public" : kind === "snowflake" ? "PUBLIC" : "");

/** The stretches of `sql` that are code: everything except strings, quoted names, comments and dollar quotes. */
export function codeRanges(sql: string, dialect: Dialect): [number, number][] {
  // # comments, backslash escapes
  const mysql = dialect === "mysql" || dialect === "mariadb" || dialect === "clickhouse" || dialect === "bigquery";
  const snowflake = dialect === "snowflake"; // `//` comments; a backslash escapes in strings, not in names
  const ranges: [number, number][] = [];
  let start = 0;
  let i = 0;
  const skip = (end: number) => {
    if (i > start) ranges.push([start, i]);
    start = i = end;
  };
  while (i < sql.length) {
    const c = sql[i];
    const next = sql[i + 1];
    if (c === "-" && next === "-") skip(lineEnd(sql, i));
    else if ((c === "#" && mysql) || (snowflake && c === "/" && next === "/")) skip(lineEnd(sql, i));
    else if (c === "/" && next === "*") skip(blockEnd(sql, i));
    else if (c === "'" || c === '"' || c === "`") skip(quoteEnd(sql, i, c, (mysql && c !== "`") || (snowflake && c === "'")));
    else if (snowflake && sql.startsWith("$$", i)) skip(dollarEnd(sql, i, "$$"));
    else if (c === "$" && dialect === "postgres" && dollarTag(sql, i)) skip(dollarEnd(sql, i, dollarTag(sql, i)!));
    else i++;
  }
  if (i > start) ranges.push([start, i]);
  return ranges;
}

/** Every non-empty statement, with offsets into `sql` (trailing semicolon excluded, whitespace trimmed). The body of a
 *  trigger or a procedure stays whole; MySQL's DELIMITER, SQL Server's GO and Oracle's `/` lines count. An Oracle
 *  PL/SQL block keeps its last semicolon. A `.sql` import splits the same way (src-tauri/src/transfer/import.rs), and
 *  both run the cases in split-cases.json. */
export function splitStatements(sql: string, dialect: Dialect): Statement[] {
  const mysql = dialect === "mysql" || dialect === "mariadb";
  const out: Statement[] = [];
  let start = 0;
  let delimiter = ";";
  let blocks = new Blocks(dialect);
  const cut = (end: number, next: number) => {
    const raw = sql.slice(start, end);
    const lead = raw.length - raw.trimStart().length;
    const text = raw.trim();
    if (text && !isOnlyComments(text, mysql, dialect === "snowflake")) out.push({ from: start + lead, to: start + lead + text.length, text });
    start = next;
    blocks = new Blocks(dialect);
  };
  const token = /[\p{L}\p{N}_]+|\S/gu;
  for (const [from, to] of codeRanges(sql, dialect)) {
    token.lastIndex = Math.max(from, start);
    for (let m = token.exec(sql); m && m.index < to; m = token.exec(sql)) {
      const [t, i] = [m[0], m.index];
      const word = t.toLowerCase();
      if (sql.startsWith(delimiter, i) && (delimiter !== ";" || !blocks.open())) cut(i, i + delimiter.length);
      else if ((dialect === "oracle" && t === "/" || dialect === "mssql" && word === "go") && aloneOnLine(sql, i, t)) cut(i, i + t.length);
      else if (mysql && word === "delimiter" && !blocks.head.length && /^[ \t]+\S/.test(sql.slice(i + t.length, i + t.length + 80))) {
        const end = lineEnd(sql, i);
        delimiter = sql.slice(i + t.length, end).trim().split(/\s/)[0];
        start = end;
      } else {
        blocks.feed(t, sql[i - 1]);
        continue;
      }
      token.lastIndex = start;
    }
  }
  cut(sql.length, sql.length);
  return out;
}

/** The code of one statement so far, as far as it tells whether a semicolon ends it. */
class Blocks {
  /** The first words: enough to find what a CREATE makes, past OR REPLACE and MySQL's DEFINER. */
  head: string[] = [];
  private last = "";
  /** How many BEGINs and CASEs have no END yet. */
  private depth = 0;
  private parens = 0;
  /** A Snowflake DECLARE section, whose BEGIN is still to come. */
  private declaring = false;
  private dialect: Dialect;
  constructor(dialect: Dialect) {
    this.dialect = dialect;
  }

  feed(token: string, before: string | undefined) {
    if (token === "(") this.parens++;
    if (token === ")") this.parens = Math.max(0, this.parens - 1);
    if (!/[\p{L}\p{N}_]/u.test(token)) return;
    const w = token.toLowerCase();
    if (this.head.length < 20) this.head.push(w);
    if (before === "." || before === "@") return void (this.last = ""); // a name
    const postgres = this.dialect === "postgres";
    if (this.dialect === "snowflake") {
      if (w === "declare" && (this.head.length === 1 || this.last === "as")) this.declaring = true;
      if (w === "begin") this.declaring = false;
    }
    if (this.last === "end" && ["if", "while", "loop", "repeat", "for", "conversation"].includes(w)) this.depth++; // END IF closes an IF, which wasn't counted
    else if (this.last === "begin" && ["tran", "transaction", "distributed", "dialog", "conversation"].includes(w)) this.depth = Math.max(0, this.depth - 1);
    else if (postgres ? this.last === "begin" && w === "atomic" : w === "begin") this.depth++;
    else if (w === "case" && this.last !== "end") this.depth++;
    else if (w === "end") this.depth = Math.max(0, this.depth - 1);
    this.last = w;
  }

  /** Whether a semicolon here is part of the statement. */
  open(): boolean {
    const [first, second] = this.head;
    const routine = isRoutine(this.head, this.dialect);
    if (this.dialect === "oracle") return routine || ((first === "begin" || first === "declare") && second !== "transaction");
    if (this.dialect === "mssql") return routine || (["if", "while", "begin"].includes(first) && this.depth > 0);
    if (this.dialect === "postgres" && first === "create" && this.head.slice(0, 4).includes("rule")) return this.parens > 0;
    if (this.dialect === "snowflake") {
      // A scripting block, unless it's BEGIN [TRANSACTION | WORK | NAME …].
      const block = (first === "begin" || first === "declare") && !!second && !["transaction", "work", "name"].includes(second);
      return (block || routine) && (this.depth > 0 || this.declaring);
    }
    return routine && this.depth > 0;
  }
}

const OTHER_KINDS = ["table", "view", "index", "database", "schema", "sequence", "user", "role", "type", "partition", "synonym", "login", "statistics"];

/** Whether a statement starting with the words `head` makes something with a body of statements. */
function isRoutine(head: string[], dialect: Dialect): boolean {
  if (head[0] !== "create" && (head[0] !== "alter" || ["oracle", "postgres", "snowflake"].includes(dialect))) return false;
  const kinds =
    dialect === "oracle" ? ["procedure", "function", "package", "trigger", "type"]
    : dialect === "mssql" ? ["proc", "procedure", "function", "trigger"]
    : dialect === "postgres" ? ["procedure", "function"]
    : dialect === "snowflake" ? ["procedure", "function", "task"]
    : ["procedure", "function", "trigger", "event"];
  const kind = head.slice(1).find((w) => kinds.includes(w) || OTHER_KINDS.includes(w));
  return !!kind && kinds.includes(kind);
}

/** Whether `text` at `at` is alone on its line. */
function aloneOnLine(sql: string, at: number, text: string): boolean {
  return sql.slice(sql.lastIndexOf("\n", at - 1) + 1, lineEnd(sql, at)).trim() === text;
}

/** The statement the cursor is in; between statements, the one just before the cursor (else the next one). */
export function statementAt(sql: string, pos: number, dialect: Dialect): Statement | undefined {
  const all = splitStatements(sql, dialect);
  const inside = all.find((s) => pos >= s.from && pos <= s.to + 1); // +1: just after the semicolon still counts
  if (inside) return inside;
  const before = [...all].reverse().find((s) => s.to <= pos);
  return before ?? all.find((s) => s.from >= pos);
}

/** How query parameters are written; TablePlus's choices. */
export type ParamFormat = "colon" | "dollar" | "dollarBraces" | "doubleBraces" | "percent" | "question";

const PARAM_PATTERNS: Record<Exclude<ParamFormat, "question">, RegExp> = {
  colon: /(?<![:\w]):([A-Za-z_][\w.]*)/g, // not ::casts, and not a:b inside a word
  dollar: /\$([A-Za-z_][\w.]*)/g, // $1 stays a server-side placeholder
  dollarBraces: /\$\{([\w.]+)\}/g,
  doubleBraces: /\{\{([\w.]+)\}\}/g,
  percent: /%([\w.]+)%/g,
};

export type Param = { name: string; from: number; to: number };

/** Parameters in `sql` outside strings and comments. `?` parameters are named by position: "1", "2", … */
export function findParams(sql: string, dialect: Dialect, format: ParamFormat): Param[] {
  const found: Param[] = [];
  for (const [from, to] of codeRanges(sql, dialect)) {
    const code = sql.slice(from, to);
    if (format === "question") {
      for (let i = code.indexOf("?"); i >= 0; i = code.indexOf("?", i + 1)) {
        found.push({ name: String(found.length + 1), from: from + i, to: from + i + 1 });
      }
      continue;
    }
    for (const m of code.matchAll(PARAM_PATTERNS[format])) {
      found.push({ name: m[1], from: from + m.index, to: from + m.index + m[0].length });
    }
  }
  return found;
}

/** `sql` with each parameter replaced by its value, as typed (the user adds quotes for strings, as in TablePlus). */
export function fillParams(sql: string, params: Param[], values: Record<string, string>): string {
  let out = sql;
  for (const p of [...params].sort((a, b) => b.from - a.from)) out = out.slice(0, p.from) + (values[p.name] ?? "") + out.slice(p.to);
  return out;
}

const lineEnd = (sql: string, i: number) => {
  const n = sql.indexOf("\n", i);
  return n < 0 ? sql.length : n + 1;
};

const blockEnd = (sql: string, i: number) => {
  const n = sql.indexOf("*/", i + 2);
  return n < 0 ? sql.length : n + 2;
};

/** Past the closing quote. A doubled quote is an escaped quote; with `backslash`, so is a backslash-escaped one. */
function quoteEnd(sql: string, i: number, q: string, backslash: boolean) {
  let j = i + 1;
  while (j < sql.length) {
    if (backslash && sql[j] === "\\") j += 2;
    else if (sql[j] === q && sql[j + 1] === q) j += 2;
    else if (sql[j] === q) return j + 1;
    else j++;
  }
  return sql.length;
}

/** `$$` or `$tag$` starting at `i`, or null when the `$` is something else (e.g. a `$1` parameter). */
function dollarTag(sql: string, i: number): string | null {
  const m = /^\$([A-Za-z_][A-Za-z0-9_]*)?\$/.exec(sql.slice(i, i + 64));
  return m ? m[0] : null;
}

function dollarEnd(sql: string, i: number, tag: string) {
  const n = sql.indexOf(tag, i + tag.length);
  return n < 0 ? sql.length : n + tag.length;
}

function isOnlyComments(text: string, mysql: boolean, snowflake: boolean) {
  const stripped = text
    .replace(mysql ? /\/\*(?!!)[\s\S]*?\*\//g : /\/\*[\s\S]*?\*\//g, "") // MySQL runs what's in a version comment
    .replace(mysql ? /(--|#)[^\n]*/g : snowflake ? /(--|\/\/)[^\n]*/g : /--[^\n]*/g, "")
    .trim();
  return stripped === "";
}

/** The table a plain `select … from t [where …]` reads, as `tables` names it; null for joins, unions, grouping,
 *  subqueries and anything else whose rows don't map one to one onto a table's rows. */
export function sourceTable(sql: string, tables: string[]): string | null {
  const s = sql.replace(/--[^\n]*/g, "").replace(/\/\*[\s\S]*?\*\//g, "").trim();
  if (/\b(join|union|intersect|except|group\s+by|having|distinct|window)\b|\(\s*select\b/i.test(s)) return null;
  const m = /^select\b[\s\S]+?\bfrom\s+([`"]?[\w$]+[`"]?(?:\.[`"]?[\w$]+[`"]?)?)\s*(?:(?:as\s+)?\w+\s*)?(?:\b(?:where|order|limit|offset|fetch)\b[\s\S]*)?;?$/i.exec(s);
  if (!m) return null;
  const name = m[1].replace(/[`"]/g, "");
  const lower = name.toLowerCase();
  return (
    tables.find((t) => t === name) ??
    tables.find((t) => t === `public.${name}` || t === `PUBLIC.${name.toUpperCase()}`) ??
    tables.find((t) => t.toLowerCase() === lower || t.toLowerCase().endsWith(`.${lower}`)) ??
    null
  );
}
