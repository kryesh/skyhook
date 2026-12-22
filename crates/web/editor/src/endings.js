// CodeMirror stores each break in one position. Keep a parallel Text with one
// character per break. Only CRLF is a newline here, so its line count gives
// the extra UTF-16 units in any prefix without walking all the mixed endings.
import { invertedEffects } from "@codemirror/commands";
import { Annotation, ChangeSet, EditorState, StateEffect, StateField, Text, Transaction } from "@codemirror/state";

const code = { "\n": "L", "\r": "R", "\r\n": "\n" };
const ending = Object.fromEntries(Object.entries(code).map(([end, key]) => [key, end]));

function read(text, previous = Text.empty) {
  const added = (text.match(/\r\n?|\n/g) ?? []).map(end => code[end]).join("");
  const breaks = previous.append(Text.of(added.split("\n")));
  return { breaks, usual: breaks.sliceString(0, 1) || "L", restart: true };
}

export const loaded = Annotation.define();
const restore = StateEffect.define();
const endings = StateField.define({
  create: () => read(""),
  update(held, tr) {
    const load = tr.annotation(loaded);
    if (load) return read(load.insert, load.from ? held.breaks : undefined);
    if (!tr.docChanged) return held;

    // Grouped deletions undo in reverse order. A peer update can move the
    // insertions, but never changes the sequence of breaks being restored.
    let undo;
    for (const effect of tr.effects) if (effect.is(restore)) {
      undo = undo ? undo.compose(effect.value) : effect.value;
    }
    let restored = "";
    undo?.iterChanges((a, b, c, d, insert) => { restored += insert.toString(); });
    const changes = [];
    const doc = tr.startState.doc;
    const { usual, breaks } = held;
    tr.changes.iterChanges((from, to, a, b, insert) => {
      const count = insert.lines - 1;
      if (!count && from === to) return;
      from = doc.lineAt(from).number - 1;
      to = doc.lineAt(to).number - 1;
      if (!count && from === to) return;
      changes.push({ from, to, insert: undo ? restored.slice(0, count) : usual.repeat(count) });
      restored = restored.slice(count);
    });
    const restart = tr.isUserEvent("undo") || tr.isUserEvent("redo");
    if (!changes.length) return { usual, breaks, restart };
    const change = ChangeSet.of(changes, breaks.length);
    return { usual, restart, breaks: change.apply(breaks), inverse: change.invert(breaks) };
  },
  provide: field => invertedEffects.of(tr => {
    const inverse = tr.docChanged && tr.state.field(field).inverse;
    return inverse ? [restore.of(inverse)] : [];
  }),
});

export function lineEndings(text) {
  // Composition continuations join the last undo event even across isolateHistory.
  // Start afresh after a load or history navigation: the previous undo event
  // can refer to another version of the file.
  const restart = EditorState.transactionFilter.of(tr =>
    tr.annotation(Transaction.userEvent) === "input.type.compose" && tr.startState.field(endings).restart
      ? [{ userEvent: "input.type.compose.start" }, tr] : tr);
  return [endings.init(() => read(text)), restart];
}

function contents(state, from, to) {
  const text = state.doc.sliceString(from, to);
  if (!text.includes("\n")) return text;
  const { breaks } = state.field(endings);
  const codes = breaks.sliceString(state.doc.lineAt(from).number - 1, state.doc.lineAt(to).number - 1);
  let index = 0;
  return text.replace(/\n/g, () => ending[codes[index++]]);
}

function units(state, at) {
  const { breaks } = state.field(endings);
  return at + breaks.lineAt(state.doc.lineAt(at).number - 1).number - 1;
}

// Send one replacement even for a multi-selection or undo. Never split a surrogate
// pair across the replacement boundary: the bridge encodes each string separately.
export function edited({ startState, state, changes }, change) {
  if (changes.empty) return change(0, 0, "");
  let from, to, end;
  changes.iterChangedRanges((a, b, _, d) => {
    from ??= a;
    to = b;
    end = d;
  });
  const { doc } = startState;
  if (/[\ud800-\udbff]/.test(doc.sliceString(from - 1, from))) from--;
  if (/[\udc00-\udfff]/.test(doc.sliceString(to, to + 1))) {
    to++;
    end++;
  }
  const start = units(startState, from);
  change(start, from === to ? 0 : units(startState, to) - start, contents(state, from, end));
}
