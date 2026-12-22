// The client's one highlighter: CodeMirror's grammars and one colour style, which the editor
// draws as it is typed in and which colours code the page draws without an editor. Each
// language's grammar is a module of its own, loaded the first time code in it is shown.
import { ensureSyntaxTree, HighlightStyle, LanguageDescription } from "@codemirror/language";
import { EditorState } from "@codemirror/state";
import { languages } from "@codemirror/language-data";
import { highlightTree, tagHighlighter, tags } from "@lezer/highlight";

// The colour style: each row's tags drawn in the page's colour token named beside it, which
// keeps its contrast on every ground code is drawn on. A run two rows take is drawn by the
// later, as in a stylesheet; a tag a row names more closely than another takes that row.
const rows = [
  ["ink-2", [tags.variableName]],
  ["ink-muted", [tags.comment]],
  ["accent", [tags.keyword, tags.name, tags.atom]],
  ["caution", [tags.number, tags.bool, tags.null]],
  ["good", [tags.string]],
  ["info", [tags.labelName, tags.macroName, tags.function(tags.variableName), tags.function(tags.propertyName)]],
  ["warn", [tags.regexp]],
  ["bad", [tags.invalid]],
];
export const tones = rows.map(([tone]) => tone);
export const style = HighlightStyle.define(rows.map(([tone, tag]) => ({ tag, color: `var(--sk-${tone})` })));
// Lezer joins the classes a run inherits with spaces. Give each row one letter so
// finding the last matching row needs neither splitting nor parsing that list.
const first = "A".charCodeAt(0);
const toned = tagHighlighter(rows.map(([, tag], at) => ({ tag, class: String.fromCharCode(first + at) })));

function tone(classes) {
  let last = classes.charCodeAt(0);
  for (let i = 2; i < classes.length; i += 2) last = Math.max(last, classes.charCodeAt(i));
  return last - first;
}

// What is drawn under code, as the editor's theme writes it: each a ground every token colour
// above keeps its contrast on. The page's code blocks take the same selection.
export const grounds = {
  // As closely named as CodeMirror's own rule for a focused editor, which it must outweigh.
  "&.cm-focused > .cm-scroller > .cm-selectionLayer .cm-selectionBackground, .cm-selectionBackground, .cm-content ::selection": {
    backgroundColor: "var(--sk-accent-dim)",
  },
  ".cm-searchMatch": { backgroundColor: "var(--sk-warn-dim)" },
  ".cm-searchMatch.cm-searchMatch-selected": { outline: "1px solid var(--sk-warn-mark)" },
  ".cm-selectionMatch": { backgroundColor: "var(--sk-info-dim)" },
  "&.cm-focused .cm-matchingBracket": { backgroundColor: "var(--sk-good-dim)" },
  "&.cm-focused .cm-nonmatchingBracket": { backgroundColor: "var(--sk-removed-bg)" },
};

// The grammar `word` names: a file by its name where `file`, else a language by its name or
// alias, or by the extension a file in it takes, as a fence names one; an extension in any
// case. None where CodeMirror has none.
const found = new Map();
export function described(word, file) {
  const key = `${file}:${word}`;
  if (!found.has(key)) {
    const named = file ? null : LanguageDescription.matchLanguageName(languages, word, false);
    const name = (file ? word : `.${word}`).replace(/\.[^.]+$/, (extension) => extension.toLowerCase());
    found.set(key, named ?? LanguageDescription.matchFilename(languages, name));
  }
  return found.get(key);
}

// An append can recolour earlier lines. Skip only unchanged syntax in the same
// context: ancestor types affect inherited tags, and per-node props can mount a
// different grammar. Lezer shares whole subtrees but may repack even a leading
// comment into a fresh TreeBuffer.
function shared(before, after) {
  if (before === after) return after.length;
  if (before.buffer || after.buffer) {
    if (!before.buffer || !after.buffer || before.set !== after.set ||
        before.length !== after.length || before.buffer.length !== after.buffer.length) return 0;
    return before.buffer.every((v, i) => v === after.buffer[i]) ? after.length : 0;
  }
  if (before.type !== after.type || before.propValues.length || after.propValues.length) return 0;
  let end = 0;
  for (let i = 0; i < after.children.length; i++) {
    const at = after.positions[i];
    if (before.positions[i] !== at) return end;
    const a = before.children[i], b = after.children[i];
    const same = shared(a, b);
    end = at + same;
    if (same !== a.length || same !== b.length) return end;
  }
  return before.children.length === after.children.length ? Math.min(before.length, after.length) : end;
}

// How many whole lines remain coloured, then triples relative to the rest of the
// text: a run's start and end in UTF-16 units, and its tone's place in `tones`.
function colours(tree, start = 0, keep = 0) {
  const out = [keep];
  highlightTree(tree, toned, (from, to, classes) => {
    out.push(from - start, to - start, tone(classes));
  }, start);
  return out;
}

export function runs(text, { language }, block) {
  if (!block) return colours(language.parser.parse(text));

  // On failure the page falls back to plain text, invalidating all prior colours.
  const previous = block.tree;
  block.tree = null;
  const append = previous && text.startsWith(block.text);
  // Preserve the exact text (and thus UTF-16 offsets), including a CR in CRLF.
  const from = block.text?.length;
  const state = append
    ? block.state.update({ changes: { from, insert: text.slice(from) } }).state
    : EditorState.create({ doc: text, extensions: [language, EditorState.lineSeparator.of("\n")] });
  const tree = ensureSyntaxTree(state, text.length, Infinity) ?? language.parser.parse(text);
  const line = state.doc.lineAt(append ? shared(previous, tree) : 0);
  const out = colours(tree, line.from, line.number - 1);
  block.text = text;
  block.state = state;
  block.tree = tree;
  return out;
}
