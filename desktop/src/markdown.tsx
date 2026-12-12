import { useEffect, useRef, useState, type ReactNode } from "react";
import { Box, Link, Typography } from "@mui/material";
import { useTheme } from "@mui/material/styles";

import { openExternal } from "./tauri";

const MONO = '"SFMono-Regular", Consolas, "Liberation Mono", Menlo, monospace';
const INLINE_PATTERN =
  /(`[^`\n]+`|\*\*[^*\n]+\*\*|__[^_\n]+__|\*[^*\n]+\*|_[^_\n]+_|\[[^\]\n]+\]\([^)\s]+\))/g;

function InlineCode({ children }: { children: ReactNode }) {
  const kelp = useTheme().kelp;
  return (
    <Box
      component="code"
      sx={{
        px: 0.5,
        py: 0.1,
        borderRadius: "4px",
        border: `1px solid ${kelp.codeBorder}`,
        bgcolor: kelp.inlineCodeSurface,
        color: kelp.codeText,
        fontFamily: MONO,
        fontSize: "0.92em",
        display: "inline-block",
        maxWidth: "100%",
        minWidth: 0,
        overflowX: "auto",
        whiteSpace: "nowrap",
        verticalAlign: "bottom",
        scrollbarWidth: "thin",
        "&::-webkit-scrollbar": { height: 6 },
        "&::-webkit-scrollbar-thumb": {
          borderRadius: 3,
          backgroundColor: kelp.textMuted,
        },
        "&::-webkit-scrollbar-track": { backgroundColor: "transparent" },
      }}
    >
      {children}
    </Box>
  );
}

function renderInline(text: string, keyPrefix: string): ReactNode[] {
  // A numeric marker glued to its content ("1.If", "1)**bold**") still reads
  // as a marker. Keep one real space in the DOM and add a small explicit gap,
  // because the font's normal space is visually tight at heading sizes. A
  // decimal ("1.2") is untouched.
  let markerNode: ReactNode = null;
  const marker = /^(\d+[.)])(\s*)(?=\D)/.exec(text);
  if (marker) {
    markerNode = (
      <span key={`${keyPrefix}-marker`} style={{ marginRight: "0.18em", color: "var(--kelp-accent)" }}>
        {marker[1]}
      </span>
    );
    text = ` ${text.slice(marker[0].length)}`;
  }
  const nodes: ReactNode[] = [];
  const pattern = new RegExp(INLINE_PATTERN.source, "g");
  let last = 0;
  let index = 0;
  let match: RegExpExecArray | null;
  while ((match = pattern.exec(text)) !== null) {
    if (match.index > last) nodes.push(text.slice(last, match.index));
    const token = match[0];
    const key = `${keyPrefix}-${index++}`;
    if (token.startsWith("`")) {
      nodes.push(<InlineCode key={key}>{token.slice(1, -1)}</InlineCode>);
    } else if (token.startsWith("**") || token.startsWith("__")) {
      nodes.push(<strong key={key}>{renderInline(token.slice(2, -2), key)}</strong>);
    } else if (token.startsWith("*") || token.startsWith("_")) {
      nodes.push(<em key={key}>{renderInline(token.slice(1, -1), key)}</em>);
    } else {
      const link = /^\[([^\]]+)\]\(([^)]+)\)$/.exec(token);
      const href = link?.[2] ?? "";
      if (link && /^https?:\/\//i.test(href)) {
        nodes.push(
          <Link
            key={key}
            href={href}
            underline="hover"
            onClick={(event) => {
              event.preventDefault();
              void openExternal(href);
            }}
            sx={{ color: "primary.main", cursor: "pointer" }}
          >
            {renderInline(link[1], key)}
          </Link>,
        );
      } else {
        nodes.push(token);
      }
    }
    last = match.index + token.length;
  }
  if (last < text.length) nodes.push(text.slice(last));
  return markerNode ? [markerNode, ...nodes] : nodes;
}

function CodeBlock({ code, language }: { code: string; language?: string }) {
  const kelp = useTheme().kelp;
  const preRef = useRef<HTMLPreElement | null>(null);
  const [label, setLabel] = useState("Copy");

  useEffect(() => {
    if (label === "Copy") return;
    const timer = setTimeout(() => setLabel("Copy"), 2000);
    return () => clearTimeout(timer);
  }, [label]);

  async function copy() {
    try {
      await navigator.clipboard.writeText(code);
      setLabel("Copied");
    } catch {
      // Some webviews only permit native copy on an explicit selection.
      const selection = window.getSelection();
      if (!selection || !preRef.current) return;
      selection.selectAllChildren(preRef.current);
      if (document.execCommand("copy")) {
        selection.removeAllRanges();
        setLabel("Copied");
      } else {
        setLabel("Selected");
      }
    }
  }

  return (
    <Box
      sx={{
        my: 1.5, minWidth: 0, maxWidth: "100%", borderRadius: "12px",
        border: `1px solid ${kelp.codeBorder}`, bgcolor: kelp.codeSurface, overflow: "hidden",
      }}
    >
      <Box
        sx={{
          display: "flex", alignItems: "center", gap: 1, minHeight: 36, pl: 2, pr: 1,
          bgcolor: kelp.inlineCodeSurface, borderBottom: `1px solid ${kelp.codeBorder}`,
          color: kelp.textSecondary, fontSize: 12, fontWeight: 500, userSelect: "none",
        }}
      >
        <svg aria-hidden="true" width="15" height="15" viewBox="0 0 16 16" fill="none" stroke={kelp.accent} strokeWidth="1.7" strokeLinecap="round" strokeLinejoin="round">
          <path d="m2 4 4 4-4 4m6 0h6" />
        </svg>
        <Box component="span" sx={{ flex: 1, overflow: "hidden", whiteSpace: "nowrap", textOverflow: "ellipsis" }}>
          {language || "Code"}
        </Box>
        <Box
          component="button"
          type="button"
          aria-live="polite"
          onClick={copy}
          sx={{
            display: "flex", alignItems: "center", gap: 0.75, p: "4px 7px",
            bgcolor: "transparent", border: 0, borderRadius: "6px", color: "inherit", font: "inherit",
            cursor: "pointer", "&:hover": { bgcolor: "action.hover", color: "text.primary" },
            "&:focus-visible": { outline: `2px solid ${kelp.accent}` },
          }}
        >
          <svg aria-hidden="true" width="14" height="14" viewBox="0 0 16 16" fill="none" stroke="currentColor" strokeWidth="1.4">
            <rect x="5" y="5" width="9" height="9" rx="2" />
            <path d="M10.5 3V2.7A1.7 1.7 0 0 0 8.8 1H2.7A1.7 1.7 0 0 0 1 2.7v6.1a1.7 1.7 0 0 0 1.7 1.7H3" />
          </svg>
          {label}
        </Box>
      </Box>
      <Box
        component="pre"
        ref={preRef}
        tabIndex={0}
        sx={{
          m: 0, py: 1.5, px: 2, minWidth: 0, maxWidth: "100%", overflowX: "auto",
          overscrollBehaviorX: "contain", scrollbarWidth: "thin", whiteSpace: "pre",
          fontFamily: MONO, fontSize: 13, lineHeight: 1.6, letterSpacing: 0, color: kelp.codeText,
          "& code": { fontFamily: "inherit" },
          "&:focus-visible": { outline: `2px solid ${kelp.accent}`, outlineOffset: "-2px" },
          "&::-webkit-scrollbar": { height: 7 },
          "&::-webkit-scrollbar-thumb": { background: kelp.controlBorder, borderRadius: "4px" },
        }}
      >
        <code>{code}</code>
      </Box>
    </Box>
  );
}

function MarkdownList({
  ordered,
  items,
  keyPrefix,
}: {
  ordered: boolean;
  items: string[];
  keyPrefix: string;
}) {
  const Tag = ordered ? "ol" : "ul";
  return (
    <Box
      component={Tag}
      sx={{
        mt: 2,
        mb: 1,
        pl: 2.75,
        "& li": { mb: 0.35, pl: 0.25 },
        "& li::marker": { color: "primary.main", fontWeight: 600 },
      }}
    >
      {items.map((item, index) => (
        <li key={`${keyPrefix}-${index}`}>{renderInline(item, `${keyPrefix}-${index}`)}</li>
      ))}
    </Box>
  );
}

function MarkdownRule() {
  const kelp = useTheme().kelp;
  return (
    <Box
      role="separator"
      sx={{ my: 2, width: "100%", borderTop: `1px solid ${kelp.hairlineBorder}` }}
    />
  );
}

const isBlockStart = (line: string) =>
  /^\s*```/.test(line) || /^#{1,3}\s+/.test(line) || /^\s*[-*+]\s+/.test(line) ||
  /^\s*\d+[.)](?:\s+|(?=[^\d\s]))/.test(line);

/**
 * Small markdown renderer for assistant replies: headings 1-3, emphasis,
 * inline code, fenced code, lists and http(s) links. Deliberately not a full
 * CommonMark implementation; it lives alone so a real renderer can replace it.
 */
export function Markdown({ text }: { text: string }) {
  const lines = text.replace(/\r\n?/g, "\n").split("\n");
  const blocks: ReactNode[] = [];
  let i = 0;
  let key = 0;
  while (i < lines.length) {
    const line = lines[i];
    if (!line.trim()) {
      i += 1;
      continue;
    }
    const fence = /^\s*```([\w.+-]*)\s*$/.exec(line);
    if (fence) {
      const code: string[] = [];
      i += 1;
      while (i < lines.length && !/^\s*```\s*$/.test(lines[i])) {
        code.push(lines[i]);
        i += 1;
      }
      if (i < lines.length) i += 1;
      blocks.push(<CodeBlock key={`code-${key++}`} code={code.join("\n")} language={fence[1]} />);
      continue;
    }
    const heading = /^(#{1,3})\s+(.+)$/.exec(line);
    if (heading) {
      const level = heading[1].length;
      blocks.push(
        <Typography
          key={`h-${key++}`}
          component={`h${level}` as "h1" | "h2" | "h3"}
          sx={{
            mt: 2,
            mb: 1,
            fontSize: [22, 18, 16][level - 1],
            fontWeight: 600,
            lineHeight: 1.3,
            letterSpacing: "-0.025em",
          }}
        >
          {renderInline(heading[2], `h-${key}`)}
        </Typography>,
      );
      i += 1;
      continue;
    }
    if (/^\s{0,3}(?:-{3,}|\*{3,}|_{3,})\s*$/.test(line)) {
      blocks.push(<MarkdownRule key={`rule-${key++}`} />);
      i += 1;
      continue;
    }
    const unordered = /^\s*[-*+]\s+/.exec(line);
    const ordered = /^\s*\d+[.)](?:\s+|(?=[^\d\s]))/.exec(line);
    if (unordered || ordered) {
      const items: string[] = [];
      const marker = ordered ? /^\s*\d+[.)](?:\s+|(?=[^\d\s]))/ : /^\s*[-*+]\s+/;
      while (i < lines.length && marker.test(lines[i])) {
        items.push(lines[i].replace(marker, ""));
        i += 1;
      }
      blocks.push(
        <MarkdownList key={`list-${key++}`} ordered={Boolean(ordered)} items={items} keyPrefix={`list-${key}`} />,
      );
      continue;
    }
    const paragraph = [line];
    i += 1;
    while (i < lines.length && lines[i].trim() && !isBlockStart(lines[i])) {
      paragraph.push(lines[i]);
      i += 1;
    }
    blocks.push(
      <Typography key={`p-${key++}`} variant="body1" sx={{ mt: 1.5, mb: 1, fontSize: 15, lineHeight: 1.65, overflowWrap: "anywhere" }}>
        {renderInline(paragraph.join(" "), `p-${key}`)}
      </Typography>,
    );
  }
  return (
    <Box sx={{
      minWidth: 0, maxWidth: "100%", overflowWrap: "anywhere", fontSize: 15, lineHeight: 1.65,
      "& > :first-child": { mt: 0 },
      "& > :last-child": { mb: 0 },
      "& strong": { fontWeight: 600 },
    }}>
      {blocks}
    </Box>
  );
}
