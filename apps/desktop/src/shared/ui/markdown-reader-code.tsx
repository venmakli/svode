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
import { WrapTextIcon } from "lucide-react";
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
}>({ canCopy: false, locale: baseLocale });

export function ReaderPre({ children }: { children?: ReactNode }) {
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
}: {
  source: string;
  language: string;
}) {
  const { canCopy, locale } = useContext(CodeActionsContext);
  const [wrap, setWrap] = useState(false);
  const tokens = useTokens(source, language);
  const wrapLabel = m.markdown_reader_wrap_lines({}, { locale });
  return (
    <CodeBlock className="not-typeset">
      <CodeBlockHeader>
        {language && <CodeBlockTitle>{language}</CodeBlockTitle>}
        <CodeBlockActions>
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
          {canCopy && (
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
    </CodeBlock>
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
