// The editor the client loads on first use: CodeMirror, and what mounts it in a shadow root
// of its own, whose styles CodeMirror adopts rather than writes into the page. Its text is
// coloured by the client's one highlighter.
import { syntaxHighlighting } from "@codemirror/language";
import { Compartment, EditorState, RangeSet, StateEffect, StateField, Transaction } from "@codemirror/state";
import { GutterMarker, gutter } from "@codemirror/view";
import { EditorView, basicSetup } from "codemirror";
import { contents, lineEndings, loaded } from "./endings.js";
import { described, grounds, style } from "./highlight.js";

export { EditorState, EditorView, basicSetup };

// The design's editor, drawn with the page's tokens, which reach into the shadow root as
// inherited custom properties: each line its number, right-aligned in 40px, then the 3px
// column the line's mark takes and its margins; no band on the line the cursor is in, and
// no fold markers.
const theme = EditorView.theme({
  "&": { color: "var(--sk-ink)", backgroundColor: "var(--sk-code)", fontSize: "var(--sk-text-code)" },
  "&.cm-focused": { outline: "none" },
  ".cm-scroller": { fontFamily: "var(--sk-font-mono)", lineHeight: "20px" },
  ".cm-content": { padding: "8px 0", caretColor: "var(--sk-ink)" },
  ".cm-line": { padding: "0 11px 0 0" },
  ".cm-gutters": { backgroundColor: "var(--sk-code)", color: "var(--sk-ink-muted)", border: "none" },
  ".sk-bars": { width: "3px", margin: "0 7px 0 5px" },
  ".sk-bars .cm-gutterElement": { padding: "0" },
  ".sk-bar": { display: "block", width: "3px", height: "100%" },
  ".cm-lineNumbers .cm-gutterElement": { boxSizing: "border-box", minWidth: "40px", padding: "0", textAlign: "right" },
  ".cm-foldGutter": { display: "none !important" },
  ".cm-activeLine, .cm-activeLineGutter": { backgroundColor: "transparent" },
  ".cm-cursor": { borderLeftColor: "var(--sk-ink)" },
  ...grounds,
});

// A line's change bar, in its colour, titled with what the change is.
class Bar extends GutterMarker {
  constructor(colour, title) {
    super();
    this.colour = colour;
    this.title = title;
  }
  eq(other) {
    return other.colour === this.colour && other.title === this.title;
  }
  toDOM() {
    const bar = document.createElement("span");
    bar.className = "sk-bar";
    bar.style.backgroundColor = this.colour;
    bar.title = this.title;
    return bar;
  }
}

// The bars set from outside, kept on their lines as the text is typed.
const marked = StateEffect.define();
const bars = StateField.define({
  create: () => RangeSet.empty,
  update(held, transaction) {
    let next = held.map(transaction.changes);
    for (const effect of transaction.effects) if (effect.is(marked)) next = effect.value;
    return next;
  },
});

// Mount an editor of `text` in `host`; `cursor` is told the line and column of the cursor
// whenever it moves, and `change` the text whenever it is typed: a move of the cursor, and
// a text `set` from outside, send none. A host drawn again in place keeps its shadow root, which the editor mounted
// there before leaves as it is destroyed: the new one mounts in the same root. Read only, nothing can be typed in
// it until `readonly` says otherwise; `end`, where given, is told each time the host is scrolled to within a screen of
// the text's end. The text is in the language `word` names, as `described` reads it, coloured
// once that language has loaded; the handle names the language, where there is one.
export function mount(host, text, cursor, change, readOnly, end, word, file) {
  const root = host.shadowRoot ?? host.attachShadow({ mode: "open" });
  const editable = new Compartment();
  const grammar = new Compartment();
  const description = word == null ? null : described(word, file);
  const writable = (only) => [EditorState.readOnly.of(only), EditorView.editable.of(!only)];
  const tell = (state) => {
    const head = state.selection.main.head;
    const line = state.doc.lineAt(head);
    cursor(line.number, head - line.from + 1);
  };
  const view = new EditorView({
    root,
    parent: root,
    doc: text,
    extensions: [
      basicSetup,
      lineEndings(text),
      theme,
      syntaxHighlighting(style),
      grammar.of([]),
      bars,
      gutter({ class: "sk-bars", markers: (view) => view.state.field(bars) }),
      EditorView.lineWrapping,
      editable.of(writable(readOnly)),
      EditorView.updateListener.of((update) => {
        if (update.transactions.some((tr) => tr.docChanged && !tr.annotation(loaded))) {
          text = contents(update.state);
          change(text);
        }
        if (update.docChanged || update.selectionSet) tell(update.state);
      }),
    ],
  });
  tell(view.state);
  // A grammar that does not load leaves the text plain.
  description?.load().then(
    (support) => view.dispatch({ effects: grammar.reconfigure(support) }),
    () => {},
  );
  const near = () => {
    if (end && host.scrollTop + 2 * host.clientHeight >= host.scrollHeight) end();
  };
  host.addEventListener("scroll", near, { passive: true });
  return {
    language: description?.name,
    // A text that only adds to the end of what is held is appended, as a file read by pages is.
    set(next) {
      if (next === text) return;
      const length = view.state.doc.length;
      const append = next.startsWith(text) && !(text.endsWith("\r") && next[text.length] === "\n");
      const changes = append
        ? { from: length, insert: next.slice(text.length) }
        : { from: 0, to: length, insert: next };
      text = next;
      view.dispatch({ changes, annotations: [loaded.of(changes), Transaction.addToHistory.of(false)] });
    },
    // Bar each `[line, colour, title]` of `marks`, lines counted from 1; a line the text no
    // longer holds is left bare.
    marks(marks) {
      const doc = view.state.doc;
      const ranges = marks
        .filter(([line]) => line >= 1 && line <= doc.lines)
        .map(([line, colour, title]) => new Bar(colour, title).range(doc.line(line).from));
      view.dispatch({ effects: marked.of(RangeSet.of(ranges, true)) });
    },
    // Put the cursor at the start of line `number`, counted from 1, in the middle of the view:
    // false, and nothing moved, where the text does not hold that line.
    line(number) {
      const doc = view.state.doc;
      if (number < 1 || number > doc.lines) return false;
      const at = doc.line(number).from;
      view.dispatch({ selection: { anchor: at }, effects: EditorView.scrollIntoView(at, { y: "center" }) });
      return true;
    },
    // Let typing in, or keep it out, the place read kept.
    readonly(only) {
      view.dispatch({ effects: editable.reconfigure(writable(only)) });
    },
    destroy() {
      host.removeEventListener("scroll", near);
      view.destroy();
    },
  };
}
