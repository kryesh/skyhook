//! The documentation the library embeds, read from `docs/src` as the crate builds: every page
//! its `SUMMARY.md` lists, with what it includes, and the contents with each page's headings,
//! written into `OUT_DIR` as one MessagePack manifest.
//! A page is read by the library's own `markdown` and `docs`, compiled in here as well. A link
//! or anchor that leads nowhere fails the build, naming the page, the line and the address.

#[allow(dead_code)]
#[path = "src/docs/mod.rs"]
mod docs;
#[allow(dead_code)]
#[path = "src/markdown.rs"]
mod markdown;

use std::{
    collections::{BTreeMap, HashMap, HashSet},
    fs,
    path::Path,
    process::ExitCode,
};

use docs::{Included, Manifest, Page};

fn main() -> ExitCode {
    // In unoptimised builds the demangled Wasm names alone can be hundreds of MiB.
    // Strip them before bindgen, keeping the feature information it needs.
    if std::env::var("TARGET").as_deref() == Ok("wasm32-unknown-unknown")
        && std::env::var("PROFILE").as_deref() == Ok("debug")
    {
        println!("cargo::rustc-link-arg-bin=skyhook-web=--strip-all");
        println!("cargo::rustc-link-arg-bin=skyhook-web=--keep-section=target_features");
    }
    let source = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../docs/src");
    println!("cargo:rerun-if-changed={}", source.display());
    let out = std::env::var_os("OUT_DIR").expect("cargo names the build's output directory");
    let out = Path::new(&out).join("docs.msgpack");
    let written = embed(&source).and_then(|bytes| {
        fs::write(&out, bytes).map_err(|error| vec![format!("{}: {error}", out.display())])
    });
    match written {
        Ok(()) => ExitCode::SUCCESS,
        Err(errors) => {
            for error in errors {
                eprintln!("docs: {error}");
            }
            ExitCode::FAILURE
        }
    }
}

/// What one page is made of, as read.
struct Read {
    page: Included,
    /// The names of its headings, its titles' among them.
    ids: HashSet<String>,
    headings: Vec<docs::Heading>,
}

/// The manifest of the docs at `source`.
fn embed(source: &Path) -> Result<Vec<u8>, Vec<String>> {
    let read = |path: &Path| {
        fs::read_to_string(path).map_err(|error| vec![format!("{}: {error}", path.display())])
    };
    let mut contents = docs::summary(&read(&source.join("SUMMARY.md"))?).map_err(|e| vec![e])?;
    let mut pages: HashMap<String, Read> = HashMap::new();
    let mut errors = Vec::new();
    for page in contents.pages() {
        if pages.contains_key(&page.route) {
            errors.push(format!(
                "{} is listed twice in the contents",
                docs::source(&page.route)
            ));
            continue;
        }
        let path = docs::source(&page.route);
        let file = source.join(&path);
        let directory = file.parent().unwrap_or(source);
        let included = read(&file).and_then(|text| {
            docs::include(&path, &text, |name| {
                // What a page includes may be outside `docs/src`.
                let file = directory.join(name);
                println!("cargo:rerun-if-changed={}", file.display());
                fs::read_to_string(file)
            })
        });
        let included = match included {
            Ok(included) => included,
            Err(mut failed) => {
                errors.append(&mut failed);
                continue;
            }
        };
        let (_, named) = docs::read(&page.route, &included.text);
        for unnamed in named.iter().filter(|named| named.id.is_empty()) {
            errors.push(format!(
                "{path}: the heading {:?} has no name",
                unnamed.title
            ));
        }
        pages.insert(
            page.route.clone(),
            Read {
                ids: named.iter().map(|named| named.id.clone()).collect(),
                headings: docs::tree(&named),
                page: included,
            },
        );
    }
    // A page that could not be read would make every link to it lead nowhere.
    if !errors.is_empty() {
        return Err(errors);
    }
    for page in contents.pages() {
        let read = &pages[&page.route];
        let path = docs::source(&page.route);
        for (line, address) in docs::links(&read.page.text) {
            let target = docs::resolve(&path, &address);
            let ids = |route: &str| pages.get(route).map(|read| &read.ids);
            if let Err(broken) = docs::check(&target, &page.route, ids) {
                let line = read.page.lines[line - 1];
                errors.push(format!("{path}:{line}: {address}: {broken}"));
            }
        }
    }
    if !errors.is_empty() {
        return Err(errors);
    }
    fn fill(list: &mut [Page], pages: &mut HashMap<String, Read>) {
        for page in list {
            if let Some(read) = pages.get_mut(&page.route) {
                page.headings = std::mem::take(&mut read.headings);
            }
            fill(&mut page.pages, pages);
        }
    }
    for part in &mut contents.parts {
        fill(&mut part.pages, &mut pages);
    }
    let sources: BTreeMap<&str, &str> = (pages.iter())
        .map(|(route, read)| (route.as_str(), read.page.text.as_str()))
        .collect();
    rmp_serde::to_vec(&Manifest::new(contents, sources)).map_err(|error| vec![error.to_string()])
}
