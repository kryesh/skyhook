const root = /* the assigned root flaw id */;
const scenarios = [];
for (let after = 0; after != null;) {
  const page = (await tool.research_list({record: {kind: "scenario", root}, page: {after, limit: 100}})).unwrap();
  const nodes = (await tool.research_node({ids: page.items.map(({id}) => id)})).unwrap();
  for (const [i, {id, status}] of page.items.entries()) {
    const node = nodes[i];
    scenarios.push({id, status, confidence: node.confidence, severity: node.assessment?.severity, tests: node.tests});
  }
  after = page.next_after;
}
const [flaw] = (await tool.research_node({ids: [root]})).unwrap();
const [previous] = flaw.finding == null ? [null] : (await tool.research_node({ids: [flaw.finding]})).unwrap();
return {scenarios, previous: previous && {id: previous.id, current: previous.current, title: previous.title, summary: previous.body, affected: previous.affected, cause: previous.cause, reproduction: previous.reproduction, fix: previous.fix, not_shown: previous.not_shown}};
