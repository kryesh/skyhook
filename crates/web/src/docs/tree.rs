//! The contents as the tree beside a page: a part's pages, each page holding its headings
//! nested as they nest, then the pages under it. The mark is the heading in view, or the
//! open page above its first heading; every row above the mark is open. A person's own
//! opening or closing of a row holds until the mark moves, and off the mark's path for as
//! long as the row stays off it.

use std::collections::HashMap;

use super::{Contents, Heading, Page};

/// One row of the tree, as drawn.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Row {
    /// Its page's route, and a heading's name after a `#`.
    pub key: String,
    pub title: String,
    pub depth: usize,
    pub route: String,
    pub anchor: Option<String>,
    /// It holds rows.
    pub branch: bool,
    pub open: bool,
    pub current: Current,
    /// It is the mark, or, closed, stands in for the mark it hides.
    pub marked: bool,
    /// It is on the way from its part to the mark.
    pub on_path: bool,
}

/// What of the place shown a row is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Current {
    No,
    /// The page shown.
    Page,
    /// The heading in view.
    Location,
}

/// A person's opening or closing of a row, and the mark and the path as they stood then.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Toggle {
    pub open: bool,
    pub mark: String,
    pub on_path: bool,
}

/// The rows of each part, by its title, for the page at `route` with the heading named
/// `active` in view.
pub fn rows(
    contents: &Contents,
    route: &str,
    active: Option<&str>,
    toggled: &HashMap<String, Toggle>,
) -> Vec<(Option<String>, Vec<Row>)> {
    let pages: Vec<&Page> = contents.parts.iter().flat_map(|part| &part.pages).collect();
    let mark = mark(contents, route, active);
    let on = path(&pages, &mark).unwrap_or_default();
    let tree = Tree {
        route,
        mark: &mark,
        on: &on,
        toggled,
    };
    (contents.parts.iter())
        .map(|part| {
            let mut out = Vec::new();
            for page in &part.pages {
                tree.page(page, 0, &mut out);
            }
            (part.title.clone(), out)
        })
        .collect()
}

/// The key of the mark: the heading named `active` on the page at `route`, where the tree
/// holds it, else the page.
pub fn mark(contents: &Contents, route: &str, active: Option<&str>) -> String {
    let pages: Vec<&Page> = contents.parts.iter().flat_map(|part| &part.pages).collect();
    let wanted = active.map(|active| format!("{route}#{active}"));
    match wanted.filter(|wanted| path(&pages, wanted).is_some()) {
        Some(wanted) => wanted,
        None => route.to_owned(),
    }
}

/// The keys from a part's page down to `target`'s, where the tree holds it.
fn path(pages: &[&Page], target: &str) -> Option<Vec<String>> {
    fn under_heading(route: &str, heading: &Heading, target: &str) -> Option<Vec<String>> {
        let key = format!("{route}#{}", heading.id);
        if key == target {
            return Some(vec![key]);
        }
        let below =
            (heading.headings.iter()).find_map(|inner| under_heading(route, inner, target))?;
        Some([vec![key], below].concat())
    }
    fn under_page(page: &Page, target: &str) -> Option<Vec<String>> {
        if page.route == target {
            return Some(vec![page.route.clone()]);
        }
        let below = (page.headings.iter())
            .find_map(|inner| under_heading(&page.route, inner, target))
            .or_else(|| {
                page.pages
                    .iter()
                    .find_map(|inner| under_page(inner, target))
            })?;
        Some([vec![page.route.clone()], below].concat())
    }
    pages.iter().find_map(|each| under_page(each, target))
}

struct Tree<'a> {
    route: &'a str,
    mark: &'a str,
    on: &'a [String],
    toggled: &'a HashMap<String, Toggle>,
}

impl Tree<'_> {
    fn open(&self, key: &str, branch: bool) -> bool {
        let on_path = self.on.iter().any(|on| on == key);
        let held = self
            .toggled
            .get(key)
            .filter(|toggle| toggle.mark == self.mark || (!toggle.on_path && !on_path));
        branch && held.map_or(on_path, |toggle| toggle.open)
    }

    fn row(
        &self,
        key: String,
        title: &str,
        depth: usize,
        route: &str,
        anchor: Option<&str>,
        branch: bool,
    ) -> Row {
        let open = self.open(&key, branch);
        let on_path = self.on.contains(&key);
        let current = match (key == self.mark, anchor, key == self.route) {
            (true, Some(_), _) => Current::Location,
            (_, None, true) => Current::Page,
            _ => Current::No,
        };
        Row {
            marked: key == self.mark || (!open && on_path),
            key,
            title: title.to_owned(),
            depth,
            route: route.to_owned(),
            anchor: anchor.map(str::to_owned),
            branch,
            open,
            current,
            on_path,
        }
    }

    fn page(&self, page: &Page, depth: usize, out: &mut Vec<Row>) {
        let branch = !page.headings.is_empty() || !page.pages.is_empty();
        let row = self.row(
            page.route.clone(),
            &page.title,
            depth,
            &page.route,
            None,
            branch,
        );
        let open = row.open;
        out.push(row);
        if open {
            for heading in &page.headings {
                self.heading(&page.route, heading, depth + 1, out);
            }
            for inner in &page.pages {
                self.page(inner, depth + 1, out);
            }
        }
    }

    fn heading(&self, route: &str, heading: &Heading, depth: usize, out: &mut Vec<Row>) {
        let key = format!("{route}#{}", heading.id);
        let row = self.row(
            key,
            &heading.title,
            depth,
            route,
            Some(&heading.id),
            !heading.headings.is_empty(),
        );
        let open = row.open;
        out.push(row);
        if open {
            for inner in &heading.headings {
                self.heading(route, inner, depth + 1, out);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::docs::Part;

    fn heading(title: &str, headings: Vec<Heading>) -> Heading {
        Heading {
            title: title.to_owned(),
            id: title.to_lowercase(),
            headings,
        }
    }

    fn contents() -> Contents {
        let page = |route: &str, headings| Page {
            route: route.to_owned(),
            title: route.to_owned(),
            headings,
            pages: Vec::new(),
        };
        Contents {
            parts: vec![
                Part {
                    title: None,
                    pages: vec![page("", vec![heading("Start", vec![])])],
                },
                Part {
                    title: Some("Guide".to_owned()),
                    pages: vec![
                        page(
                            "server",
                            vec![
                                heading("Running", vec![]),
                                heading("Accounts", vec![heading("Admin", vec![])]),
                            ],
                        ),
                        page("tls", vec![]),
                    ],
                },
            ],
        }
    }

    /// The rows shown, each its key, how deep, and its state: `+` open, `-` closed, `*` marked.
    fn shown(parts: &[(Option<String>, Vec<Row>)]) -> Vec<String> {
        (parts.iter().flat_map(|(_, rows)| rows))
            .map(|row| {
                let open = match (row.branch, row.open) {
                    (false, _) => "",
                    (true, true) => "+",
                    (true, false) => "-",
                };
                let marked = if row.marked { "*" } else { "" };
                format!("{}{}{open}{marked}", "  ".repeat(row.depth), row.key)
            })
            .collect()
    }

    #[test]
    fn the_open_pages_branch_opens_to_the_heading_in_view_and_a_persons_toggle_holds_until_the_mark_moves()
     {
        let contents = contents();
        let none = HashMap::new();
        let rows = rows(&contents, "server", Some("admin"), &none);
        assert_eq!(
            shown(&rows),
            [
                "-",
                "server+",
                "  server#running",
                "  server#accounts+",
                "    server#admin*",
                "tls"
            ]
        );
        let row = |rows: &[(Option<String>, Vec<Row>)], key: &str| {
            (rows.iter().flat_map(|(_, rows)| rows))
                .find(|row| row.key == key)
                .cloned()
                .unwrap()
        };
        assert_eq!(row(&rows, "server").current, Current::Page);
        assert_eq!(row(&rows, "server#admin").current, Current::Location);
        assert_eq!(rows[1].0.as_deref(), Some("Guide"));

        // Closing a row on the mark's path hides the mark, which the row then stands in for.
        let close = |key: &str, mark: &str| {
            let toggle = Toggle {
                open: false,
                mark: mark.to_owned(),
                on_path: true,
            };
            HashMap::from([(key.to_owned(), toggle)])
        };
        let closed = close("server#accounts", "server#admin");
        assert_eq!(
            shown(&super::rows(&contents, "server", Some("admin"), &closed)),
            [
                "-",
                "server+",
                "  server#running",
                "  server#accounts-*",
                "tls"
            ]
        );
        // The mark moves: the path opens again.
        assert_eq!(
            shown(&super::rows(&contents, "server", Some("running"), &closed)),
            [
                "-",
                "server+",
                "  server#running*",
                "  server#accounts-",
                "tls"
            ]
        );
        // A row opened off the path stays open while it stays off it; an unknown heading
        // marks the page.
        let opened = HashMap::from([(
            "".to_owned(),
            Toggle {
                open: true,
                mark: "server".to_owned(),
                on_path: false,
            },
        )]);
        assert_eq!(
            shown(&super::rows(&contents, "server", Some("gone"), &opened)),
            [
                "+",
                "  #start",
                "server+*",
                "  server#running",
                "  server#accounts-",
                "tls"
            ]
        );
    }
}
