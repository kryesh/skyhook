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
const toned = tagHighlighter(rows.map(([, tag], at) => ({ tag, class: String(at) })));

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

// A growing fence keeps just the parser state, not an editor view. Preserve the exact text
// (and thus its UTF-16 offsets), including a CR in a CRLF pair.
function growing(block, text, language) {
  if (block.state && text.startsWith(block.text)) {
    const from = block.text.length;
    block.state = block.state.update({ changes: { from, insert: text.slice(from) } }).state;
  } else {
    block.state = EditorState.create({ doc: text, extensions: [language, EditorState.lineSeparator.of("\n")] });
  }
  block.text = text;
  return ensureSyntaxTree(block.state, text.length, Infinity);
}

// The runs of `text` its grammar colours, as triples of where each starts and ends, in
// UTF-16 units, and its tone's place in `tones`.
export function runs(text, { language }, block) {
  const tree = (block && growing(block, text, language)) ?? language.parser.parse(text);
  const out = [];
  highlightTree(tree, toned, (from, to, classes) => {
    out.push(from, to, Math.max(...classes.split(" ").map(Number)));
  });
  return Uint32Array.from(out);
}
