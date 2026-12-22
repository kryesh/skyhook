const map = [/* {title, body, input, in_scope, patterns: ["dir/**", ...]} from the inventory, build and test code first */];
const owned = new Set(), records = [];
for (const c of map) {
  const mine = [];
  for (const pattern of c.patterns) for (const f of (await tool.glob({pattern, path: "."})).unwrap().paths) if (!owned.has(f)) { owned.add(f); mine.push(f); }
  if (mine.length) records.push({kind: "component", title: c.title, body: c.body, input: c.input, in_scope: c.in_scope, files: mine});
}
const components = (await tool.research_upsert({records})).unwrap();
const unassigned = (await tool.glob({pattern: "**/*", path: "."})).unwrap().paths.filter(f => !owned.has(f));
return {components, unassigned: unassigned.length, sample: unassigned.slice(0, 50)};
