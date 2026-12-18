//! The documentation as the client reads it: the contents `docs/src/SUMMARY.md` gives, each
//! page's headings named as its links name them, and where a link in a page leads. The
//! crate's build, which embeds the docs, and the page that shows them read these alike; the
//! build fails on a link that leads nowhere, so every link the page draws leads where it says.

pub mod search;
pub mod tree;

use std::{
    collections::{BTreeMap, HashSet},
    io,
    sync::OnceLock,
};

use pulldown_cmark::{Event, HeadingLevel, Tag, TagEnd};
use serde::{Deserialize, Serialize};
use skyhook_display::markdown::events;

use crate::markdown::{Block, ListItem, Target, joined, nodes, plain, scheme, untrusted};
use search::{Index, Search};

/// The documentation as the build embeds it: the contents, with each page's headings, and
/// each page's Markdown, with what it includes, by its route.
#[derive(Serialize, Deserialize)]
pub struct Manifest<'a> {
    pub contents: Contents,
    #[serde(borrow)]
    pub pages: BTreeMap<&'a str, &'a str>,
    /// Every page's sections, indexed on the first search.
    #[serde(skip)]
    search: OnceLock<Search>,
}

impl<'a> Manifest<'a> {
    pub fn new(contents: Contents, pages: BTreeMap<&'a str, &'a str>) -> Self {
        Self {
            contents,
            pages,
            search: OnceLock::new(),
        }
    }

    /// The blocks of the page at `route`; none where the docs hold no page there.
    pub fn page(&self, route: &str) -> Option<Vec<Block>> {
        Some(read(route, self.pages.get(route)?).0)
    }

    /// The search of every page's sections.
    pub fn search(&self) -> &Search {
        self.search.get_or_init(|| {
            let mut index = Index::default();
            for page in self.contents.pages() {
                if let Some(text) = self.pages.get(page.route.as_str()) {
                    index.add(page, &read(&page.route, text).0);
                }
            }
            Search::from(index)
        })
    }
}

/// The contents: the pages before the first part, then each part with its pages, in order.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Contents {
    pub parts: Vec<Part>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Part {
    /// None for the pages before the first part.
    pub title: Option<String>,
    pub pages: Vec<Page>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Page {
    pub route: String,
    pub title: String,
    /// Its headings below its title, each holding those under it.
    pub headings: Vec<Heading>,
    /// The pages the contents put under it.
    pub pages: Vec<Page>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Heading {
    pub title: String,
    pub id: String,
    pub headings: Vec<Heading>,
}

impl Contents {
    /// Every page, in reading order: a page's own pages follow it.
    pub fn pages(&self) -> Vec<&Page> {
        fn walk<'a>(pages: &'a [Page], out: &mut Vec<&'a Page>) {
            for page in pages {
                out.push(page);
                walk(&page.pages, out);
            }
        }
        let mut out = Vec::new();
        for part in &self.parts {
            walk(&part.pages, &mut out);
        }
        out
    }
}

/// Where the docs are read: in the client, under its `docs` route, or as a site of their
/// own, each page at its route.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Place {
    Client,
    Site,
}

impl Place {
    /// The address of the page at `route`, at `fragment` where one is given, from the
    /// page's base.
    pub fn href(self, route: &str, fragment: Option<&str>) -> String {
        let path = match (self, route) {
            (Self::Client, "") => "docs".to_owned(),
            (Self::Client, route) => format!("docs/{route}"),
            (Self::Site, "") => "./".to_owned(),
            (Self::Site, route) => route.to_owned(),
        };
        match fragment {
            Some(fragment) => format!("{path}#{fragment}"),
            None => path,
        }
    }

    /// The route an address names by `path`, under the page's base, whose path is `base`;
    /// none where it names none of the docs.
    pub fn route(self, path: &str, base: &str) -> Option<String> {
        let path = path
            .strip_prefix(base.trim_end_matches('/'))
            .unwrap_or(path);
        let path = path.trim_matches('/');
        match self {
            Self::Client if path == "docs" => Some(String::new()),
            Self::Client => path.strip_prefix("docs/").map(str::to_owned),
            Self::Site => Some(path.to_owned()),
        }
    }
}

/// The route of the page at `source`, a path under the docs' root: the path without `.md`,
/// the root's `index.md` being the root itself. None where `source` is no page.
pub fn route(source: &str) -> Option<String> {
    let path = source.strip_suffix(".md")?;
    Some(if path == "index" {
        String::new()
    } else {
        path.to_owned()
    })
}

/// The path under the docs' root of the page at `route`.
pub fn source(route: &str) -> String {
    match route {
        "" => "index.md".to_owned(),
        route => format!("{route}.md"),
    }
}

/// The blocks of the page at `route` reading `text`, its links resolved as the docs' and its
/// headings named, and its headings as named.
pub fn read(route: &str, text: &str) -> (Vec<Block>, Vec<Named>) {
    let path = source(route);
    let mut blocks = nodes(text, |address| resolve(&path, address), |_| None);
    let named = name_headings(&mut blocks);
    (blocks, named)
}

/// A page's text with what it includes, and the line of the page's own each of its lines is
/// at: an included file's lines are at the line that includes it.
pub struct Included {
    pub text: String,
    pub lines: Vec<usize>,
}

/// `text`, of the page at `path`, with each `{{#include <file>}}` line replaced by the whole
/// of the file `read` reads by that name.
pub fn include(
    path: &str,
    text: &str,
    read: impl Fn(&str) -> io::Result<String>,
) -> Result<Included, Vec<String>> {
    let mut out = Included {
        text: String::with_capacity(text.len()),
        lines: Vec::new(),
    };
    for (at, line) in (1..).zip(text.split_inclusive('\n')) {
        let named = (line.trim().strip_prefix("{{#include "))
            .and_then(|rest| rest.strip_suffix("}}"))
            .map(str::trim);
        let put = match named {
            Some(file) if file.contains(':') => {
                return Err(vec![format!(
                    "{path}:{at}: only a whole file is included, not part of {file}"
                )]);
            }
            Some(file) => {
                let mut included =
                    read(file).map_err(|error| vec![format!("{path}:{at}: {file}: {error}")])?;
                if !included.ends_with('\n') {
                    included.push('\n');
                }
                included
            }
            None => line.to_owned(),
        };
        let count = put.split_inclusive('\n').count();
        out.lines.extend(std::iter::repeat_n(at, count));
        out.text.push_str(&put);
    }
    Ok(out)
}

/// The contents `summary` lists, every page without its headings: its first heading is its
/// own title, each later one a part's, and a page in a list is under the page of the item
/// holding the list.
pub fn summary(summary: &str) -> Result<Contents, String> {
    let mut contents = Contents::default();
    let (mut titled, mut depth, mut heading, mut link) = (false, 0usize, None, None);
    for (event, _) in events(summary) {
        match event {
            Event::Start(Tag::Heading {
                level: HeadingLevel::H1,
                ..
            }) => {
                heading = Some(String::new());
            }
            Event::End(TagEnd::Heading(HeadingLevel::H1)) => {
                let title = heading.take().unwrap_or_default();
                if titled || !contents.parts.is_empty() {
                    contents.parts.push(Part {
                        title: Some(title),
                        pages: Vec::new(),
                    });
                }
                titled = true;
            }
            Event::Start(Tag::List(_)) => depth += 1,
            Event::End(TagEnd::List(_)) => depth -= 1,
            Event::Start(Tag::Link { dest_url, .. }) => {
                link = Some((dest_url.into_string(), String::new()));
            }
            Event::End(TagEnd::Link) => {
                let Some((address, title)) = link.take() else {
                    continue;
                };
                // A chapter listed without a page is a draft, which has none to show.
                if address.is_empty() {
                    continue;
                }
                let route = route(&address)
                    .ok_or_else(|| format!("{address} in the contents is no page"))?;
                if contents.parts.is_empty() {
                    contents.parts.push(Part {
                        title: None,
                        pages: Vec::new(),
                    });
                }
                titled = true;
                let part = contents.parts.last_mut().expect("a part was just made");
                let mut pages = &mut part.pages;
                for _ in 1..depth {
                    pages = &mut pages
                        .last_mut()
                        .ok_or_else(|| format!("{address} is listed under no page"))?
                        .pages;
                }
                pages.push(Page {
                    route,
                    title,
                    headings: Vec::new(),
                    pages: Vec::new(),
                });
            }
            Event::Text(text) | Event::Code(text) => {
                if let Some((_, title)) = &mut link {
                    title.push_str(&text);
                } else if let Some(heading) = &mut heading {
                    heading.push_str(&text);
                }
            }
            _ => {}
        }
    }
    Ok(contents)
}

/// Where a link on the page at `from` leads: a page of the docs by its path from `from`'s
/// directory, or from the docs' root where it starts with `/`; a heading of `from` by its
/// fragment alone; or, where it names a scheme, what an address no one vouches for leads to.
pub fn resolve(from: &str, address: &str) -> Target {
    if let Some(fragment) = address.strip_prefix('#') {
        return Target::Fragment(fragment.to_owned());
    }
    if scheme(address).is_some() {
        return untrusted(address);
    }
    let (path, fragment) = match address.split_once('#') {
        Some((path, fragment)) => (path, Some(fragment.to_owned())),
        None => (address, None),
    };
    let dir = from.rsplit_once('/').map_or("", |(dir, _)| dir);
    let joined = joined(dir, path);
    Target::Route {
        path: route(&joined).unwrap_or(joined),
        fragment,
    }
}

/// Why a link leads nowhere.
#[derive(Debug, PartialEq, Eq, thiserror::Error)]
pub enum Broken {
    #[error("no page of the docs is at {0}")]
    Page(String),
    #[error("no heading of {page} is #{fragment}")]
    Heading { page: String, fragment: String },
    #[error("the address leads nowhere")]
    Nowhere,
}

/// Whether `target`, on the page at `here`, leads where it says: to a page the docs hold, at
/// a heading it has. `ids` gives the names of a page's headings, its title's among them, by
/// its route.
pub fn check<'a>(
    target: &Target,
    here: &str,
    ids: impl Fn(&str) -> Option<&'a HashSet<String>>,
) -> Result<(), Broken> {
    let (page, fragment) = match target {
        Target::External(_) => return Ok(()),
        Target::Inert | Target::File { .. } => return Err(Broken::Nowhere),
        Target::Fragment(fragment) => (here, Some(fragment)),
        Target::Route { path, fragment } => (path.as_str(), fragment.as_ref()),
    };
    let named = ids(page).ok_or_else(|| Broken::Page(page.to_owned()))?;
    match fragment {
        Some(fragment) if !named.contains(fragment) => Err(Broken::Heading {
            page: page.to_owned(),
            fragment: fragment.clone(),
        }),
        _ => Ok(()),
    }
}

/// Each link and image in `text`, by the line it starts on, counted from one, and its
/// address.
pub fn links(text: &str) -> Vec<(usize, String)> {
    let mut line = (1, 0);
    let mut out = Vec::new();
    for (event, range) in events(text) {
        if let Event::Start(Tag::Link { dest_url, .. } | Tag::Image { dest_url, .. }) = event {
            line.0 += text[line.1..range.start].matches('\n').count();
            line.1 = range.start;
            out.push((line.0, dest_url.into_string()));
        }
    }
    out
}

/// The headings named so far on one page.
#[derive(Default)]
struct Ids(HashSet<String>);

impl Ids {
    /// The name of a heading reading `title`, unique on its page: its letters, digits, `-`
    /// and `_` in lower case, each white space a `-`, and anything else left out; where a
    /// heading before it took that, the first of it followed by `-1`, `-2`, … that none did.
    /// This is the rule the docs' anchor links were written against.
    fn name(&mut self, title: &str) -> String {
        let base: String = (title.trim().chars())
            .filter_map(|c| match c {
                c if c.is_alphanumeric() || c == '-' || c == '_' => {
                    Some(c.to_lowercase().collect())
                }
                c if c.is_whitespace() => Some("-".to_owned()),
                _ => None,
            })
            .collect::<Vec<String>>()
            .concat();
        let mut id = base.clone();
        let mut next = 1;
        while self.0.contains(&id) {
            id = format!("{base}-{next}");
            next += 1;
        }
        self.0.insert(id.clone());
        id
    }
}

/// A heading of a page, as named.
pub struct Named {
    pub level: u8,
    pub title: String,
    pub id: String,
}

/// Name every heading of `blocks`, in the order written, and list them.
pub fn name_headings(blocks: &mut [Block]) -> Vec<Named> {
    fn walk(blocks: &mut [Block], ids: &mut Ids, out: &mut Vec<Named>) {
        for block in blocks {
            match block {
                Block::Heading { level, id, inlines } => {
                    let title = plain(inlines);
                    let named = ids.name(&title);
                    *id = Some(named.clone());
                    out.push(Named {
                        level: *level,
                        title: title.trim().to_owned(),
                        id: named,
                    });
                }
                Block::Quote(inner) => walk(inner, ids, out),
                Block::List { items, .. } => {
                    for ListItem { blocks, .. } in items {
                        walk(blocks, ids, out);
                    }
                }
                _ => {}
            }
        }
    }
    let (mut ids, mut out) = (Ids::default(), Vec::new());
    walk(blocks, &mut ids, &mut out);
    out
}

/// The headings below a page's titles, each holding the deeper ones that follow it before
/// the next as high.
pub fn tree(named: &[Named]) -> Vec<Heading> {
    fn take(named: &[Named], at: &mut usize, above: u8) -> Vec<Heading> {
        let mut out = Vec::new();
        while let Some(next) = named.get(*at) {
            if next.level <= above {
                break;
            }
            *at += 1;
            let headings = take(named, at, next.level);
            out.push(Heading {
                title: next.title.clone(),
                id: next.id.clone(),
                headings,
            });
        }
        out
    }
    let mut at = 0;
    let mut out = Vec::new();
    while at < named.len() {
        match named[at].level {
            1 => at += 1,
            _ => out.extend(take(named, &mut at, 1)),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::markdown::Inline;

    #[test]
    fn the_contents_are_the_summarys_parts_and_pages_nested_as_listed() {
        let text = "# Summary\n\n[Skyhook](index.md)\n\n# Guide\n\n- [Server](guide/server.md)\n  - [TLS](guide/tls.md)\n- [Draft]()\n\n# Reference\n\n- [The `cli`](reference/cli.md)\n";
        let contents = summary(text).unwrap();
        let page = |route: &str, title: &str, pages| Page {
            route: route.to_owned(),
            title: title.to_owned(),
            headings: Vec::new(),
            pages,
        };
        let part = |title: Option<&str>, pages| Part {
            title: title.map(str::to_owned),
            pages,
        };
        assert_eq!(
            contents.parts,
            vec![
                part(None, vec![page("", "Skyhook", vec![])]),
                part(
                    Some("Guide"),
                    vec![page(
                        "guide/server",
                        "Server",
                        vec![page("guide/tls", "TLS", vec![])]
                    )]
                ),
                part(
                    Some("Reference"),
                    vec![page("reference/cli", "The cli", vec![])]
                ),
            ]
        );
        let order: Vec<_> = (contents.pages().iter())
            .map(|page| page.route.as_str())
            .collect();
        assert_eq!(order, ["", "guide/server", "guide/tls", "reference/cli"]);
        assert_eq!(source(""), "index.md");
        assert_eq!(source("guide/tls"), "guide/tls.md");
        assert!(summary("- [Notes](notes.txt)\n").is_err());
    }

    #[test]
    fn a_link_leads_to_a_page_by_its_path_or_to_a_heading_and_is_checked() {
        let route = |path: &str, fragment: Option<&str>| Target::Route {
            path: path.to_owned(),
            fragment: fragment.map(str::to_owned),
        };
        let from = "guide/server.md";
        assert_eq!(resolve(from, "tls.md"), route("guide/tls", None));
        assert_eq!(
            resolve(from, "../configuration/mcp.md#trust"),
            route("configuration/mcp", Some("trust"))
        );
        assert_eq!(resolve(from, "../index.md"), route("", None));
        assert_eq!(
            resolve(from, "/reference/cli.md"),
            route("reference/cli", None)
        );
        assert_eq!(
            resolve(from, "#accounts"),
            Target::Fragment("accounts".to_owned())
        );
        assert_eq!(
            resolve(from, "https://example.test/a:b"),
            Target::External("https://example.test/a:b".to_owned())
        );
        assert_eq!(resolve(from, "javascript:alert(1)"), Target::Inert);
        assert_eq!(
            resolve(from, "../../config.yaml"),
            route("config.yaml", None)
        );

        let held: HashSet<String> = ["server", "accounts"].map(str::to_owned).into();
        let ids = |page: &str| (page == "guide/server").then_some(&held);
        let here = "guide/server";
        assert_eq!(check(&resolve(from, "#accounts"), here, ids), Ok(()));
        assert_eq!(check(&route("guide/server", None), here, ids), Ok(()));
        assert_eq!(
            check(&resolve(from, "#tls"), here, ids),
            Err(Broken::Heading {
                page: "guide/server".to_owned(),
                fragment: "tls".to_owned()
            })
        );
        assert_eq!(
            check(&route("config.yaml", None), here, ids),
            Err(Broken::Page("config.yaml".to_owned()))
        );
        assert_eq!(check(&Target::Inert, here, ids), Err(Broken::Nowhere));

        // A route's address, and the route an address names, wherever the docs are read.
        for (place, route, fragment, href) in [
            (Place::Client, "", None, "docs"),
            (
                Place::Client,
                "guide/server",
                Some("tls"),
                "docs/guide/server#tls",
            ),
            (Place::Site, "", Some("start"), "./#start"),
            (Place::Site, "guide/server", None, "guide/server"),
        ] {
            let address = place.href(route, fragment);
            assert_eq!(address, href);
            let path = address.split('#').next().unwrap().trim_start_matches("./");
            let under = format!("/hosted/{path}");
            assert_eq!(
                place.route(&under, "/hosted/").as_deref(),
                Some(route),
                "{href}"
            );
        }
        assert_eq!(Place::Client.route("/docs/a", "/").as_deref(), Some("a"));
        assert_eq!(Place::Client.route("/hosted/sessions", "/hosted/"), None);

        let text =
            "A [first](a.md) line\n\n```\n[not](a link)\n```\n\nand ![a](b.png) [second](c.md#d)\n";
        assert_eq!(
            links(text),
            [
                (1, "a.md".to_owned()),
                (7, "b.png".to_owned()),
                (7, "c.md#d".to_owned())
            ]
        );
    }

    #[test]
    fn headings_are_named_as_the_anchor_links_were_written_and_nested_below_the_title() {
        let text = "# Server\n\n## Routing: `origin` and `via`\n\n### The session’s root\n\n## Dup\n\n## Dup\n\n## Dup-1\n\n## a  b\n\n#### Ä Straße\n\n## Dup\n\n## !!!\n\n## !!!\n";
        let mut blocks = nodes(text, untrusted, |_| None);
        let named = name_headings(&mut blocks);
        let ids: Vec<_> = named.iter().map(|named| named.id.as_str()).collect();
        assert_eq!(
            ids,
            [
                "server",
                "routing-origin-and-via",
                "the-sessions-root",
                "dup",
                "dup-1",
                "dup-1-1",
                "a--b",
                "ä-straße",
                "dup-2",
                "",
                "-1"
            ]
        );
        assert_eq!(
            blocks[1],
            Block::Heading {
                level: 2,
                id: Some("routing-origin-and-via".to_owned()),
                inlines: vec![
                    Inline::Text("Routing: ".to_owned()),
                    Inline::Code("origin".to_owned()),
                    Inline::Text(" and ".to_owned()),
                    Inline::Code("via".to_owned()),
                ],
            }
        );
        let titles = |headings: &[Heading]| -> Vec<(String, usize)> {
            (headings.iter())
                .map(|heading| (heading.title.clone(), heading.headings.len()))
                .collect()
        };
        let headings = tree(&named);
        assert_eq!(headings[0].title, "Routing: origin and via");
        assert_eq!(
            titles(&headings[0].headings),
            [("The session’s root".to_owned(), 0)]
        );
        assert_eq!(titles(&headings[4].headings), [("Ä Straße".to_owned(), 0)]);
        assert_eq!(headings.len(), 8);
    }

    #[test]
    fn a_page_includes_a_whole_file_at_its_line_and_refuses_part_of_one() {
        let read = |name: &str| match name {
            "example.yaml" => Ok("a: 1\nb: 2".to_owned()),
            _ => Err(io::Error::from(io::ErrorKind::NotFound)),
        };
        let page = "# Example\n```yaml\n{{#include example.yaml}}\n```\n[after](a.md)\n";
        let included = include("overview.md", page, read).unwrap();
        assert_eq!(
            included.text,
            "# Example\n```yaml\na: 1\nb: 2\n```\n[after](a.md)\n"
        );
        // The link after the include is at the page's own fifth line.
        let (line, _) = links(&included.text)[0];
        assert_eq!(included.lines[line - 1], 5);
        assert_eq!(included.lines[3], 3);
        let partial = include("overview.md", "{{#include example.yaml:2:5}}\n", read);
        let refused = partial.err().unwrap();
        assert!(refused[0].starts_with("overview.md:1: only a whole file"));
        assert!(include("overview.md", "{{#include gone.yaml}}\n", read).is_err());
    }

    /// The docs as the build embeds them: every page the contents list reads with its
    /// headings as the contents hold them.
    #[test]
    fn every_page_reads_as_the_build_embedded_it() {
        let docs = &*crate::DOCS;
        for page in docs.contents.pages() {
            let (_, named) = read(&page.route, docs.pages[page.route.as_str()]);
            assert_eq!(page.headings, tree(&named), "{}", page.route);
        }
    }
}
