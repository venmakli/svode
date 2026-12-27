import {
  cloneElement,
  createContext,
  isValidElement,
  useContext,
  useEffect,
  useState,
  type ReactNode,
} from "react";
import {
  code,
  type HighlightOptions,
  type HighlightResult,
} from "@streamdown/code";
import { Block, type BlockProps } from "streamdown";
import {
  useDiagram,
  type DiagramSnapshot,
  type diagramBlocks,
  type DiagramSource,
  type DiagramTheme,
} from "./markdown-reader-diagram";
import { CodeXmlIcon, ExpandIcon, WrapTextIcon } from "lucide-react";
import { Button } from "@/components/ui/button";
import {
  CodeBlock,
  CodeBlockActions,
  CodeBlockContent,
  CodeBlockCopyButton,
  CodeBlockHeader,
  CodeBlockLine,
  CodeBlockTitle,
} from "@/components/ui/code-block";
import * as m from "@/paraglide/messages.js";
import { baseLocale, type Locale } from "@/paraglide/runtime.js";

// Streamdown memoizes completed blocks, but their actions can change without
// a change to the Markdown. Keep the mounted block and its wrap state.
export const CodeActionsContext = createContext<{
  canCopy: boolean;
  locale: Locale;
  diagrams?: DiagramSource;
  diagramRef?: React.RefCallback<HTMLDivElement>;
  openDiagram?: (snapshot: DiagramSnapshot) => void;
  blocks?: ReturnType<typeof diagramBlocks>;
  theme: DiagramTheme;
}>({ canCopy: false, locale: baseLocale, theme: "light" });

const BlockIndex = createContext(-1);

export function ReaderBlock(props: BlockProps) {
  return (
    <BlockIndex.Provider value={props.index}>
      <Block {...props} />
    </BlockIndex.Provider>
  );
}

export function ReaderPre({ children }: { children?: ReactNode }) {
  const { diagrams, blocks } = useContext(CodeActionsContext);
  const index = useContext(BlockIndex);
  if (
    !isValidElement<{
      children?: ReactNode;
      className?: string;
      "data-block"?: string;
    }>(children)
  ) {
    return <pre>{children}</pre>;
  }
  const { className, children: text } = children.props;
  const language = className?.match(/\blanguage-(\S+)/)?.[1] ?? "";
  if (
    language === "mermaid" &&
    diagrams &&
    (text == null || typeof text === "string")
  ) {
    const fence = blocks?.get(index);
    const state =
      diagrams === "growing" && fence?.closedLine ? "complete" : diagrams;
    return (
      <ReaderCodeBlock
        language="Mermaid"
        source={fence?.source ?? (text ?? "").replace(/\n$/, "")}
        diagram={state}
      />
    );
  }
  if (language === "mermaid" || (text != null && typeof text !== "string")) {
    // Preserve Streamdown's own pre-to-code marker for diagram rendering.
    return cloneElement(children, { "data-block": "true" });
  }
  return (
    <ReaderCodeBlock
      source={(text ?? "").replace(/\n$/, "")}
      language={language}
    />
  );
}

function ReaderCodeBlock({
  source,
  language,
  diagram,
}: {
  source: string;
  language: string;
  diagram?: DiagramSource;
}) {
  const { canCopy, locale, theme, openDiagram, diagramRef } =
    useContext(CodeActionsContext);
  const [wrap, setWrap] = useState(false);
  const [showSource, setShowSource] = useState(false);
  const ready = diagram === "complete" && !!source.trim();
  const result = useDiagram(
    ready || diagram === "refreshing" ? source : null,
    theme,
    ready,
  );
  const reason =
    diagram === "incomplete"
      ? m.markdown_reader_diagram_incomplete({}, { locale })
      : diagram === "complete" && !ready
        ? m.markdown_reader_diagram_empty({}, { locale })
        : result === null
          ? m.markdown_reader_diagram_invalid({}, { locale })
          : null;
  const expand =
    ready && result && openDiagram
      ? (trigger: HTMLElement) => {
          trigger.focus({ preventScroll: true });
          openDiagram(result.snapshot);
        }
      : undefined;
  const expandLabel = m.peek_expand({}, { locale });
  const codeVisible = !diagram || showSource || !!reason;
  const tokens = useTokens(source, diagram ? "" : language);
  const sourceLabel = m.markdown_reader_diagram_source({}, { locale });
  const wrapLabel = m.markdown_reader_wrap_lines({}, { locale });
  return (
    <CodeBlock ref={diagram ? diagramRef : undefined} className="not-typeset">
      <CodeBlockHeader className="flex-wrap">
        {language && <CodeBlockTitle>{language}</CodeBlockTitle>}
        <CodeBlockActions>
          {diagram && !reason && (
            <Button
              type="button"
              size="icon-xs"
              variant="ghost"
              title={sourceLabel}
              aria-label={sourceLabel}
              aria-pressed={showSource}
              onClick={() => setShowSource((value) => !value)}
            >
              <CodeXmlIcon />
            </Button>
          )}
          {expand && (
            <Button
              type="button"
              size="icon-xs"
              variant="ghost"
              title={expandLabel}
              aria-label={expandLabel}
              onClick={(event) => expand(event.currentTarget)}
            >
              <ExpandIcon />
            </Button>
          )}
          {codeVisible && (
            <Button
              type="button"
              size="icon-xs"
              variant="ghost"
              title={wrapLabel}
              aria-label={wrapLabel}
              aria-pressed={wrap}
              onClick={() => setWrap((value) => !value)}
            >
              <WrapTextIcon />
            </Button>
          )}
          {(diagram ? ready : canCopy) && (
            <CodeBlockCopyButton
              key={source}
              type="button"
              value={source}
              copyLabel={m.markdown_reader_copy_code({}, { locale })}
              copiedLabel={m.markdown_reader_copied({}, { locale })}
              failedLabel={m.markdown_reader_copy_failed({}, { locale })}
            />
          )}
        </CodeBlockActions>
      </CodeBlockHeader>
      {reason && (
        <p
          role="status"
          className="px-3 pt-2 text-xs text-muted-foreground"
          data-markdown-reader-diagram-error
        >
          {reason}
        </p>
      )}
      {!codeVisible &&
        (result ? (
          <DiagramPreview
            svg={result.svg}
            expand={expand}
            label={expandLabel}
          />
        ) : (
          <div
            role="status"
            className="flex h-64 items-center justify-center text-xs text-muted-foreground"
          >
            {ready
              ? m.markdown_reader_diagram_drawing({}, { locale })
              : m.markdown_reader_diagram_waiting({}, { locale })}
          </div>
        ))}
      {codeVisible && (
        <CodeBlockContent wrap={wrap} className="data-wrap:**:wrap-anywhere">
          {source.split("\n").map((line, index) => {
            const row = tokens?.[index];
            return (
              <CodeBlockLine key={index}>
                {row && row.map((token) => token.content).join("") === line
                  ? row.map((token, position) => (
                      <span
                        key={position}
                        style={token.htmlStyle}
                        className="dark:text-(--shiki-dark)!"
                      >
                        {token.content}
                      </span>
                    ))
                  : line}
              </CodeBlockLine>
            );
          })}
        </CodeBlockContent>
      )}
    </CodeBlock>
  );
}

function DiagramPreview({
  svg,
  expand,
  label,
}: {
  svg: Element;
  expand?: (trigger: HTMLElement) => void;
  label: string;
}) {
  return (
    <div
      className="h-64 w-full p-3 aria-[haspopup=dialog]:cursor-zoom-in focus-visible:ring-2 focus-visible:ring-inset focus-visible:ring-ring"
      role={expand ? "button" : undefined}
      aria-label={expand ? label : undefined}
      aria-haspopup={expand ? "dialog" : undefined}
      tabIndex={expand ? 0 : undefined}
      onClick={(event) => {
        const selection = window.getSelection();
        if (
          selection &&
          !selection.isCollapsed &&
          selection.rangeCount &&
          selection.getRangeAt(0).intersectsNode(event.currentTarget)
        )
          return;
        expand?.(event.currentTarget);
      }}
      onKeyDown={(event) => {
        if (!expand || (event.key !== "Enter" && event.key !== " ")) return;
        event.preventDefault();
        if (!event.repeat) expand(event.currentTarget);
      }}
      data-markdown-reader-diagram
      ref={(node) => {
        if (node && node.firstChild !== svg) node.replaceChildren(svg);
      }}
    />
  );
}

function useTokens(source: string, language: string) {
  const [highlight, setHighlight] = useState<{
    source: string;
    language: string;
    tokens: HighlightResult["tokens"];
  } | null>(null);
  useEffect(() => {
    const name = language as HighlightOptions["language"];
    if (!language || !code.supportsLanguage(name)) return;
    let active = true;
    const show = ({ tokens }: HighlightResult) => {
      if (active) setHighlight({ source, language, tokens });
    };
    const cached = code.highlight(
      { code: source, language: name, themes: code.getThemes() },
      show,
    );
    if (cached) show(cached);
    return () => {
      active = false;
    };
  }, [source, language]);
  return highlight?.source === source && highlight.language === language
    ? highlight.tokens
    : null;
}
