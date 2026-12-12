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
        border: `1px solid ${kelp.hairlineBorder}`,
        bgcolor: kelp.inlineCodeSurface,
        color: kelp.textPrimary,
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
      <span key={`${keyPrefix}-marker`} style={{ marginRight: "0.25em" }}>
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
  const [indicator, setIndicator] = useState({ overflowing: false, left: 0, width: 0 });
  useEffect(() => {
    const element = preRef.current;
    if (!element) return;
    const read = () => {
      const scrollWidth = element.scrollWidth;
      const clientWidth = element.clientWidth;
      const isOverflowing = scrollWidth > clientWidth + 1;
      const width = isOverflowing
        ? Math.min(100, Math.max(8, (clientWidth / scrollWidth) * 100))
        : 0;
      const left = isOverflowing
        ? Math.min(100 - width, (element.scrollLeft / scrollWidth) * 100)
        : 0;
      setIndicator({ overflowing: isOverflowing, left, width });
    };
    read();
    element.addEventListener("scroll", read, { passive: true });
    const observer = typeof ResizeObserver === "undefined" ? null : new ResizeObserver(read);
    observer?.observe(element);
    window.addEventListener("resize", read);
    return () => {
      element.removeEventListener("scroll", read);
      observer?.disconnect();
      window.removeEventListener("resize", read);
    };
  }, [code, language]);
  return (
    <Box
      sx={{
        mt: 2,
        mb: 1,
        minWidth: 0,
        position: "relative",
        width: "100%",
        borderRadius: "7px",
        border: `1px solid ${kelp.codeBorder}`,
        bgcolor: kelp.codeSurface,
        overflow: "hidden",
      }}
    >
      {language ? (
        <Box
          sx={{
            display: "flex",
            alignItems: "center",
            minHeight: 30,
            pt: 0.75,
            pb: 0.5,
            px: 1.75,
            gap: 1,
            bgcolor: "rgba(255,255,255,0.045)",
            borderBottom: `1px solid ${kelp.codeBorder}`,
            color: kelp.codeText,
            fontFamily: MONO,
            "&::before": { content: '"›_"', color: "#FFAD8B", fontSize: 13 },
            fontSize: 10.5,
            fontWeight: 600,
            letterSpacing: "0.04em",
            textTransform: "uppercase",
          }}
        >
          {language}
        </Box>
      ) : null}
      <Box
        component="pre"
        ref={preRef}
        sx={{
          m: 0,
          pt: 1.25,
          pb: 1.5,
          px: 1.75,
          minWidth: 0,
          maxWidth: "100%",
          overflowX: indicator.overflowing ? "scroll" : "hidden",
          overscrollBehaviorX: "contain",
          scrollbarWidth: "none",
          "&::-webkit-scrollbar": { display: "none" },
          whiteSpace: "pre",
          fontFamily: MONO,
          fontSize: 12.5,
          lineHeight: 1.6,
          color: kelp.codeText,
        }}
      >
        <code>{code}</code>
      </Box>
      {indicator.overflowing ? (
        <Box
          aria-hidden="true"
          sx={{
            position: "absolute",
            top: language ? 31 : 0,
            right: 0,
            bottom: 0,
            width: 24,
            pointerEvents: "none",
            background: `linear-gradient(to right, transparent, ${kelp.codeSurface} 85%)`,
          }}
        />
      ) : null}
      {indicator.overflowing ? (
        <Box
          aria-hidden="true"
          sx={{
            position: "absolute",
            left: 14,
            right: 14,
            bottom: 6,
            height: 2,
            zIndex: 1,
            pointerEvents: "none",
            bgcolor: "transparent",
          }}
        >
          <Box
            sx={{
              position: "absolute",
              top: 0,
              bottom: 0,
              left: `${indicator.left}%`,
              width: `${indicator.width}%`,
              borderRadius: 2,
              bgcolor: kelp.textMuted,
            }}
          />
        </Box>
      ) : null}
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
        "& li::marker": { color: "text.secondary" },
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
            fontSize: [27, 22, 16][level - 1],
            fontFamily: level < 3 ? 'Georgia, "Times New Roman", serif' : "inherit",
            fontWeight: level < 3 ? 400 : 600,
            lineHeight: 1.3,
            letterSpacing: level === 1 ? "-0.02em" : undefined,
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
      <Typography key={`p-${key++}`} variant="body1" sx={{ mt: 2, mb: 1, lineHeight: 1.65, overflowWrap: "anywhere" }}>
        {renderInline(paragraph.join(" "), `p-${key}`)}
      </Typography>,
    );
  }
  return <Box sx={{ minWidth: 0, maxWidth: "100%", overflowWrap: "anywhere", "& > :first-child": { mt: 0 }, "& > :last-child": { mb: 0 } }}>{blocks}</Box>;
}
