// Keep the current finding in view in long sidebars.
document.querySelector(".side [aria-current]")?.scrollIntoView({ block: "nearest" });

// Store each table's filters and sort order in the history entry so Back restores them.
for (const bar of document.querySelectorAll(".filters")) {
  const table = document.getElementById(bar.dataset.table);
  const body = table.tBodies[0];
  const heads = table.tHead.querySelectorAll("th[data-sort]");
  const listed = [...body.rows];
  const rows = listed.filter((row) => !row.matches(".group"));
  const text = bar.querySelector("input");
  const picks = [...bar.querySelectorAll("select")];
  const [count, none, clear] = [".count", ".none", "button"].map((of) => bar.querySelector(of));
  let sort = null;

  const filter = () => {
    const words = text.value.toLowerCase().split(/\s+/).filter(Boolean);
    let shown = 0;
    let group = null;
    for (const row of listed) {
      if (row.matches(".group")) {
        group = row;
        group.hidden = true;
        continue;
      }
      const content = row.textContent.toLowerCase();
      row.hidden =
        !words.every((word) => content.includes(word)) ||
        !picks.every((pick) => !pick.value || row.dataset[pick.name] === pick.value);
      if (!row.hidden) {
        shown++;
        if (group && !sort) group.hidden = false;
      }
    }
    count.textContent = `${shown} of ${rows.length}`;
    none.hidden = shown > 0;
    clear.hidden = !(words.length || sort || picks.some((pick) => pick.value));
    const chosen = { text: text.value, picks: picks.map((pick) => pick.value), sort };
    history.replaceState({ ...history.state, [table.id]: chosen }, "");
  };

  const sortKey = (cell) => {
    if (cell.dataset.key !== undefined) return Number(cell.dataset.key);
    return (cell.querySelector("summary, .title") ?? cell).textContent.trim();
  };

  const setSort = (next) => {
    if (next) {
      const collator = new Intl.Collator(undefined, { numeric: true });
      const compare = (a, b) => (typeof a === "number" ? a - b : collator.compare(a, b));
      const keyed = rows.map((row) => ({ row, key: sortKey(row.cells[next.column]) }));
      keyed.sort((a, b) => next.by * compare(a.key, b.key));
      body.append(...keyed.map(({ row }) => row));
    } else if (sort) {
      body.append(...listed);
    }
    sort = next;
    for (const head of heads) {
      const on = sort?.column === head.cellIndex;
      head.ariaSort = on ? (sort.by > 0 ? "ascending" : "descending") : null;
    }
    filter();
  };

  for (const head of heads) {
    const button = document.createElement("button");
    button.append(...head.childNodes);
    head.append(button);
    button.onclick = () => {
      const first = head.dataset.sort === "down" ? -1 : 1;
      const column = head.cellIndex;
      if (sort?.column !== column) setSort({ column, by: first });
      else setSort(sort.by === first ? { column, by: -first } : null);
    };
  }
  text.oninput = filter;
  picks.forEach((pick) => (pick.onchange = filter));
  clear.onclick = () => {
    text.value = "";
    picks.forEach((pick) => (pick.value = ""));
    setSort(null);
    text.focus();
  };
  const kept = history.state?.[table.id];
  if (kept) {
    text.value = kept.text;
    picks.forEach((pick, at) => (pick.value = kept.picks[at]));
  }
  bar.hidden = false;
  setSort(kept?.sort ?? null);
}
