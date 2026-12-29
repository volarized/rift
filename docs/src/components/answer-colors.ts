export const edgeKinds = [
  "contains",
  "declares",
  "augments",
  "references",
  "calls",
  "constructs",
  "reads",
  "writes",
  "imports",
  "exports",
  "extends",
  "implements",
  "has_type",
  "overrides",
  "aliases",
  "generates",
  "depends_on",
  "annotated_by",
  "throws",
  "catches",
  "bounded_by",
  "instantiates",
  "specializes",
  "overloads",
  "mixes_in",
  "embeds",
  "tests",
  "configures",
  "binds",
] as const;

type AnswerColor = "address" | "header" | "kind" | "place" | "error";

export type AnswerToken = {
  text: string;
  start: number;
  color?: AnswerColor;
};

const parts = new RegExp(
  [
    "^(?<error>error\\b.*|.* failed: .*)$",
    '(?<address>rift:\\/\\/(?:symbol\\/|source[?\\/])[^\\s",|<>]+)',
    "(?:^|[\\t |])(?<place>(?:[\\w.-]+\\/)*[\\w.-]+\\.(?:rs|ts|tsx|java|toml):\\d+)",
    `^[\\t ]*(?:↳ )?(?<kind>${edgeKinds.join("|")})(?=[\\t ]+\\|)`,
    "^[\\t ]*(?<header>(?:in|out) [\\d-]+(?:\\/\\d+)?:?|sources \\(\\d+\\/\\d+\\):|(?:doc|edges|preview):)(?=\\s|$)",
  ].join("|"),
  "gm",
);

/** Color text answers without changing the recorded text. */
export function colorText(source: string): AnswerToken[] {
  const tokens: AnswerToken[] = [];
  let end = 0;
  for (const match of source.matchAll(parts)) {
    const [color, text] = Object.entries(match.groups ?? {}).find(
      ([, text]) => text !== undefined,
    ) as [AnswerColor, string];
    const start = match.index + match[0].indexOf(text);
    if (start > end) tokens.push({ text: source.slice(end, start), start: end });
    tokens.push({ text, start, color });
    end = start + text.length;
  }
  if (end < source.length) tokens.push({ text: source.slice(end), start: end });
  return tokens;
}

/** The tokens of `colorText` grouped by source line; a line keeps its line break. */
export function colorLines(source: string): AnswerToken[][] {
  const lines: AnswerToken[][] = [];
  let line: AnswerToken[] | undefined;
  for (const token of colorText(source)) {
    let { start } = token;
    for (const text of token.text.split(/(?<=\n)/)) {
      if (!line) {
        line = [];
        lines.push(line);
      }
      line.push({ ...token, text, start });
      start += text.length;
      if (text.endsWith("\n")) line = undefined;
    }
  }
  return lines;
}
