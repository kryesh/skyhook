const map = [/* {title, body, in_scope, patterns: ["dir/**", ...], interfaces: [name, ...]} from the inventory, build and test code first */];
const owned = new Set(), records = [];
for (const {patterns = [], interfaces = [], ...component} of map) {
  const files = [];
  for (const pattern of patterns) for (const f of (await tool.glob({pattern, path: "."})).unwrap().paths) if (!owned.has(f)) { owned.add(f); files.push(f); }
  if (files.length || interfaces.length) records.push({kind: "component", ...component, files, interfaces});
}
const components = (await tool.research_upsert({records})).unwrap();
const unassigned = (await tool.glob({pattern: "**/*", path: "."})).unwrap().paths.filter(f => !owned.has(f));
return {components, unassigned: unassigned.length, sample: unassigned.slice(0, 50)};
