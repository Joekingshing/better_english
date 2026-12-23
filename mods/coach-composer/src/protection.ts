import type { RewriteSegment } from "../../shared/protocol";

/**
 * Trailing-space completion-popup guard (docs/spec/mvp.md §3.4):
 * When final injected text ends directly on an `@token` or bare `/cmd` token
 * (no trailing whitespace or sentence punctuation), appends a single ASCII space
 * so `agy`, Claude Code, and Codex completion popups do not intercept `Enter`.
 */
const TRAILING_AT_TOKEN = /(?:^|\s)@[A-Za-z0-9_./:-]*[A-Za-z0-9_/-]$/;
const TRAILING_BARE_SLASH_CMD = /(?:^|\s)\/[A-Za-z0-9_.:-]*[A-Za-z0-9_-]$/;

export function applyTrailingSpaceGuard(text: string): string {
  if (!text) return text;
  if (TRAILING_AT_TOKEN.test(text) || TRAILING_BARE_SLASH_CMD.test(text)) {
    return `${text} `;
  }
  return text;
}

export type PreviewPiece =
  | {
      kind: "text";
      text: string;
      changed: boolean;
    }
  | {
      kind: "pill";
      pillKind: "code" | "trace";
      text: string;
      changed: false;
    };

const PILL_PATTERN = /(\[(?:code|trace) · \d+ lines?\])/g;

function splitWordPieces(text: string): string[] {
  return text.match(/\S+\s*|\s+/g) ?? (text ? [text] : []);
}

/**
 * Splits a streaming or final rewrite preview into lines of atomic pieces,
 * keeping Tier-2 preview pills (`[code · N lines]`, `[trace · N lines]`) intact
 * while preserving line breaks and pure-English changed-span highlights.
 */
export function parsePreviewLines(
  previewRewrite: string,
  rewriteSegments: RewriteSegment[],
  useChangedSegments: boolean,
): PreviewPiece[][] {
  const source: RewriteSegment[] =
    useChangedSegments && rewriteSegments.length > 0
      ? rewriteSegments
      : previewRewrite
        ? [{ text: previewRewrite, changed: false }]
        : [];

  if (source.length === 0) return [];

  const lines: PreviewPiece[][] = [[]];

  for (const seg of source) {
    const rawLines = seg.text.split("\n");
    for (let li = 0; li < rawLines.length; li++) {
      if (li > 0) {
        lines.push([]);
      }
      const lineText = rawLines[li];
      if (!lineText) continue;

      const currentLine = lines[lines.length - 1];
      const parts = lineText.split(PILL_PATTERN);
      for (const part of parts) {
        if (!part) continue;
        if (part.startsWith("[code · ") && part.endsWith("]")) {
          currentLine.push({
            kind: "pill",
            pillKind: "code",
            text: part,
            changed: false,
          });
        } else if (part.startsWith("[trace · ") && part.endsWith("]")) {
          currentLine.push({
            kind: "pill",
            pillKind: "trace",
            text: part,
            changed: false,
          });
        } else {
          for (const wordPiece of splitWordPieces(part)) {
            currentLine.push({
              kind: "text",
              text: wordPiece,
              changed: seg.changed,
            });
          }
        }
      }
    }
  }

  return lines;
}

export function formatTokenWarningBanner(sendRawHint: string): string {
  return `⚠ Token check — press Tab (⇥) to edit or ${sendRawHint} to Send Raw`;
}
