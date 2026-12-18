// CodeMirror stores every line break as one position. Use the file's first ending for
// new breaks, tracking only the exceptions in mixed files as the document changes.
import { invertedEffects } from "@codemirror/commands";
import { Annotation, MapMode, RangeSet, RangeValue, StateEffect, StateField } from "@codemirror/state";

class Ending extends RangeValue {
  constructor(text) {
    super();
    this.text = text;
    // Stick to the break just after this position, disappearing with it.
    this.startSide = this.endSide = 1;
    this.mapMode = MapMode.TrackAfter;
  }
}

function read(text, offset = 0, previous) {
  let usual = previous?.usual;
  const add = [];
  for (const match of text.matchAll(/\r\n?|\n/g)) {
    const end = match[0];
    usual ??= end;
    if (end !== usual) add.push(new Ending(end).range(match.index + offset));
    offset -= end.length - 1;
  }
  const held = previous?.others ?? RangeSet.empty;
  return { usual, others: held.update({ add }) };
}

export const loaded = Annotation.define();
const restore = StateEffect.define({
  map(range, changes) {
    const at = changes.mapPos(range.from, 1, MapMode.TrackAfter);
    return at == null ? undefined : range.value.range(at);
  },
});
const endings = StateField.define({
  create: () => read(""),
  update(held, tr) {
    const load = tr.annotation(loaded);
    if (load) return read(load.insert, load.from, load.from ? held : undefined);
    if (!tr.docChanged) return held;
    const add = tr.effects.filter((effect) => effect.is(restore)).map((effect) => effect.value);
    const others = held.others.map(tr.changes).update({ add, sort: true });
    return { usual: held.usual, others };
  },
  // Undo restores the breaks themselves. Keep their exceptions with the undo event.
  provide: (field) => invertedEffects.of((tr) => {
    const { others } = tr.startState.field(field);
    const effects = [];
    tr.changes.iterChangedRanges((from, to) => {
      if (from === to) return;
      others.between(from, to - 1, (at, _, end) => effects.push(restore.of(end.range(at))));
    });
    return effects;
  }),
});

export function lineEndings(text) {
  return endings.init(() => read(text));
}

export function contents(state) {
  const { usual = "\n", others } = state.field(endings);
  if (!others.size) return state.doc.sliceString(0, state.doc.length, usual);
  const cursor = others.iter();
  return state.doc.toString().replace(/\n/g, (_, at) => {
    if (!cursor.value || cursor.from !== at) return usual;
    const end = cursor.value.text;
    cursor.next();
    return end;
  });
}
