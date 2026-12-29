// A field for code: jq, templates, GraphQL and SQL.
//
// The editor lives in a shadow root, where CodeMirror adds its styles as style sheets. In the page
// it would add <style> elements, which the content security policy does not allow.
import { autocompletion, closeBrackets, closeBracketsKeymap, completionKeymap } from "@codemirror/autocomplete";
import { defaultKeymap, history, historyKeymap } from "@codemirror/commands";
import { PostgreSQL, sql } from "@codemirror/lang-sql";
import { bracketMatching, HighlightStyle, StreamLanguage, syntaxHighlighting } from "@codemirror/language";
import { Compartment, EditorState } from "@codemirror/state";
import { drawSelection, EditorView, keymap, placeholder as placeholderText } from "@codemirror/view";
import { tags } from "@lezer/highlight";
import { graphql } from "cm6-graphql";
import { useEffect, useRef } from "react";

const theme = EditorView.theme({
  "&": {
    color: "var(--text)",
    backgroundColor: "var(--bg)",
    border: "1px solid var(--line)",
    borderRadius: "6px",
    fontSize: "12.5px",
  },
  "&.cm-focused": { outline: "2px solid var(--brand)", outlineOffset: "1px" },
  ".cm-scroller": { fontFamily: "ui-monospace, monospace", lineHeight: "1.5", maxHeight: "var(--code-height, 340px)" },
  ".cm-content": { caretColor: "var(--text)", padding: "6px 0" },
  ".cm-cursor": { borderLeftColor: "var(--text)" },
  ".cm-placeholder": { color: "var(--muted)" },
  "&.cm-focused > .cm-scroller > .cm-selectionLayer .cm-selectionBackground, .cm-selectionBackground": {
    background: "color-mix(in srgb, var(--brand) 30%, transparent)",
  },
  "&.cm-focused .cm-matchingBracket": { background: "var(--line)" },
  ".cm-tooltip": { color: "var(--text)", background: "var(--panel)", border: "1px solid var(--line)" },
  ".cm-tooltip.cm-tooltip-autocomplete > ul": { fontFamily: "ui-monospace, monospace", maxHeight: "12em" },
  ".cm-tooltip-autocomplete ul li[aria-selected]": { color: "#fff", background: "var(--brand-fill)" },
  ".cm-completionDetail": { color: "inherit", opacity: "0.75" },
  // Not the images that the policy does not allow either
  ".cm-lintRange-error, .cm-lintRange-warning": {
    backgroundImage: "none",
    textDecoration: "underline wavy var(--bad) 1px",
  },
  ".cm-lintRange-warning": { textDecorationColor: "var(--warn)" },
  ".cm-diagnostic-error": { borderLeftColor: "var(--bad)" },
});

const colours = HighlightStyle.define([
  { tag: tags.comment, color: "var(--muted)", fontStyle: "italic" },
  { tag: [tags.string, tags.special(tags.string)], color: "var(--good)" },
  { tag: [tags.number, tags.bool, tags.null, tags.atom], color: "var(--warn)" },
  { tag: [tags.keyword, tags.definitionKeyword, tags.operatorKeyword], color: "var(--brand)" },
  { tag: [tags.variableName, tags.special(tags.variableName)], color: "var(--warn)" },
]);

const KEYWORDS = /^(?:if|then|elif|else|end|as|def|reduce|foreach|try|catch|and|or|not|label|import|include)\b/;

const jq = StreamLanguage.define({
  token(stream) {
    if (stream.eatSpace()) return null;
    if (stream.match(/^#.*/)) return "comment";
    if (stream.match(/^"(?:[^"\\]|\\.)*"?/)) return "string";
    if (stream.match(/^\d+(?:\.\d+)?/)) return "number";
    if (stream.match(/^\$\w+/)) return "variableName";
    if (stream.match(/^\.\w+/)) return null;
    if (stream.match(/^(?:true|false|null)\b/)) return "atom";
    if (stream.match(KEYWORDS)) return "keyword";
    if (!stream.match(/^\w+/)) stream.next();
    return null;
  },
});

const template = StreamLanguage.define({
  token(stream) {
    if (stream.match(/^\{[{%#].*?(?:[}%#]\}|$)/)) return "keyword";
    stream.next();
    stream.eatWhile(/[^{]/);
    return null;
  },
});

/** What the values that a step gets have at a path such as `.steps.order.`. */
function completeData(scope, isTemplate) {
  const pattern = isTemplate ? /(?:^|[^\w.])((?:\w+\.)*)(\w*)$/ : /((?:\.\w+)*)\.(\w*)$/;
  return (context) => {
    const line = context.state.doc.lineAt(context.pos);
    const before = line.text.slice(0, context.pos - line.from);
    if (isTemplate && !/\{[{%][^}]*$/.test(before)) return null;
    const match = before.match(pattern);
    if (!match || (match[0] === "" && !context.explicit)) return null;
    let value = scope.current;
    for (const key of match[1].split(".").filter(Boolean)) value = value?.[key];
    if (!value || typeof value !== "object" || Array.isArray(value)) return null;
    const options = Object.entries(value).map(([label, item]) => ({
      label,
      type: "property",
      detail: Array.isArray(item) ? "list" : typeof item === "object" ? "" : JSON.stringify(item)?.slice(0, 40),
    }));
    return { from: context.pos - match[2].length, options, validFor: /^\w*$/ };
  };
}

function language(kind, schema, scope) {
  if (kind === "graphql") return [graphql(schema), autocompletion()];
  if (kind === "sql") return [sql({ dialect: PostgreSQL }), autocompletion()];
  const isTemplate = kind === "template";
  return [isTemplate ? template : jq, autocompletion({ override: [completeData(scope, isTemplate)] })];
}

/** `data`: what the code can use, to complete it. */
export function Code({ kind, value, onChange, label, placeholder = "", schema, data }) {
  const host = useRef(null);
  const view = useRef(null);
  const syntax = useRef(new Compartment());
  const scope = useRef(data);
  const change = useRef(onChange);
  scope.current = data;
  change.current = onChange;

  // biome-ignore lint/correctness/useExhaustiveDependencies: made once; the effects below keep it up to date
  useEffect(() => {
    const root = host.current.shadowRoot ?? host.current.attachShadow({ mode: "open" });
    const attributes = { "aria-label": label, "aria-multiline": "true" };
    const editor = new EditorView({
      root,
      parent: root,
      state: EditorState.create({
        doc: value,
        extensions: [
          history(),
          drawSelection(),
          bracketMatching(),
          closeBrackets(),
          EditorView.lineWrapping,
          EditorView.contentAttributes.of(attributes),
          syntax.current.of(language(kind, schema, scope)),
          syntaxHighlighting(colours),
          placeholderText(placeholder),
          keymap.of([...closeBracketsKeymap, ...completionKeymap, ...historyKeymap, ...defaultKeymap]),
          theme,
          EditorView.updateListener.of((update) => {
            if (update.docChanged) change.current(update.state.doc.toString());
          }),
        ],
      }),
    });
    view.current = editor;
    return () => editor.destroy();
  }, []);

  useEffect(() => {
    view.current.dispatch({ effects: syntax.current.reconfigure(language(kind, schema, scope)) });
  }, [kind, schema]);

  useEffect(() => {
    const doc = view.current.state.doc;
    if (doc.toString() !== value) view.current.dispatch({ changes: { from: 0, to: doc.length, insert: value } });
  }, [value]);

  return <div ref={host} className="code" />;
}
