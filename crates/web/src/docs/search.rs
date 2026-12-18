//! Searching the docs in the page: every section of every page, its heading and its words,
//! indexed on the first search, each section split into its words once. A query's words each
//! match the start of a word of a section; a section matches where every one does, ranked by
//! how many match whole words and whether they are in its heading.

use super::Page;
use crate::markdown::{Block, plain, words};

/// Every section of every page, in reading order.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Index {
    pub sections: Vec<Section>,
}

/// A heading and the words under it before the next heading.
#[derive(Clone, Debug, PartialEq)]
pub struct Section {
    pub route: String,
    /// The heading's name; none where the section is the top of its page.
    pub anchor: Option<String>,
    pub heading: String,
    pub text: String,
}

impl Index {
    /// Add the sections of `page`, whose blocks are `blocks` with their headings named: a
    /// page's words before its first heading, and under its title, are its top.
    pub fn add(&mut self, page: &Page, blocks: &[Block]) {
        let top = |heading: &str| Section {
            route: page.route.clone(),
            anchor: None,
            heading: heading.to_owned(),
            text: String::new(),
        };
        let mut sections = vec![top(&page.title)];
        for block in blocks {
            match block {
                Block::Heading { level, id, inlines } => {
                    let heading = plain(inlines).trim().to_owned();
                    let open = sections.last_mut().expect("a page has its top");
                    if *level == 1 && open.anchor.is_none() && open.text.is_empty() {
                        open.heading = heading;
                    } else {
                        sections.push(Section {
                            anchor: id.clone(),
                            ..top(&heading)
                        });
                    }
                }
                block => {
                    let open = sections.last_mut().expect("a page has its top");
                    words(block, &mut open.text);
                }
            }
        }
        self.sections.extend(sections);
    }
}

/// The index as searched: each section with its heading's and its text's words.
pub struct Search {
    sections: Vec<(Section, Words)>,
}

/// The words of a section's heading and of its text, each by the byte it starts at.
struct Words {
    heading: Vec<(usize, String)>,
    text: Vec<(usize, String)>,
}

impl From<Index> for Search {
    fn from(index: Index) -> Self {
        let sections = (index.sections.into_iter())
            .map(|section| {
                let words = Words {
                    heading: words_of(&section.heading),
                    text: words_of(&section.text),
                };
                (section, words)
            })
            .collect();
        Self { sections }
    }
}

impl Search {
    /// The first `shown` of the sections `query` finds, by page, the best first: a page's
    /// place is that of its best section, and its sections are in that order too; equals
    /// keep reading order. Showing more of them keeps the place of each page shown.
    pub fn find(&self, query: &str, shown: usize) -> Results {
        let wanted = tokens(query);
        let mut hits: Vec<(u32, usize)> = match wanted.is_empty() {
            true => Vec::new(),
            false => (self.sections.iter().enumerate())
                .filter_map(|(at, (_, words))| Some((score(words, &wanted)?, at)))
                .collect(),
        };
        hits.sort_by(|one, other| other.0.cmp(&one.0).then(one.1.cmp(&other.1)));
        let total = hits.len();
        hits.truncate(shown);
        let mut found: Vec<Found> = Vec::new();
        for (_, at) in hits {
            let (section, words) = &self.sections[at];
            let excerpt = excerpt(&section.text, &words.text, &wanted);
            let hit = Hit {
                anchor: section.anchor.clone(),
                heading: marked(&section.heading, &words.heading, &wanted),
                excerpt: marked(&excerpt, &words_of(&excerpt), &wanted),
            };
            match found.iter_mut().find(|found| found.route == section.route) {
                Some(found) => found.hits.push(hit),
                None => found.push(Found {
                    route: section.route.clone(),
                    hits: vec![hit],
                }),
            }
        }
        Results {
            pages: found,
            total,
        }
    }
}

/// How many sections a search shows at first, and how many more each asking for more shows.
pub const PAGE: usize = 60;

/// How many sections a search shows: a page, and a page more each time more is asked of
/// the same query; another query shows its first page.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Paging {
    query: String,
    /// Pages asked for beyond the first, of `query`.
    more: usize,
}

impl Paging {
    /// How many sections `query` shows.
    pub fn shown(&self, query: &str) -> usize {
        let more = if self.query == query { self.more } else { 0 };
        PAGE * (1 + more)
    }

    /// Show a page more of what `query` finds.
    pub fn more(&mut self, query: &str) {
        if self.query != query {
            (self.query, self.more) = (query.to_owned(), 0);
        }
        self.more += 1;
    }
}

/// What a search shows of what it finds.
#[derive(Clone, Debug, PartialEq)]
pub struct Results {
    pub pages: Vec<Found>,
    /// How many sections it finds in all.
    pub total: usize,
}

impl Results {
    /// How many sections it shows.
    pub fn shown(&self) -> usize {
        self.pages.iter().map(|found| found.hits.len()).sum()
    }
}

/// The sections found on one page.
#[derive(Clone, Debug, PartialEq)]
pub struct Found {
    pub route: String,
    pub hits: Vec<Hit>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Hit {
    pub anchor: Option<String>,
    pub heading: Vec<Piece>,
    /// A line of its words where the query's first match is, or its first line.
    pub excerpt: Vec<Piece>,
}

/// Words, marked where the query matched them.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Piece {
    pub text: String,
    pub marked: bool,
}

/// The words of a query, in lower case, each once.
fn tokens(query: &str) -> Vec<String> {
    let mut tokens: Vec<String> = Vec::new();
    for token in query.split(|c: char| !c.is_alphanumeric()) {
        let token = token.to_lowercase();
        if !token.is_empty() && !tokens.contains(&token) {
            tokens.push(token);
        }
    }
    tokens
}

/// Each word of `text`, by the byte it starts at, in lower case.
fn words_of(text: &str) -> Vec<(usize, String)> {
    let mut out = Vec::new();
    let mut start = None;
    for (at, c) in text.char_indices() {
        match (c.is_alphanumeric(), start) {
            (true, None) => start = Some(at),
            (false, Some(from)) => {
                out.push((from, text[from..at].to_lowercase()));
                start = None;
            }
            _ => {}
        }
    }
    if let Some(from) = start {
        out.push((from, text[from..].to_lowercase()));
    }
    out
}

/// How well a section of `words` matches `wanted`, where every word wanted starts a word of
/// it: a whole word counts over a word's start, and a heading's over its text.
fn score(words: &Words, wanted: &[String]) -> Option<u32> {
    let best = |words: &[(usize, String)], token: &str| {
        (words.iter())
            .filter_map(|(_, word)| match word.strip_prefix(token) {
                Some("") => Some(2),
                Some(_) => Some(1),
                None => None,
            })
            .max()
    };
    wanted.iter().try_fold(0, |sum, token| {
        let heading = best(&words.heading, token).map(|hit| hit * 4);
        let score = heading.max(best(&words.text, token))?;
        Some(sum + score)
    })
}

/// How many characters of words an excerpt holds.
const EXCERPT: usize = 160;

/// The line of `text` an excerpt shows: from a few words before the first word that a word
/// wanted starts, with an ellipsis where it does not start the text, or the text's start.
fn excerpt(text: &str, words: &[(usize, String)], wanted: &[String]) -> String {
    let first = (words.iter())
        .find(|(_, word)| wanted.iter().any(|token| word.starts_with(token.as_str())))
        .map_or(0, |(at, _)| *at);
    let from = match first > 16 {
        true => {
            (text[..text.floor_char_boundary(first - 12)].rfind(' ')).map_or(0, |space| space + 1)
        }
        false => 0,
    };
    let line: String = text[from..].chars().take(EXCERPT).collect();
    match from {
        0 => line,
        _ => format!("…{line}"),
    }
}

/// `text`, whose words are `words`, in pieces, each start of a word that a word wanted
/// matches marked.
fn marked(text: &str, words: &[(usize, String)], wanted: &[String]) -> Vec<Piece> {
    let mut pieces = Vec::new();
    let mut at = 0;
    for &(start, ref word) in words {
        let Some(token) = wanted
            .iter()
            .filter(|token| word.starts_with(token.as_str()))
            .max_by_key(|token| token.len())
        else {
            continue;
        };
        // The marked start is as many characters of the word as the token has.
        let source = &text[start..];
        let end = start
            + (source.char_indices())
                .nth(token.chars().count())
                .map_or(source.len(), |(at, _)| at);
        if start > at {
            pieces.push(Piece {
                text: text[at..start].to_owned(),
                marked: false,
            });
        }
        pieces.push(Piece {
            text: text[start..end].to_owned(),
            marked: true,
        });
        at = end;
    }
    if at < text.len() {
        pieces.push(Piece {
            text: text[at..].to_owned(),
            marked: false,
        });
    }
    pieces
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        docs::name_headings,
        markdown::{nodes, untrusted},
    };

    fn page(route: &str, title: &str) -> Page {
        Page {
            route: route.to_owned(),
            title: title.to_owned(),
            headings: Vec::new(),
            pages: Vec::new(),
        }
    }

    fn index(pages: &[(&str, &str, &str)]) -> Index {
        let mut index = Index::default();
        for (route, title, text) in pages {
            let mut blocks = nodes(text, untrusted, |_| None);
            name_headings(&mut blocks);
            index.add(&page(route, title), &blocks);
        }
        index
    }

    fn text(pieces: &[Piece]) -> String {
        pieces
            .iter()
            .map(|piece| match piece.marked {
                true => format!("[{}]", piece.text),
                false => piece.text.clone(),
            })
            .collect()
    }

    #[test]
    fn a_search_finds_sections_by_the_starts_of_their_words_best_first_by_page() {
        let index = index(&[
            (
                "guide/server",
                "Server",
                "# Server\n\nRuns one process.\n\n## Signing in\n\nThe token is the sign-in.\n\n```\ntoken in code\n```\n\n## Tokens\n\nEnrolment tokens enrol machines.\n",
            ),
            (
                "configuration/providers",
                "Providers",
                "Before any heading: output tokens.\n\n## Budgets\n\n| Name | Meaning |\n| --- | --- |\n| `max_tokens` | The most a reply holds |\n",
            ),
        ]);
        let sections: Vec<_> = (index.sections.iter())
            .map(|section| (section.heading.as_str(), section.anchor.as_deref()))
            .collect();
        assert_eq!(
            sections,
            [
                ("Server", None),
                ("Signing in", Some("signing-in")),
                ("Tokens", Some("tokens")),
                ("Providers", None),
                ("Budgets", Some("budgets")),
            ]
        );
        let search = Search::from(index);
        let find = |query| search.find(query, PAGE).pages;
        // A heading matched first; whole words over starts; code is not searched; a word
        // asked twice counts once.
        assert_eq!(find("Token token"), find("Token"));
        let found = find("Token");
        let pages: Vec<_> = found.iter().map(|found| found.route.as_str()).collect();
        assert_eq!(pages, ["guide/server", "configuration/providers"]);
        let hits: Vec<_> = (found[0].hits.iter())
            .map(|hit| {
                (
                    hit.anchor.as_deref(),
                    text(&hit.heading),
                    text(&hit.excerpt),
                )
            })
            .collect();
        assert_eq!(
            hits,
            [
                (
                    Some("tokens"),
                    "[Token]s".to_owned(),
                    "Enrolment [token]s enrol machines.".to_owned()
                ),
                (
                    Some("signing-in"),
                    "Signing in".to_owned(),
                    "The [token] is the sign-in.".to_owned()
                ),
            ]
        );
        // Every word must match, in the heading or the words; a table's cells are words.
        let found = find("max tok");
        assert_eq!(found.len(), 1);
        assert_eq!(
            text(&found[0].hits[0].excerpt),
            "Name Meaning [max]_[tok]ens The most a reply holds"
        );
        assert!(find("token machinery").is_empty());
        assert!(find("  ").is_empty());
        // A match deep in long words starts its line a few words before it.
        let long = Search::from(self::index(&[(
            "a",
            "A",
            &format!("{} needle here", "word ".repeat(40)),
        )]));
        let line = text(&long.find("needle", PAGE).pages[0].hits[0].excerpt);
        assert!(line.starts_with("…word word "), "{line}");
        assert!(line.contains("[needle] here"), "{line}");
    }

    /// A page more is shown each time more is asked of a query, and another query shows its
    /// first page.
    #[test]
    fn more_shows_a_page_more_of_the_same_query() {
        let mut paging = Paging::default();
        assert_eq!(paging.shown("token"), PAGE);
        paging.more("token");
        paging.more("token");
        assert_eq!(paging.shown("token"), 3 * PAGE);
        assert_eq!(paging.shown("tokens"), PAGE);
        paging.more("tokens");
        assert_eq!(
            (paging.shown("tokens"), paging.shown("token")),
            (2 * PAGE, PAGE)
        );
    }

    /// A search shows as many sections as asked of all it finds, and showing more of them
    /// keeps the place of each page already shown.
    #[test]
    fn a_search_shows_its_sections_a_page_at_a_time() {
        // The last page's last section is found by its heading, and so leads.
        let pages: Vec<(String, String)> = (0..4)
            .map(|page| {
                let parts: String = (0..PAGE / 2)
                    .map(|part| format!("## Part {part}\n\nneedle\n\n"))
                    .collect();
                let led = if page == 3 {
                    "## Needle\n\nwords\n"
                } else {
                    ""
                };
                (format!("p{page}"), parts + led)
            })
            .collect();
        let pages: Vec<_> = (pages.iter())
            .map(|(route, text)| (route.as_str(), "P", text.as_str()))
            .collect();
        let search = Search::from(index(&pages));
        let total = PAGE * 2 + 1;
        let first = search.find("needle", PAGE);
        assert_eq!((first.shown(), first.total), (PAGE, total));
        let all = search.find("needle", 3 * PAGE);
        assert_eq!((all.shown(), all.total), (total, total));
        let routes = |results: &Results| -> Vec<String> {
            (results.pages.iter())
                .map(|found| found.route.clone())
                .collect()
        };
        assert_eq!(routes(&first), ["p3", "p0", "p1"]);
        assert_eq!(routes(&all), ["p3", "p0", "p1", "p2"]);
    }
}
