import { autocompletion } from "@codemirror/autocomplete";
import { defaultKeymap, history, historyKeymap, indentWithTab } from "@codemirror/commands";
import { PostgreSQL, sql } from "@codemirror/lang-sql";
import { bracketMatching, HighlightStyle, syntaxHighlighting } from "@codemirror/language";
import { Compartment, EditorState } from "@codemirror/state";
import {
  EditorView,
  highlightActiveLine,
  highlightActiveLineGutter,
  keymap,
  lineNumbers,
  placeholder,
} from "@codemirror/view";
import { tags } from "@lezer/highlight";
import { forwardRef, useEffect, useImperativeHandle, useRef } from "react";
import type { CatalogView } from "../types";

export interface SqlEditorHandle {
  insertAtCursor: (text: string) => void;
  getSelection: () => { from: number; to: number };
  focus: () => void;
}

interface SqlEditorProps {
  value: string;
  onChange: (next: string) => void;
  onRun: (forceAll?: boolean) => void;
  onSelectionChange?: (sel: { from: number; to: number }) => void;
  catalog: CatalogView | null;
}

const briskHighlightStyle = HighlightStyle.define([
  { tag: [tags.keyword, tags.operatorKeyword, tags.controlKeyword], color: "var(--syn-kw)", fontWeight: "700" },
  { tag: [tags.function(tags.variableName), tags.standard(tags.name)], color: "var(--syn-fn)", fontWeight: "600" },
  { tag: [tags.string, tags.special(tags.string)], color: "var(--syn-str)" },
  { tag: [tags.number, tags.integer, tags.float, tags.bool], color: "var(--syn-num)", fontWeight: "600" },
  { tag: [tags.comment, tags.lineComment, tags.blockComment], color: "var(--syn-com)", fontStyle: "italic" },
  { tag: [tags.typeName], color: "var(--syn-op)", fontWeight: "600" },
]);

function buildSqlSchema(catalog: CatalogView | null): Record<string, string[]> {
  const schema: Record<string, string[]> = {};
  if (!catalog) return schema;
  for (const t of catalog.tables) {
    const fq = t.namespace && !t.name.includes(".") ? `${t.namespace}.${t.name}` : t.name;
    const cols = t.schema_fields.map((f) => f.name);
    schema[t.name] = cols;
    if (fq !== t.name) schema[fq] = cols;
  }
  for (const [cat, members] of Object.entries(catalog.catalogs || {})) {
    for (const m of members) {
      const fq = m.includes(".") ? m : `${cat}.${m}`;
      if (!schema[fq]) schema[fq] = [];
    }
  }
  return schema;
}

export const SqlEditor = forwardRef<SqlEditorHandle, SqlEditorProps>(function SqlEditor(
  { value, onChange, onRun, onSelectionChange, catalog },
  ref,
) {
  const hostRef = useRef<HTMLDivElement | null>(null);
  const viewRef = useRef<EditorView | null>(null);
  const sqlCompartmentRef = useRef(new Compartment());
  const onChangeRef = useRef(onChange);
  const onRunRef = useRef(onRun);
  const onSelectionChangeRef = useRef(onSelectionChange);

  onChangeRef.current = onChange;
  onRunRef.current = onRun;
  onSelectionChangeRef.current = onSelectionChange;

  useImperativeHandle(
    ref,
    () => ({
      insertAtCursor(text: string) {
        const view = viewRef.current;
        if (!view) return;
        const { from, to } = view.state.selection.main;
        view.dispatch({
          changes: { from, to, insert: text },
          selection: { anchor: from + text.length },
        });
        view.focus();
      },
      getSelection() {
        const view = viewRef.current;
        if (!view) return { from: 0, to: 0 };
        const { from, to } = view.state.selection.main;
        return { from, to };
      },
      focus() {
        viewRef.current?.focus();
      },
    }),
    [],
  );

  useEffect(() => {
    if (!hostRef.current) return;
    const runBinding = keymap.of([
      {
        key: "Mod-Enter",
        run: () => {
          onRunRef.current(false);
          return true;
        },
      },
      {
        key: "Mod-Shift-Enter",
        run: () => {
          onRunRef.current(true);
          return true;
        },
      },
    ]);

    const state = EditorState.create({
      doc: value,
      extensions: [
        lineNumbers(),
        highlightActiveLineGutter(),
        highlightActiveLine(),
        history(),
        bracketMatching(),
        autocompletion({ activateOnTyping: true }),
        syntaxHighlighting(briskHighlightStyle),
        sqlCompartmentRef.current.of(
          sql({
            dialect: PostgreSQL,
            upperCaseKeywords: true,
            schema: buildSqlSchema(catalog),
          }),
        ),
        runBinding,
        keymap.of([...defaultKeymap, ...historyKeymap, indentWithTab]),
        placeholder("Write SQL... (Cmd/Ctrl+Enter runs selection or statement; Shift+Cmd/Ctrl+Enter runs all)"),
        EditorView.updateListener.of((update) => {
          if (update.docChanged) {
            onChangeRef.current(update.state.doc.toString());
          }
          if (update.selectionSet || update.docChanged) {
            const { from, to } = update.state.selection.main;
            onSelectionChangeRef.current?.({ from, to });
          }
        }),
        EditorView.theme({
          "&": { height: "100%" },
          ".cm-scroller": { overflow: "auto", lineHeight: "1.65" },
          ".cm-content": { padding: "12px 0" },
          ".cm-line": { padding: "0 14px" },
        }),
      ],
    });

    const view = new EditorView({ state, parent: hostRef.current });
    viewRef.current = view;
    onSelectionChangeRef.current?.({ from: 0, to: 0 });
    return () => {
      view.destroy();
      viewRef.current = null;
    };
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, []);

  // Keep external programmatic SQL changes in sync without clobbering user typing.
  useEffect(() => {
    const view = viewRef.current;
    if (!view) return;
    const current = view.state.doc.toString();
    if (current !== value) {
      view.dispatch({
        changes: { from: 0, to: current.length, insert: value },
      });
    }
  }, [value]);

  // Refresh autocomplete schema whenever catalog updates.
  useEffect(() => {
    const view = viewRef.current;
    if (!view) return;
    view.dispatch({
      effects: sqlCompartmentRef.current.reconfigure(
        sql({
          dialect: PostgreSQL,
          upperCaseKeywords: true,
          schema: buildSqlSchema(catalog),
        }),
      ),
    });
  }, [catalog]);

  return <div ref={hostRef} id="sql-input" className="h-full w-full overflow-hidden" />;
});
