const root = /* the assigned root flaw id */;
const scenarios = [];
for (let after = 0; after != null;) {
  const page = (await tool.research_list({record: {kind: "scenario", root}, page: {after, limit: 100}})).unwrap();
  const nodes = (await tool.research_node({ids: page.items.map(({id}) => id)})).unwrap();
  for (const [i, {id, status}] of page.items.entries()) {
    const node = nodes[i];
    const test = node.tests.find(t => t.id === node.settling_test);
    scenarios.push({id, status, confidence: node.confidence, severity: node.assessment?.severity, test: test && {id: test.id, result: test.result, artifacts: test.artifacts}});
  }
  after = page.next_after;
}
const [flaw] = (await tool.research_node({ids: [root]})).unwrap();
const [previous] = flaw.finding == null ? [null] : (await tool.research_node({ids: [flaw.finding]})).unwrap();
return {scenarios, previous: previous && {id: previous.id, current: previous.current, title: previous.title, body: previous.body}};
