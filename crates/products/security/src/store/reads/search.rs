//! Live nodes found by their own text and code locations, a merged node's counted toward the
//! node it was merged into.
//!
//! The matching reads a node's every text, so a search reads as few of them as it can tell
//! apart: `search_text` holds the trigrams of each live node's words and of its sites, kept
//! by [`reindex`] as writes change them, and a search whose arguments require trigrams reads
//! only the nodes, and of each only the part, holding them. The index only narrows: the
//! matching decides every hit.

use std::{borrow::Cow, fmt, ops::ControlFlow, sync::LazyLock};

use ignore::overrides::{Override, OverrideBuilder};
use regex::{Regex, RegexBuilder};
use schemars::JsonSchema;
use serde::Serialize;
use serde_with::SerializeDisplay;
use skyhook::db::{Cells, enum_column, params};
use skyhook_base::enums::NamedEnum;
use skyhook_worker::op::REGEX_SIZE_LIMIT;

use super::{
    super::*,
    list::summary,
    narrow::{self, Needs},
};

/// The hits a found node lists; it counts the rest.
const HITS: usize = 5;

/// Maximum keys per lookup, not a limit on results.
const BATCH: usize = 1024;

/// The parts of a node's texts, each indexed as a row of its own, the first under twice the
/// node's id and the second after it: its words (title, body, notes, a component's
/// interfaces) and its sites (each location as displayed, a component's files). A line lies
/// in one text, so a part lacking what a pattern needs holds no line it matches.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(in crate::store) enum SearchParts {
    Words = 1,
    Sites = 2,
    Both = 3,
}

impl SearchParts {
    pub(in crate::store) fn include(&mut self, parts: Self) {
        if *self != parts {
            *self = Self::Both;
        }
    }

    fn rows(self, node: NodeId) -> impl Iterator<Item = i64> {
        (0..2)
            .filter(move |part| self as i64 & (1 << part) != 0)
            .map(move |part| 2 * node.0 + part)
    }
}

/// A search its arguments cannot make.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub(crate) enum SearchError {
    #[error("search by at least one of `pattern`, `file` and `function`")]
    Unfiltered,
    #[error("`line` is a line of a `file`: give the file")]
    LineWithoutFile,
    #[error("`{0}` is not a regular expression this search compiles")]
    Regex(&'static str),
    #[error("`file` is not a glob")]
    Glob,
}

/// Text matching `pattern` and a code location in `site`, on live nodes of `kinds`.
pub(crate) struct Search {
    pattern: Option<Regex>,
    site: Option<Site>,
    kinds: Vec<NodeKind>,
    /// The index query a part of every node this finds matches, when its arguments require
    /// any trigram, and whether that part is its sites: where a site's location or file lies.
    narrow: Option<(String, bool)>,
}

/// A code location in a file matching `file`, in a function matching `function`.
struct Site {
    file: Option<FileSite>,
    function: Option<Regex>,
}

/// A file matching `glob`, at a range holding `line`.
struct FileSite {
    glob: Override,
    line: Option<u32>,
}

fn regex(argument: &'static str, pattern: &str) -> std::result::Result<Regex, SearchError> {
    RegexBuilder::new(pattern)
        .size_limit(REGEX_SIZE_LIMIT)
        .dfa_size_limit(REGEX_SIZE_LIMIT)
        .build()
        .map_err(|_| SearchError::Regex(argument))
}

impl Search {
    /// A search by any of `pattern`, the `file` glob with a `line` in it and `function`, at
    /// least one given.
    pub(crate) fn new(
        pattern: Option<&str>,
        file: Option<&str>,
        line: Option<u32>,
        function: Option<&str>,
        kinds: Vec<NodeKind>,
    ) -> std::result::Result<Self, SearchError> {
        // A found node holds a location or file in the site, displayed with its file and
        // function whole, and a line the pattern matches, in any of its texts.
        let site = [file.map(narrow::glob), function.map(narrow::pattern)];
        let site = site
            .into_iter()
            .flatten()
            .fold(Needs::default(), Needs::and);
        let narrow = match site.query() {
            Some(query) => Some((query, true)),
            None => (pattern.map(narrow::pattern))
                .and_then(Needs::query)
                .map(|query| (query, false)),
        };
        let file = match (file, line) {
            (None, Some(_)) => return Err(SearchError::LineWithoutFile),
            (None, None) => None,
            (Some(glob), line) => {
                let mut builder = OverrideBuilder::new("");
                builder.add(glob).map_err(|_| SearchError::Glob)?;
                let glob = builder.build().map_err(|_| SearchError::Glob)?;
                Some(FileSite { glob, line })
            }
        };
        let function = function
            .map(|pattern| regex("function", pattern))
            .transpose()?;
        let site = (file.is_some() || function.is_some()).then_some(Site { file, function });
        let pattern = pattern
            .map(|pattern| regex("pattern", pattern))
            .transpose()?;
        if pattern.is_none() && site.is_none() {
            return Err(SearchError::Unfiltered);
        }
        Ok(Self {
            pattern,
            site,
            kinds,
            narrow,
        })
    }
}

impl Site {
    /// Only a file glob alone can match a component file.
    fn files(&self) -> Option<&Override> {
        let site = self.file.as_ref()?;
        (site.line.is_none() && self.function.is_none()).then_some(&site.glob)
    }

    fn line(&self) -> Option<u32> {
        self.file.as_ref().and_then(|site| site.line)
    }

    /// A code location lies in the site when it matches each of its parts.
    fn code(&self, location: &Location) -> bool {
        let Location::Code(code) = location else {
            return false;
        };
        let file = self.file.as_ref().is_none_or(|site| {
            site.glob.matched(code.file.as_str(), false).is_whitelist()
                && (site.line).is_none_or(|line| (code.start_line..=code.end_line).contains(&line))
        });
        let function = self.function.as_ref().is_none_or(|function| {
            (code.function.as_ref()).is_some_and(|name| function.is_match(name.as_str()))
        });
        file && function
    }
}

/// Which of a node's texts or locations a row holds.
#[derive(Clone, Copy, Debug, PartialEq, Eq, NamedEnum)]
#[serde(rename_all = "snake_case")]
enum Field {
    Head,
    Step,
    Evidence,
    Access,
    Accessed,
    Location,
    File,
    Interface,
}

/// Where on a node a hit lies.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Within {
    Title,
    Body,
    Step(i64),
    Evidence(EvidenceId),
    /// A path's access of a state.
    Access(Access, StateId),
    /// A state's access by a path.
    Accessed(Access, PathId),
    /// A premise's, flaw's or input state's own location.
    Location,
    File,
    Interface,
}

/// Where a hit lies: on the found node, or on a node merged into it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, SerializeDisplay)]
pub(crate) struct Place {
    merged: Option<NodeId>,
    within: Within,
}

impl fmt::Display for Place {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if let Some(merged) = self.merged {
            write!(f, "merged {merged} ")?;
        }
        match self.within {
            Within::Title => f.write_str("title"),
            Within::Body => f.write_str("body"),
            Within::Step(position) => write!(f, "step {position}"),
            Within::Evidence(id) => write!(f, "evidence {id}"),
            Within::Access(access, state) => write!(f, "{access} of state {state}"),
            Within::Accessed(access, path) => write!(f, "{access} by path {path}"),
            Within::Location => f.write_str("location"),
            Within::File => f.write_str("file"),
            Within::Interface => f.write_str("interface"),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, JsonSchema)]
pub(crate) struct Hit {
    #[serde(rename = "in")]
    #[schemars(with = "String")]
    pub(crate) place: Place,
    pub(crate) text: String,
}

/// A live node a search found, with the first of its hits.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, JsonSchema)]
pub(crate) struct Found {
    #[serde(flatten)]
    pub(crate) node: NodeSummary,
    pub(crate) kind: NodeKind,
    pub(crate) hits: Vec<Hit>,
    /// Hits beyond those listed.
    #[serde(skip_serializing_if = "is_zero")]
    #[schemars(transform = skyhook_tools::schema::Absence::Zero)]
    pub(crate) more: usize,
}

const fn is_zero(count: &usize) -> bool {
    *count == 0
}

impl Keyed for Found {
    fn key(&self) -> i64 {
        self.node.key()
    }
}

/// The live nodes of the kinds in `?2` after `?1`, in id order: seek from the cursor rather
/// than sort the union of the kind indexes before the first page can be matched.
const LIVE: &str = "SELECT id,NULL FROM node WHERE id>?1 AND merged_into IS NULL AND \
    +kind IN (SELECT value FROM json_each(?2)) ORDER BY id";

/// Those of them with a part holding what the index query `?3` asks, each with that part
/// (0 its words, 1 its sites; only its sites when `?4`), a node's parts together: in id
/// order, which is the order the index lists its matches in. The join keeps a row the index
/// should not hold from being read as a live node.
const NARROWED: &str = "SELECT n.id,s.rowid&1 FROM search_text s CROSS JOIN node n ON \
     n.id=s.rowid>>1 WHERE search_text MATCH ?3 AND s.rowid>2*?1+1 AND (s.rowid&1 OR NOT ?4) \
     AND n.merged_into IS NULL AND n.kind IN (SELECT value FROM json_each(?2)) ORDER BY s.rowid";

/// `?1` is one batch of ids, each four times itself plus the parts to read of it
/// ([`SearchParts`]). Keep the position of each in the batch even for fields on a merged
/// node. Drive each lookup from those keys, never from the whole field table. A site alone
/// needs neither words (`?2`) nor a location but in code, at its line `?4` if it names one; a
/// component's files (`?3`) only a pattern or a file glob alone can match.
///
/// Rows sharing a place come in the order of the one index each lookup can use, which is the
/// order their hits are listed in: an access's locations by id, a component's files and
/// interfaces by the event giving them, then by name.
static SEARCHED: LazyLock<String> = LazyLock::new(|| {
    format!(
        "WITH n(slot,id,kind,words,sites) AS MATERIALIZED (\
           SELECT j.key,n.id,n.kind,?2 AND j.value&1,j.value&2 FROM json_each(?1) j CROSS JOIN node n \
             ON n.id=j.value>>2 WHERE n.merged_into IS NULL UNION ALL \
           SELECT j.key,m.id,m.kind,?2 AND j.value&1,j.value&2 FROM json_each(?1) j CROSS JOIN node m \
             ON m.merged_into=j.value>>2),\
         f(slot,id,field,number,access,text,body,at) AS (\
           SELECT n.slot,n.id,'head',NULL,NULL,h.title,b.body,NULL FROM n CROSS JOIN node h \
             ON h.id=n.id CROSS JOIN node_body b ON b.node=n.id WHERE n.words UNION ALL \
           SELECT n.slot,n.id,'step',s.position,NULL,iif(n.words,s.note,NULL),NULL,\
             iif(n.sites,s.location,NULL) FROM n CROSS JOIN path_step s ON s.path=n.id WHERE \
             n.kind='path' UNION ALL \
           SELECT n.slot,n.id,'evidence',e.id,NULL,iif(n.words,e.note,NULL),NULL,\
             iif(n.sites,e.location,NULL) FROM n CROSS JOIN evidence e ON e.node=n.id UNION ALL \
           SELECT n.slot,n.id,'access',a.state,a.access,NULL,NULL,a.location FROM n CROSS JOIN \
             path_state a ON a.path=n.id WHERE n.kind='path' AND n.sites UNION ALL \
           SELECT n.slot,n.id,'accessed',a.path,a.access,NULL,NULL,a.location FROM n CROSS JOIN \
             path_state a ON a.state=n.id WHERE n.kind='state' AND n.sites UNION ALL \
           SELECT n.slot,n.id,'location',NULL,NULL,NULL,NULL,i.location FROM n CROSS JOIN \
             input_state i ON i.state=n.id WHERE n.kind='state' AND n.sites UNION ALL \
           SELECT n.slot,n.id,'location',NULL,NULL,NULL,NULL,p.location FROM n CROSS JOIN \
             premise p ON p.node=n.id WHERE n.kind='premise' AND n.sites UNION ALL \
           SELECT n.slot,n.id,'location',NULL,NULL,NULL,NULL,x.location FROM n CROSS JOIN \
             flaw x ON x.node=n.id WHERE n.kind='flaw' AND n.sites UNION ALL \
           SELECT n.slot,n.id,'file',NULL,NULL,c.file,NULL,NULL FROM n CROSS JOIN component_file c \
             ON c.component=n.id WHERE n.kind='component' AND ?3 AND n.sites UNION ALL \
           SELECT n.slot,n.id,'interface',NULL,NULL,c.interface,NULL,NULL FROM n CROSS JOIN \
             component_interface c ON c.component=n.id WHERE n.kind='component' AND n.words) \
         SELECT f.slot,f.id,f.field,f.number,f.access,f.text,f.body,{LOCATION_COLUMNS} FROM f{} WHERE f.text IS NOT NULL OR (?2 AND f.at IS NOT \
         NULL) OR ?4 BETWEEN lc.start_line AND lc.end_line OR (?4 IS NULL AND lc.location IS NOT \
         NULL)",
        location_joins("f.at")
    )
});

/// A text a search reads of a node: words of its own, or a location, searched as displayed.
enum Searched<'a> {
    Words(&'a str),
    At(&'a Location),
}

/// Every text of the parts given of the live nodes in `ids` and of the nodes merged into them
/// that a search can match, each with its node's position in `ids` and its place on it: what
/// the matching reads and what the index holds. A search that cannot match a text leaves it
/// unread: one by site alone the `words` and the locations outside code or off its `line`,
/// one no component's `files` can match those.
fn searched(
    db: &Db,
    ids: &[(NodeId, SearchParts)],
    (words, files, line): (bool, bool, Option<u32>),
    mut each: impl FnMut(usize, Place, Searched<'_>),
) -> Result<()> {
    let keys: Vec<i64> = ids
        .iter()
        .map(|(node, parts)| node.0 << 2 | *parts as i64)
        .collect();
    let params = params![json_list(&keys)?, words, files, line];
    db.scan(SEARCHED.as_str(), params, |row| -> Result<_> {
        let slot = row.get::<i64>(0)? as usize;
        let source = NodeId(row.get(1)?);
        let merged = (source != ids[slot].0).then_some(source);
        let place = |within| Place { merged, within };
        let within = match enum_column::<Field>(row, 2)? {
            Field::Head => {
                each(slot, place(Within::Title), Searched::Words(row.get_str(5)?));
                each(slot, place(Within::Body), Searched::Words(row.get_str(6)?));
                return Ok(ControlFlow::Continue(()));
            }
            Field::Step => Within::Step(row.get(3)?),
            Field::Evidence => Within::Evidence(EvidenceId(row.get(3)?)),
            Field::Access => Within::Access(enum_column(row, 4)?, StateId(row.get(3)?)),
            Field::Accessed => Within::Accessed(enum_column(row, 4)?, PathId(row.get(3)?)),
            Field::Location => Within::Location,
            Field::File => Within::File,
            Field::Interface => Within::Interface,
        };
        if !row.null(5) {
            each(slot, place(within), Searched::Words(row.get_str(5)?));
        }
        if let Some(location) = any_location(&mut Cells::from(row, 7))? {
            each(slot, place(within), Searched::At(&location));
        }
        Ok(ControlFlow::Continue(()))
    })
}

/// Replace the affected parts, leaving the others in place. A node merged away now holds
/// neither part. Appending to an existing row id instead of replacing it would leave its
/// old trigrams behind when the row is deleted.
pub(in crate::store) fn reindex(db: &Db, ids: &[(NodeId, SearchParts)]) -> Result<()> {
    if ids.is_empty() {
        return Ok(());
    }
    for ids in ids.chunks(BATCH) {
        let held: Vec<i64> = ids
            .iter()
            .flat_map(|&(node, parts)| parts.rows(node))
            .collect();
        db.execute(
            "DELETE FROM search_text WHERE rowid IN (SELECT value FROM json_each(?1))",
            params![json_list(&held)?],
        )?;
        // Two characters around each text keep any trigram from spanning two of them: the
        // trigrams of a part are those of its texts, in whatever order and however often it
        // holds each, so a write that moves or drops a repeated text changes no row.
        let mut texts = vec![[String::from("\n\n"), String::from("\n\n")]; ids.len()];
        searched(db, ids, (true, true, None), |slot, place, text| {
            let (sites, text): (_, Cow<'_, str>) = match text {
                Searched::Words(text) => (place.within == Within::File, text.into()),
                Searched::At(location) => (true, location.to_string().into()),
            };
            let held = &mut texts[slot][usize::from(sites)];
            held.extend(text.chars().map(narrow::fold));
            held.push_str("\n\n");
        })?;
        for ((node, _), texts) in ids.iter().zip(texts) {
            // A part with no text, as most nodes' sites, has no row.
            for (part, text) in (0..).zip(texts).filter(|(_, text)| text.len() > 2) {
                db.execute(
                    "INSERT INTO search_text(rowid,text) VALUES (?1,?2)",
                    params![2 * node.0 + part, text],
                )?;
            }
        }
    }
    // The index's share of merging its segments, in step with what is written to it.
    db.execute(
        "INSERT INTO search_text(search_text,rank) VALUES ('merge',8)",
        Vec::new(),
    )?;
    Ok(())
}

/// Only the first hits in place order are displayed. Among equal places keep source
/// order, including the lines of a note before the location attached to it.
struct Matching {
    id: NodeId,
    hits: Vec<Hit>,
    more: usize,
    pattern: bool,
    site: bool,
}

impl Matching {
    fn hit(&mut self, place: Place, line: &str, found: Option<regex::Match<'_>>) {
        let at = self.hits.partition_point(|hit| hit.place <= place);
        if self.hits.len() == HITS {
            self.more += 1;
            if at == HITS {
                return;
            }
            self.hits.pop();
        }
        self.hits.insert(
            at,
            Hit {
                place,
                text: skyhook_tools::builtins::search::excerpt(
                    line.as_bytes(),
                    found.map(|found| found.range()),
                ),
            },
        );
    }
}

impl Search {
    /// The hits `text` makes at `place`, a line each: where it matches the pattern, or on each
    /// line when it lies in the site.
    fn hits(&self, place: Place, text: &str, site: bool, node: &mut Matching) {
        node.site |= site;
        for line in text.lines() {
            let found = self.pattern.as_ref().and_then(|pattern| pattern.find(line));
            node.pattern |= found.is_some();
            if found.is_some() || site {
                node.hit(place, line, found);
            }
        }
    }

    /// The first page of matches, among all live nodes if the arguments need no trigram.
    /// Each batch reads as many more as would fill the page at the rate found so far, or
    /// twice the last one after finding none in it: a page is read little past where it
    /// fills, and a search that finds nothing reads in few batches.
    fn find(&self, db: &Db, page: Page) -> Result<Vec<Matching>> {
        let kinds = json_list(&self.kinds)?;
        let (sql, params) = match &self.narrow {
            Some((query, sites)) => (NARROWED, params![page.after, kinds, query.as_str(), *sites]),
            None => (LIVE, params![page.after, kinds]),
        };
        let limit = page.limit();
        let mut found = Vec::new();
        let mut ids: Vec<(NodeId, SearchParts)> = Vec::with_capacity(limit);
        let (mut size, mut read) = (limit, 0);
        db.scan(sql, params, |row| -> Result<_> {
            let (node, part): (_, Option<i64>) = Cells::of(row).read()?;
            // A pattern alone reads the parts holding what it needs. A site's location or
            // file lies in the sites wherever the pattern's line does, so both are read.
            let part = match (&self.site, part) {
                (None, Some(0)) => SearchParts::Words,
                (None, Some(_)) => SearchParts::Sites,
                _ => SearchParts::Both,
            };
            if let Some((_, parts)) = ids.last_mut().filter(|(last, _)| *last == node) {
                parts.include(part);
                return Ok(ControlFlow::Continue(()));
            }
            if ids.len() == size {
                let held = found.len();
                read += size;
                self.batch(db, &mut ids, &mut found)?;
                if found.len() >= limit {
                    return Ok(ControlFlow::Break(()));
                }
                size = match found.len() == held {
                    true => size * 2,
                    false => (limit - found.len()) * read / found.len(),
                }
                .clamp(1, BATCH);
            }
            ids.push((node, part));
            Ok(ControlFlow::Continue(()))
        })?;
        if !ids.is_empty() {
            self.batch(db, &mut ids, &mut found)?;
        }
        found.truncate(limit);
        Ok(found)
    }

    fn batch(
        &self,
        db: &Db,
        ids: &mut Vec<(NodeId, SearchParts)>,
        found: &mut Vec<Matching>,
    ) -> Result<()> {
        let pattern = self.pattern.is_some();
        let site = self.site.as_ref();
        let files = site.and_then(Site::files);
        let mut batch: Vec<_> = ids
            .iter()
            .map(|(id, _)| Matching {
                id: *id,
                hits: Vec::new(),
                more: 0,
                pattern: false,
                site: false,
            })
            .collect();
        let read = (
            pattern,
            pattern || files.is_some(),
            site.and_then(Site::line),
        );
        searched(db, ids, read, |slot, place, text| {
            let node = &mut batch[slot];
            match text {
                Searched::Words(text) => {
                    let file = place.within == Within::File
                        && files.is_some_and(|glob| glob.matched(text, false).is_whitelist());
                    self.hits(place, text, file, node);
                }
                Searched::At(location) => {
                    let code = site.is_some_and(|site| site.code(location));
                    if code || pattern {
                        self.hits(place, &location.to_string(), code, node);
                    }
                }
            }
        })?;
        ids.clear();
        found.extend(
            batch
                .into_iter()
                .filter(|node| (!pattern || node.pattern) && (site.is_none() || node.site)),
        );
        Ok(())
    }

    /// The page of matches, each with its summary.
    fn page(&self, db: &Db, page: Page) -> Result<Listing<Found>> {
        let found = self.find(db, page)?;
        let ids: Vec<NodeId> = found.iter().map(|node| node.id).collect();
        let summaries = db.query(SUMMARIES, params![json_list(&ids)?], |row| {
            let kind = enum_column(row, 3)?;
            Ok((summary(row, kind)?, kind))
        })?;
        let items = (found.into_iter().zip(summaries))
            .map(|(node, (summary, kind))| Found {
                node: summary,
                kind,
                hits: node.hits,
                more: node.more,
            })
            .collect();
        Ok(Listing::keyset(items, page))
    }
}

impl Store {
    /// A page of the live nodes `search` finds, oldest first.
    pub(crate) fn search(&self, search: &Search, page: Page) -> Result<Listing<Found>> {
        self.read(|db| search.page(db, page))
    }
}

/// The summaries of the nodes in `?1`, by id, with their kinds.
const SUMMARIES: &str = "SELECT n.id,n.title,CASE n.kind WHEN 'component' THEN (SELECT status \
     FROM component WHERE node=n.id) WHEN 'path' THEN (SELECT status FROM path WHERE node=n.id) \
     WHEN 'state' THEN (SELECT status FROM state WHERE node=n.id) WHEN 'premise' THEN (SELECT \
     status FROM premise_held WHERE premise=n.id) WHEN 'flaw' THEN (SELECT status FROM \
     flaw_held WHERE flaw=n.id) WHEN 'candidate' THEN (SELECT state FROM candidate_held \
     WHERE candidate=n.id) END,n.kind FROM json_each(?1) j JOIN node n ON n.id=j.value ORDER BY \
     n.id";

#[cfg(test)]
mod tests {
    use serde_json::{Value, from_value, json};
    use skyhook_base::bounded::Bounded;

    use super::*;
    use crate::store::reads::narrow::tests::{Dice, generated};
    use crate::store::tests::{access, component, drain, fixture, location, path, scenario, text};

    fn search(pattern: Option<&str>, file: Option<&str>, line: Option<u32>) -> Search {
        Search::new(pattern, file, line, None, NodeKind::ALL.to_vec()).unwrap()
    }

    fn merge(node: impl Into<NodeId>, into: impl Into<NodeId>) -> Merge {
        Merge {
            node: node.into(),
            into: into.into(),
            note: text("one"),
        }
    }

    fn input(store: &Store, path: PathId, title: &str) -> StateId {
        let NodeView::Path(view) = store.node(path.into()).unwrap() else {
            panic!("a path")
        };
        view.states
            .iter()
            .find(|state| state.title == title)
            .unwrap()
            .id
    }

    /// Each found node's places, by id.
    fn places(store: &Store, search: &Search) -> Vec<(NodeId, Vec<String>)> {
        let found = store.search(search, Page::default()).unwrap();
        found
            .into_iter()
            .map(|found| {
                let places = found.hits.iter().map(|hit| hit.place.to_string()).collect();
                (found.node.id, places)
            })
            .collect()
    }

    fn texts(found: &Found) -> Vec<&str> {
        found.hits.iter().map(|hit| hit.text.as_str()).collect()
    }

    /// A pattern matches each kind's own text and locations, of the kinds asked for; a file
    /// glob, a line it holds and a function match code locations; hits sharing a place keep
    /// their records' order; a search names at least one of them, and a line its file.
    #[test]
    fn a_search_matches_own_text_and_code_locations() {
        let (_session, store, actor) = fixture();
        let decoder = scenario(&store, &actor, "decoder");
        let input = input(&store, decoder.path, "decoder");
        let ring = Location::Code(CodeSite {
            file: text("decoder/ring.c"),
            start_line: 10,
            end_line: 20,
            function: Some(text("RingWrite")),
        });
        let evidence = NewEvidence {
            location: Some(ring),
            environment: None,
            stance: Stance::Context,
            note: text("the ring buffer wraps\nwithout a bound"),
        };
        let noted = store
            .evidence(&actor, decoder.flaw.into(), &[evidence])
            .unwrap();
        let [noted]: [EvidenceId; 1] = noted.try_into().unwrap();
        let flaw = (decoder.flaw.into(), vec![format!("evidence {noted}")]);
        assert_eq!(
            places(&store, &search(Some("decoder"), None, None)),
            [
                (
                    decoder.component.into(),
                    vec!["title".into(), "file".into(), "interface".into()]
                ),
                (
                    decoder.path.into(),
                    vec!["title".into(), format!("read of state {input}")]
                ),
                (
                    input.into(),
                    vec![
                        "title".into(),
                        format!("read by path {}", decoder.path),
                        "location".into()
                    ]
                ),
                flaw.clone(),
            ]
        );
        let matching = |pattern: &str, kind| {
            let search = Search::new(Some(pattern), None, None, None, vec![kind]).unwrap();
            let found = store.search(&search, Page::default()).unwrap();
            let [one]: [Found; 1] = found.items.try_into().unwrap();
            one
        };
        assert_eq!(
            texts(&matching("(?i)RING", NodeKind::Flaw)),
            ["the ring buffer wraps", "decoder/ring.c:10-20 in RingWrite"]
        );
        let flaw = [flaw];
        assert_eq!(
            places(&store, &search(None, Some("decoder/*.c"), Some(15))),
            flaw
        );
        assert!(places(&store, &search(None, Some("decoder/*.c"), Some(21))).is_empty());
        // A regex can nest alternatives deeper than the index can query.
        let nested = format!("{}end{}", "(wraps|bar.*".repeat(24), ")".repeat(24));
        assert_eq!(places(&store, &search(Some(&nested), None, None)), flaw);
        let function = Search::new(None, None, None, Some("^Ring"), NodeKind::ALL.to_vec());
        assert_eq!(places(&store, &function.unwrap()), flaw);
        let files = places(&store, &search(None, Some("*.c"), None));
        assert_eq!(
            files.len(),
            4,
            "the component, path, input and flaw: {files:?}"
        );

        // Hits sharing a place keep their records' order, not their texts': a path's accesses
        // of one state by location as first recorded, a component's files by the event giving
        // each.
        let more = [location("zz/first.c", 2), location("aa/second.c", 1)]
            .map(|at| access(decoder.path, input, Access::Read, at));
        store.relink(&actor, &more, &[]).unwrap();
        let given = json!({
            "kind": "component", "id": decoder.component.0,
            "title": "revised", "files": ["aa/decoder.h"],
        });
        store.upsert(&actor, &from_value(given).unwrap()).unwrap();
        assert_eq!(
            texts(&matching(r"\.c:\d", NodeKind::Path)),
            ["decoder/net.c:1-1", "zz/first.c:2-2", "aa/second.c:1-1"]
        );
        assert_eq!(
            texts(&matching(
                r"^(revised|decoder/lib\.c|aa/decoder\.h)$",
                NodeKind::Component
            )),
            ["revised", "decoder/lib.c", "aa/decoder.h"]
        );

        let refused =
            |pattern, file, line| Search::new(pattern, file, line, None, Vec::new()).err();
        assert_eq!(refused(None, None, None), Some(SearchError::Unfiltered));
        assert_eq!(
            refused(None, None, Some(3)),
            Some(SearchError::LineWithoutFile)
        );
        assert_eq!(
            refused(Some("("), None, None),
            Some(SearchError::Regex("pattern"))
        );
    }

    /// A merged node's own text is found under the node it was merged into, which pages as one
    /// node.
    #[test]
    fn a_merged_nodes_text_is_found_under_its_survivor() {
        let (_session, store, actor) = fixture();
        let [kept, merged] = ["kept", "merged"].map(|name| path(&store, &actor, name, &[]));
        store.merge(&actor, &merge(merged, kept)).unwrap();
        let paths = Search::new(Some("merged"), None, None, None, vec![NodeKind::Path]).unwrap();
        let moved = input(&store, kept, "merged");
        assert_eq!(
            places(&store, &paths),
            [(
                kept.into(),
                vec![
                    format!("read of state {moved}"),
                    format!("merged {merged} title")
                ]
            )]
        );
        let everything = search(Some("."), None, None);
        let paged =
            drain(|page| store.search(&everything, Page::new(page.after, Bounded::new::<1>())))
                .unwrap();
        assert_eq!(
            paged,
            store.search(&everything, Page::default()).unwrap().items
        );
    }

    /// Pattern and site can match on opposite sides of a merge. The match belongs
    /// to the survivor's page, even if the source id is already behind the cursor.
    #[test]
    fn a_site_and_pattern_meet_on_the_survivors_page() {
        let (_session, store, actor) = fixture();
        let component = component(&store, &actor, "archive");
        let earlier = path(&store, &actor, "early", &[]);
        let edit = PathEdit {
            id: earlier,
            title: None,
            body: None,
            steps: Some(Listed::of([PathStep {
                component,
                location: Some(location("archive/lib.c", 5)),
                note: text("part α\npart β\npart γ\npart δ\npart ε\npart ζ"),
            }])),
            ahead: None,
        };
        store
            .upsert(&actor, &Upsert::Edit(NodeEdit::Path(edit)))
            .unwrap();
        let skipped = path(&store, &actor, "skipped", &[]);
        let kept = path(&store, &actor, "kept", &[]);
        store.merge(&actor, &merge(earlier, kept)).unwrap();
        let page = Page::new(skipped.0, Bounded::new::<1>());
        let step = search(Some("^kept$"), Some("archive/*.c"), Some(5));
        let found = store.search(&step, page).unwrap();
        assert_eq!(found.next_after, Some(kept.0));
        assert_eq!(found.items[0].hits[1].text, "archive/lib.c:5-5");

        let search = Search::new(
            Some(r"^part \p{Greek}$"),
            Some("**/{ke?t,skipped}/*.c"),
            Some(1),
            None,
            vec![NodeKind::Path],
        )
        .unwrap();
        // The first qualifying site is on a path whose text doesn't match.
        let first = Page::new(0, Bounded::new::<1>());
        let found = store.search(&search, first).unwrap();
        assert_eq!(found.next_after, Some(kept.0));
        let [one]: [Found; 1] = found.items.try_into().unwrap();
        assert_eq!(one.node.id, kept.into());
        assert_eq!(
            texts(&one),
            ["kept/net.c:1-1", "part α", "part β", "part γ", "part δ"]
        );
        assert_eq!(one.hits[1].place.merged, Some(earlier.into()));
        assert_eq!(one.more, 2);
    }

    /// Words that fold across cases and scripts, break lines, and hold a NUL, which ends a
    /// text for the index's tokenizer.
    const WORDS: [&str; 12] = [
        "ring",
        "Buffer",
        "DECODER",
        "parse header",
        "ſtate",
        "\u{212A}elvin",
        "σοφός",
        "ΣΟΦΌΣ",
        "nul\0tail",
        "wrap\r\naround",
        "off-by-one",
        "kb",
    ];
    const FILES: [&str; 6] = [
        "src/net/ring.c",
        "src/Ring.c",
        "lib/kb.c",
        "a b/io.c",
        "./rel/ring.h",
        "/abs/io.c",
    ];
    const FUNCTIONS: [&str; 3] = ["RingWrite", "parse_header", "ſize"];

    fn words(dice: &mut Dice) -> String {
        let between = dice.pick(&[" ", " ", "\n"]);
        let words: Vec<&str> = (0..1 + dice.below(3)).map(|_| dice.pick(&WORDS)).collect();
        words.join(between)
    }

    fn site(dice: &mut Dice) -> Value {
        let line = 1 + dice.below(4);
        match dice.below(8) {
            0 => {
                json!({"binary": {"image": "bin/ring", "start": "0x10", "end": "0x2f"}})
            }
            1 => json!({"interface": {"interface": "api-0", "operation": words(dice)}}),
            _ => json!({"code": {
                "file": dice.pick(&FILES), "start_line": line, "end_line": line + dice.below(3),
                "function": (dice.below(2) == 0).then(|| dice.pick(&FUNCTIONS)),
            }}),
        }
    }

    /// One write of a run, at random over a small vocabulary, so that texts and sites collide:
    /// a node of any kind created or edited, files and interfaces given and taken, evidence,
    /// an access linked or unlinked, a merge, a report. One its arguments make impossible is
    /// refused whole.
    fn write(store: &Store, actor: &AgentId, dice: &mut Dice, nodes: &mut Vec<(NodeKind, NodeId)>) {
        use NodeKind::*;
        let node = |dice: &mut Dice, kind| {
            let ids: Vec<_> = nodes.iter().filter(|n| n.0 == kind).map(|n| n.1).collect();
            // Before the first node of this kind, use the seed component as a wrong-kind id.
            ids.get(dice.below(ids.len().max(1)))
                .copied()
                .unwrap_or(nodes[0].1)
        };
        let at = |dice: &mut Dice| (dice.below(3) > 0).then(|| site(dice));
        let named = |dice: &mut Dice, names: &[&'static str]| -> Vec<_> {
            (0..dice.below(3)).map(|_| dice.pick(names)).collect()
        };
        let steps = |dice: &mut Dice| -> Vec<_> {
            (0..dice.below(3))
                .map(|_| json!({
                    "component": node(dice, Component), "location": at(dice), "note": words(dice)
                }))
                .collect()
        };
        let edge = |dice: &mut Dice| {
            let mode = *dice.pick(&[&Access::Read, &Access::Write]);
            access(
                PathId::of(node(dice, Path)),
                StateId::of(node(dice, State)),
                mode,
                from_value(site(dice)).unwrap(),
            )
        };
        let upsert = |kind: NodeKind, mut fields: Value| {
            fields["kind"] = json!(kind);
            store.upsert(actor, &from_value(fields).unwrap())
        };
        let (title, body) = (words(dice), words(dice));
        let kind = *dice.pick(&[&Component, &Path, &State, &Premise, &Flaw, &Candidate]);
        match dice.below(12) {
            0..5 => {
                let mut record = match kind {
                    Component => json!({"in_scope": true,
                        "files": named(dice, &FILES),
                        "interfaces": named(dice, &["api-0", "api-1"])}),
                    Path => json!({"steps": steps(dice)}),
                    State if dice.below(2) == 0 => {
                        json!({"scope": "input", "location": site(dice), "trust": "untrusted"})
                    }
                    State => json!({"scope": "stored"}),
                    Premise => json!({"scope": "code", "location": at(dice)}),
                    Flaw => json!({"component": node(dice, Component), "location": site(dice)}),
                    Candidate => json!({"paths": [node(dice, Path)], "flaws": [node(dice, Flaw)]}),
                    Finding => unreachable!(),
                };
                record["title"] = title.into();
                record["body"] = body.into();
                if let Ok(UpsertResult::Written(id)) = upsert(kind, record) {
                    nodes.push((kind, id));
                }
            }
            5..7 => {
                let (kind, id) = nodes[dice.below(nodes.len())];
                let mut edit = match (dice.below(4), kind) {
                    (0, _) => json!({"title": title}),
                    (1, _) => json!({"body": body}),
                    (_, Component) if dice.below(2) == 0 => json!({"files": named(dice, &FILES)}),
                    (_, Component) => json!({"interfaces": named(dice, &["api-0", "api-1"])}),
                    (_, Path) => json!({"steps": steps(dice)}),
                    (_, State | Flaw) => json!({"location": site(dice)}),
                    (_, Premise) => json!({"location": at(dice)}),
                    _ => json!({"title": title}),
                };
                edit["id"] = json!(id);
                let _ = upsert(kind, edit);
            }
            7 => {
                let (_, id) = nodes[dice.below(nodes.len())];
                let evidence = json!({"location": at(dice), "stance": "context", "note": body});
                let _ = store.evidence(actor, id, &[from_value(evidence).unwrap()]);
            }
            8 => drop(store.relink(actor, &[edge(dice), edge(dice)], &[])),
            9 => drop(store.relink(actor, &[], &[edge(dice)])),
            10 => drop(store.merge(actor, &merge(node(dice, kind), node(dice, kind)))),
            _ => {
                let new = NewFinding {
                    root: FlawId::of(node(dice, Flaw)),
                    title: text(&title),
                    summary: text(&body),
                    affected: text("a"),
                    cause: text("c"),
                    reproduction: text("r"),
                    fix: text("f"),
                    not_shown: text("n"),
                };
                drop(store.report(actor, &new));
            }
        }
    }

    /// Compare (trigram, row) pairs in order so a failure shows only the first difference.
    fn check_index(db: &Db) -> Result<()> {
        db.batch(
            "CREATE VIRTUAL TABLE IF NOT EXISTS temp.held USING fts5vocab(main, search_text, \
             instance)",
        )?;
        let held = || {
            let sql = "SELECT term,doc FROM temp.held ORDER BY term,doc";
            db.select::<(String, i64)>(sql, Vec::new())
        };
        let kept = held()?;
        db.execute("DELETE FROM search_text", Vec::new())?;
        let live = "SELECT id FROM node WHERE merged_into IS NULL ORDER BY id";
        let live = db.select::<NodeId>(live, Vec::new())?;
        reindex(
            db,
            &Vec::from_iter(live.into_iter().map(|node| (node, SearchParts::Both))),
        )?;
        let rebuilt = held()?;
        for (term, expected) in kept.iter().zip(&rebuilt) {
            assert_eq!(term, expected, "incremental index differs from rebuild");
        }
        assert_eq!(kept.len(), rebuilt.len());
        Ok(())
    }

    /// Whatever writes a run makes, in whatever order, the index holds what rebuilding it
    /// from the records would, and a search reads through it what it would find reading
    /// every node: over patterns, globs and functions generated to match and to miss, on
    /// pages of every size from any cursor.
    #[test]
    fn the_index_follows_every_write_and_hides_no_match() {
        let (_session, store, actor) = fixture();
        // A NUL ends a text for the index's tokenizer, so none is asked of it: a pattern
        // naming one still searches.
        let ended = component(&store, &actor, "nul\0tail");
        assert_eq!(
            places(&store, &search(Some("ring\\x00tail|^fixture$"), None, None)),
            [(ended.into(), vec!["body".to_owned()])]
        );
        let mut dice = Dice(0x1D_EC0DE);
        let mut nodes = vec![(NodeKind::Component, ended.into())];
        let (mut narrowed, mut found) = (0, 0);
        for _ in 0..6 {
            for _ in 0..40 {
                write(&store, &actor, &mut dice, &mut nodes);
            }
            store.write(check_index).unwrap();
            for _ in 0..40 {
                let word = dice.pick(&WORDS);
                let from = dice.below(word.chars().count());
                let part: String = word.chars().skip(from).take(1 + dice.below(5)).collect();
                let pattern = match dice.below(6) {
                    0 => None,
                    1 => Some(generated(&mut dice, 2)),
                    2 => Some(format!("(?i){}", regex::escape(&part.to_uppercase()))),
                    3 => Some(format!("{}.*{}", regex::escape(&part), dice.pick(&WORDS))),
                    _ => Some(regex::escape(&part)),
                };
                let file = dice.pick(&FILES);
                let file = match dice.below(10) {
                    0..4 => None,
                    4 => Some(file.to_owned()),
                    5 => Some(file.replacen(['r', 'i', '/'], "*", 1)),
                    6 => Some(format!("**/{}", file.rsplit('/').next().unwrap())),
                    7 => Some(file.replacen(['c', 'n'], "?", 1)),
                    8 => Some(format!(
                        "{{src,lib,a b}}/**/*.[ch]{}",
                        dice.pick(&["", " "])
                    )),
                    _ => Some(format!("*{}", &file[file.len() - 3..])),
                };
                let line = (file.is_some() && dice.below(2) == 0).then(|| 1 + dice.below(5) as u32);
                let function = match dice.below(6) {
                    0 => Some("^Ring"),
                    1 => Some("(?i)ſIZE|header"),
                    _ => None,
                };
                let kinds: Vec<NodeKind> = (NodeKind::ALL.into_iter())
                    .filter(|_| dice.below(3) > 0)
                    .collect();
                let (pattern, file) = (pattern.as_deref(), file.as_deref());
                let Ok(mut search) = Search::new(pattern, file, line, function, kinds) else {
                    continue;
                };
                let after = nodes
                    .get(dice.below(2 * nodes.len()))
                    .map_or(0, |(_, id)| id.0);
                let limit = *dice.pick(&[&1, &2, &100]);
                let page = Page::new(after, Bounded::try_from(limit).unwrap());
                let through = store.search(&search, page).unwrap();
                if search.narrow.take().is_some() {
                    narrowed += 1;
                    found += usize::from(!through.is_empty());
                }
                let scanned = store.search(&search, page).unwrap();
                assert_eq!(
                    (&through.items, through.next_after),
                    (&scanned.items, scanned.next_after),
                    "{pattern:?} {file:?} {line:?} {function:?} after {after}"
                );
            }
        }
        let counts = "SELECT count(*) FROM node WHERE merged_into IS NOT NULL UNION ALL \
                      SELECT count(*) FROM file_transfer UNION ALL \
                      SELECT count(*) FROM finding UNION ALL \
                      SELECT count(*) FROM event WHERE kind='unlinked'";
        let written: Vec<i64> = store.read(|db| Ok(db.select(counts, Vec::new())?)).unwrap();
        assert!(
            narrowed > 100 && found > 40 && written.iter().all(|writes| *writes > 5),
            "{narrowed} searches narrowed, {found} of them found a node; merges, transfers, \
             reports and unlinks written: {written:?}"
        );
    }
}
