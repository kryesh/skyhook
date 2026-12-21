-- The trigrams of every text a search reads of each live node and of the nodes merged into it,
-- folded to one case: its words under twice the node's id, its sites (locations, a component's
-- files) under the id after. A search reads only the nodes, and of each only the part, holding
-- the trigrams its arguments require. The text itself is kept nowhere but where it is recorded.
CREATE VIRTUAL TABLE search_text USING fts5(
    text, content='', contentless_delete=1, detail=none, tokenize='trigram case_sensitive 1'
);
-- Each write adds a segment and a search looks each trigram up in every one. The index's own
-- schedule merges them in bursts that a commit then waits for; the write merges a few pages
-- each time instead.
INSERT INTO search_text(search_text,rank) VALUES ('automerge',0);
