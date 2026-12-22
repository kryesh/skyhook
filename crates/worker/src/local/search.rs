//! Searching and enumerating this machine's files with ripgrep's matcher, globs and
//! ignore rules.
use std::{
    path::Path,
    sync::{Mutex, OnceLock, PoisonError},
};

use grep_searcher::{BinaryDetection, Searcher, SearcherBuilder, Sink, SinkMatch};
use ignore::{WalkBuilder, overrides::OverrideBuilder};

use crate::op::Case;
use crate::op::{
    Events, Glob, MATCH_CONTEXT_BYTES, MatchLine, Search, SearchEvent, SkipReason, Skipped,
    excerpt, line_matcher,
};
use skyhook_base::failure::{Effects, Operation, Subject};
use skyhook_base::failure::{Failure, Fault};
use skyhook_base::path::TargetPath;

impl crate::op::Operation for Search {
    type On = crate::local::Local;
    type Event = SearchEvent;
    /// The files the search could not cover, sorted by path.
    type End = Vec<Skipped>;
    type Error = Failure;

    fn paths(&mut self) -> Vec<&mut TargetPath> {
        vec![&mut self.root]
    }

    async fn perform(
        self,
        _: &super::Local,
        events: Events<SearchEvent>,
    ) -> Result<Vec<Skipped>, Failure> {
        super::produce(move || search_blocking(&self, &events)).await
    }
}

impl crate::op::Operation for Glob {
    type On = crate::local::Local;
    /// Matched files' paths, in order.
    type Event = Vec<String>;
    type End = ();
    type Error = Failure;

    fn paths(&mut self) -> Vec<&mut TargetPath> {
        vec![&mut self.root]
    }

    async fn perform(self, _: &super::Local, events: Events<Vec<String>>) -> Result<(), Failure> {
        super::produce(move || glob_blocking(&self, &events)).await
    }
}

/// `path` as shown relative to `workspace`, or whole outside it.
pub(crate) fn relative_path(workspace: &Path, path: &Path) -> String {
    match path.strip_prefix(workspace) {
        Ok(path) => {
            let text = path.to_string_lossy();
            match text.is_empty() {
                true => ".".to_owned(),
                false => text.into_owned(),
            }
        }
        Err(_) => path.to_string_lossy().into_owned(),
    }
}

fn walk_builder<'a>(
    root: &Path,
    hidden: bool,
    no_ignore: bool,
    patterns: impl IntoIterator<Item = &'a str>,
) -> Result<WalkBuilder, Option<usize>> {
    let patterns: Vec<_> = patterns.into_iter().collect();
    let named = Named::new(patterns.iter().copied());
    let patterns = overrides(root, patterns)?;
    let root = root.to_owned();
    let mut walk = WalkBuilder::new(&root);
    // Hidden entries are filtered here rather than by the walker, so a pattern can name one.
    walk.hidden(false)
        .ignore(!no_ignore)
        .git_ignore(!no_ignore)
        .git_exclude(!no_ignore)
        .git_global(false)
        .parents(!no_ignore)
        .follow_links(false)
        // Apply globs after normal ignore eligibility, including directory
        // exclusions so excluded subtrees are never traversed.
        .filter_entry(move |entry| {
            let is_dir = entry.file_type().is_some_and(|kind| kind.is_dir());
            entry.depth() == 0
                || ((hidden
                    || !entry.file_name().as_encoded_bytes().starts_with(b".")
                    || named.names(&root, entry.path()))
                    && !patterns.matched(entry.path(), is_dir).is_ignore())
        });
    Ok(walk)
}

/// The leading literal segments of each positive pattern: a hidden entry they spell out,
/// such as `.github` in `.github/*.yml`, is walked even when hidden entries are skipped.
struct Named(Vec<(bool, Vec<String>)>);

impl Named {
    fn new<'a>(patterns: impl Iterator<Item = &'a str>) -> Self {
        let wild = |segment: &str| segment.contains(['*', '?', '[', '{', '\\']);
        Self(
            patterns
                .filter(|pattern| !pattern.starts_with('!'))
                .map(|pattern| {
                    let pattern = pattern.trim_end_matches('/');
                    let (anchored, rest) = match pattern.strip_prefix("**/") {
                        Some(rest) => (false, rest),
                        // As in gitignore, a slash before the end anchors a pattern.
                        None => (pattern.contains('/'), pattern.trim_start_matches('/')),
                    };
                    let literal = rest.split('/').take_while(|segment| !wild(segment));
                    (anchored, literal.map(str::to_owned).collect())
                })
                .collect(),
        )
    }

    /// Whether `path` beneath `root` is one of the literal prefixes or an ancestor of one.
    fn names(&self, root: &Path, path: &Path) -> bool {
        let Ok(relative) = path.strip_prefix(root) else {
            return false;
        };
        let segments: Vec<_> = relative.iter().map(|part| part.to_string_lossy()).collect();
        let spells = |literal: &[String], start: usize| {
            let tail = &segments[start..];
            !tail.is_empty()
                && tail.len() <= literal.len()
                && tail.iter().zip(literal).all(|(a, b)| a == b)
        };
        self.0.iter().any(|(anchored, literal)| match anchored {
            true => spells(literal, 0),
            false => (0..segments.len()).any(|start| spells(literal, start)),
        })
    }
}

/// The patterns as overrides, or which one could not be compiled; none names the set.
fn overrides(
    root: &Path,
    patterns: Vec<&str>,
) -> Result<ignore::overrides::Override, Option<usize>> {
    let mut builder = OverrideBuilder::new(root);
    for (index, pattern) in patterns.into_iter().enumerate() {
        builder.add(pattern).map_err(|_| Some(index))?;
    }
    builder.build().map_err(|_| None)
}

fn search_blocking(args: &Search, events: &Events<SearchEvent>) -> Result<Vec<Skipped>, Failure> {
    let on_root = |operation, fault| Failure::at(operation, Subject::path(&args.root), fault);
    let (workspace, root) = (args.workspace.native(), args.root.native());
    let mut matcher_builder = line_matcher();
    matcher_builder.fixed_strings(args.fixed).word(args.word);
    match args.case {
        Case::Smart => {
            matcher_builder.case_smart(true);
        }
        Case::Sensitive => {
            matcher_builder.case_insensitive(false).case_smart(false);
        }
        Case::Insensitive => {
            matcher_builder.case_insensitive(true).case_smart(false);
        }
    }
    let matcher = (matcher_builder.build(&args.pattern)).map_err(|_| Fault::Regex)?;
    let metadata =
        std::fs::metadata(root).map_err(|error| on_root(Operation::Inspect, Fault::from(error)))?;
    let walk = if metadata.is_file() {
        None
    } else if metadata.is_dir() {
        let patterns = args.globs.iter().map(String::as_str);
        Some(walk_builder(root, args.hidden, args.no_ignore, patterns).map_err(Fault::Globs)?)
    } else {
        return Err(on_root(Operation::Inspect, Fault::SearchRoot));
    };
    let search = Walk {
        workspace,
        root,
        matcher,
        searcher: {
            let mut searcher = SearcherBuilder::new();
            searcher
                .line_number(true)
                .binary_detection(BinaryDetection::quit(b'\0'))
                .heap_limit(Some(skyhook_base::limits::WHOLE_VALUE_BYTES));
            searcher
        },
        events,
        skipped: Mutex::default(),
        live: OnceLock::new(),
    };
    match walk {
        None => search.worker().file(root, true),
        // Each file is searched whole by one worker, which sends its matches in parts,
        // so files finish in any order and their parts interleave.
        Some(walk) => walk.build_parallel().run(|| {
            let mut worker = search.worker();
            Box::new(move |entry| worker.visit(entry))
        }),
    }
    let Walk { skipped, live, .. } = search;
    if live.into_inner().is_some() {
        return Err(on_root(Operation::Read, Fault::Live));
    }
    let mut skipped = skipped.into_inner().unwrap_or_else(PoisonError::into_inner);
    skipped.sort_by(|a, b| a.path.cmp(&b.path));
    Ok(skipped)
}

/// One search, shared by the threads walking it.
struct Walk<'a> {
    workspace: &'a Path,
    root: &'a Path,
    matcher: grep_regex::RegexMatcher,
    searcher: SearcherBuilder,
    events: &'a Events<SearchEvent>,
    skipped: Mutex<Vec<Skipped>>,
    /// Set when the search's single file is a live database's.
    live: OnceLock<()>,
}

impl Walk<'_> {
    fn worker(&self) -> Worker<'_> {
        Worker {
            search: self,
            matcher: self.matcher.clone(),
            searcher: self.searcher.build(),
        }
    }

    fn skip(&self, path: &Path, reason: SkipReason) {
        let skipped = Skipped {
            path: relative_path(self.workspace, path),
            reason,
        };
        (self.skipped.lock().unwrap_or_else(PoisonError::into_inner)).push(skipped);
    }
}

/// One thread's share of a search, with its own matcher and searcher, as ripgrep keeps.
struct Worker<'a> {
    search: &'a Walk<'a>,
    matcher: grep_regex::RegexMatcher,
    searcher: Searcher,
}

impl Worker<'_> {
    fn visit(&mut self, entry: Result<ignore::DirEntry, ignore::Error>) -> ignore::WalkState {
        if self.search.events.is_closed() {
            return ignore::WalkState::Quit;
        }
        match entry {
            Ok(entry) if entry.file_type().is_some_and(|kind| kind.is_file()) => {
                self.file(entry.path(), false);
            }
            Ok(_) => {}
            Err(error) => {
                let path = error_path(&error).unwrap_or(self.search.root);
                self.search.skip(path, SkipReason::Unlisted);
            }
        }
        match self.search.events.is_closed() {
            true => ignore::WalkState::Quit,
            false => ignore::WalkState::Continue,
        }
    }

    /// Search `path`, sending its matches once it was read whole; `single` when it is
    /// the search's root rather than a file the walk found.
    fn file(&mut self, path: &Path, single: bool) {
        let search = self.search;
        // A live database's file is never opened: a walk passes over it, and a search
        // of that one file is refused.
        let file = match crate::fs::open_regular_blocking(path, u64::MAX) {
            Ok(file) => file,
            Err(crate::op::FsError::Live(_)) if single => {
                let _ = search.live.set(());
                return;
            }
            Err(crate::op::FsError::Live(_)) => return,
            Err(_) => return search.skip(path, SkipReason::Unopened),
        };
        let mut sink = SearchSink {
            matcher: &self.matcher,
            parts: Vec::new(),
            lines: super::Batch::default(),
            events: search.events,
        };
        let searched = self.searcher.search_file(&self.matcher, &file, &mut sink);
        // Only a complete search can publish matches: even a late NUL excludes the file.
        match searched {
            Ok(()) => sink.send(search.workspace, path),
            Err(SearchStop::Skip(reason)) => search.skip(path, reason),
            Err(SearchStop::Cancelled) => {}
        }
    }
}

fn error_path(error: &ignore::Error) -> Option<&Path> {
    match error {
        ignore::Error::WithPath { path, .. } => Some(path),
        ignore::Error::WithDepth { err, .. } | ignore::Error::WithLineNumber { err, .. } => {
            error_path(err)
        }
        ignore::Error::Partial(errors) => errors.first().and_then(error_path),
        ignore::Error::Loop { child, .. } => Some(child),
        _ => None,
    }
}

fn glob_blocking(args: &Glob, events: &Events<Vec<String>>) -> Result<(), Failure> {
    let inspect = |fault| Failure::at(Operation::Inspect, Subject::path(&args.root), fault);
    let (workspace, root) = (args.workspace.native(), args.root.native());
    let metadata = std::fs::metadata(root).map_err(|error| inspect(Fault::from(error)))?;
    if !metadata.is_dir() {
        return Err(inspect(Fault::GlobRoot));
    }
    let pattern = std::iter::once(args.pattern.as_str());
    let mut walk = (walk_builder(root, args.hidden, args.no_ignore, pattern))
        .map_err(|_| Fault::GlobPattern)?;
    walk.sort_by_file_path(std::cmp::Ord::cmp);
    let mut paths = super::Batch::default();
    for entry in walk.build() {
        if events.is_closed() {
            return Ok(());
        }
        let entry = entry.map_err(|error| walk_error(error, root))?;
        if entry.depth() != 0 && entry.file_type().is_some_and(|kind| kind.is_file()) {
            let path = relative_path(workspace, entry.path());
            let text = path.len();
            if let Some(full) = paths.push(path, text) {
                let _ = events.send_blocking(full);
            }
        }
    }
    let rest = paths.take();
    if !rest.is_empty() {
        let _ = events.send_blocking(rest);
    }
    Ok(())
}

fn walk_error(error: ignore::Error, root: &Path) -> Failure {
    let failed = |path: &Path, fault| {
        let path = Subject::Path(TargetPath::new(path.to_string_lossy()));
        Failure::at(Operation::ReadDirectory, path, fault).effects(Effects::OutputIncomplete)
    };
    let fault = match error {
        ignore::Error::WithPath { path, err } => return walk_error(*err, &path),
        ignore::Error::WithDepth { err, .. } | ignore::Error::WithLineNumber { err, .. } => {
            return walk_error(*err, root);
        }
        ignore::Error::Partial(mut errors) if errors.len() == 1 => {
            return walk_error(errors.remove(0), root);
        }
        ignore::Error::Io(error) => error.into(),
        ignore::Error::Loop { child, .. } => return failed(&child, Fault::Loop),
        // The remaining displays embed user patterns.
        _ => Fault::Traversal,
    };
    failed(root, fault)
}

/// Why a file's search stopped before reaching the end.
#[derive(Debug)]
enum SearchStop {
    Cancelled,
    Skip(SkipReason),
}

impl grep_searcher::SinkError for SearchStop {
    fn error_message<T: std::fmt::Display>(_message: T) -> Self {
        Self::Skip(SkipReason::Unread)
    }
}

/// Collects one file's matched lines, each cut to a window around its match.
struct SearchSink<'a> {
    matcher: &'a grep_regex::RegexMatcher,
    parts: Vec<Vec<MatchLine>>,
    lines: super::Batch<MatchLine>,
    events: &'a Events<SearchEvent>,
}

impl SearchSink<'_> {
    fn send(mut self, workspace: &Path, path: &Path) {
        let lines = self.lines.take();
        if lines.is_empty() {
            return;
        }
        let path = relative_path(workspace, path);
        for lines in self.parts {
            let part = SearchEvent::Part {
                path: path.clone(),
                lines,
            };
            if self.events.send_blocking(part).is_err() {
                return;
            }
        }
        let _ = self.events.send_blocking(SearchEvent::File { path, lines });
    }
}

impl Sink for SearchSink<'_> {
    type Error = SearchStop;
    fn matched(
        &mut self,
        _searcher: &Searcher,
        matched: &SinkMatch<'_>,
    ) -> Result<bool, Self::Error> {
        if self.events.is_closed() {
            return Err(SearchStop::Cancelled);
        }
        let number = matched.line_number().unwrap_or(1);
        let bytes = matched.bytes().trim_suffix(b"\n");
        let shown = bytes.trim_suffix(b"\r");
        // Only a line cut to a window needs its match placed. The match is found in the
        // line as searched, before its `\r` is dropped for display, so a match on the
        // `\r` still places the window.
        let found = (shown.len() > 4 * MATCH_CONTEXT_BYTES)
            .then(|| {
                grep_matcher::Matcher::find(self.matcher, bytes)
                    .ok()
                    .flatten()
            })
            .flatten()
            .map(|found| found.start()..found.end());
        let excerpt = excerpt(shown, found);
        let text = excerpt.text.len();
        if let Some(part) = self.lines.push(MatchLine { number, excerpt }, text) {
            // Adjacent parts of the same file tend to hold similar line counts.
            self.lines.items.reserve_exact(part.len());
            self.parts.push(part);
        }
        Ok(true)
    }
    fn binary_data(&mut self, _searcher: &Searcher, _offset: u64) -> Result<bool, Self::Error> {
        Err(SearchStop::Skip(SkipReason::Binary))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::target::Target as _;
    use serde_json::{Value, json};
    use skyhook_base::failure::OsError;
    use std::collections::BTreeMap;

    fn flag(args: &Value, name: &str) -> bool {
        args[name].as_bool().unwrap_or(false)
    }

    type Ran<O> = (
        Vec<<O as crate::op::Operation>::Event>,
        Result<<O as crate::op::Operation>::End, <O as crate::op::Operation>::Error>,
    );

    fn run<O: crate::protocol::Wire>(operation: O) -> Ran<O> {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        runtime.block_on(async {
            let local = super::super::Local::new(std::path::PathBuf::from("/"));
            let mut running = local.run(operation).await.unwrap();
            let mut events = Vec::new();
            while let Some(event) = running.event().await {
                events.push(event);
            }
            let Ok(end) = running.end().await;
            (events, end)
        })
    }

    type Searched = (Vec<SearchEvent>, Result<Vec<Skipped>, Failure>);

    fn searched(root: &Path, path: &Path, args: &Value) -> Searched {
        let globs = match &args["glob"] {
            Value::Array(globs) => (globs.iter())
                .map(|glob| glob.as_str().unwrap().to_owned())
                .collect(),
            Value::String(glob) => vec![glob.clone()],
            _ => Vec::new(),
        };
        run(Search {
            root: TargetPath::new(path.to_str().unwrap()),
            workspace: TargetPath::new(root.to_str().unwrap()),
            pattern: args["pattern"].as_str().unwrap().to_owned(),
            fixed: flag(args, "fixed"),
            word: flag(args, "word"),
            case: serde_json::from_value(args["case"].clone()).unwrap_or_default(),
            globs,
            hidden: flag(args, "hidden"),
            no_ignore: flag(args, "no_ignore"),
        })
    }

    /// Matches by path.
    fn search(root: &Path, path: &Path, args: Value) -> BTreeMap<String, Vec<String>> {
        let (events, end) = searched(root, path, &args);
        end.unwrap();
        let mut found = BTreeMap::<String, Vec<String>>::new();
        for event in events {
            let (SearchEvent::Part { path, lines } | SearchEvent::File { path, lines }) = event;
            let shown = lines
                .iter()
                .map(|line| format!("{}: {}", line.number, line.excerpt.text));
            found.entry(path).or_default().extend(shown);
        }
        found
    }

    fn globbed(root: &Path, path: &Path, args: &Value) -> (Vec<Vec<String>>, Result<(), Failure>) {
        run(Glob {
            root: TargetPath::new(path.to_str().unwrap()),
            workspace: TargetPath::new(root.to_str().unwrap()),
            pattern: args["pattern"].as_str().unwrap().to_owned(),
            hidden: flag(args, "hidden"),
            no_ignore: flag(args, "no_ignore"),
        })
    }

    fn glob(root: &Path, path: &Path, args: Value) -> Vec<String> {
        let (paths, end) = globbed(root, path, &args);
        end.unwrap();
        paths.into_iter().flatten().collect()
    }

    #[test]
    fn root_metadata_failures_and_invalid_patterns_are_typed() {
        let root = tempfile::tempdir().unwrap();
        let input = root.path().join("input");
        std::fs::write(&input, "needle").unwrap();
        for (path, kind) in [
            (
                root.path().join("missing"),
                skyhook_base::failure::IoKind::NotFound,
            ),
            (
                input.join("child"),
                skyhook_base::failure::IoKind::NotADirectory,
            ),
        ] {
            let inspected = |failure: Option<Failure>| {
                let failure = failure.unwrap();
                assert_eq!(failure.operation.unwrap().0, Operation::Inspect);
                matches!(failure.fault, Fault::Os(OsError { kind: found, code: Some(_), .. }) if found == kind)
            };
            let (_, search) = searched(root.path(), &path, &json!({"pattern":"needle"}));
            assert!(inspected(search.err()));
            let (_, glob) = globbed(root.path(), &path, &json!({"pattern":"*"}));
            assert!(inspected(glob.err()));
        }
        let invalid = "private-pattern-[z-a]";
        let (_, pattern) = searched(root.path(), root.path(), &json!({"pattern":invalid}));
        assert_eq!(pattern.unwrap_err().fault, Fault::Regex);
        let args = json!({"pattern":"needle", "glob":["*.rs", invalid]});
        let (_, glob) = searched(root.path(), root.path(), &args);
        assert_eq!(glob.unwrap_err().fault, Fault::Globs(Some(1)));
        let (_, glob) = globbed(root.path(), root.path(), &json!({"pattern":invalid}));
        assert_eq!(glob.unwrap_err().fault, Fault::GlobPattern);
    }

    #[test]
    fn walk_failures_keep_their_path_and_os_error() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("missing");
        let source = || std::fs::read(&path).unwrap_err();
        let walked = walk_error(
            ignore::Error::WithDepth {
                depth: 1,
                err: Box::new(ignore::Error::WithPath {
                    path: path.clone(),
                    err: Box::new(ignore::Error::Io(source())),
                }),
            },
            root.path(),
        );
        let Failure {
            operation: Some((Operation::ReadDirectory, Subject::Path(walked))),
            fault: Fault::Os(error),
            ..
        } = walked
        else {
            panic!("{walked:?}");
        };
        assert_eq!(walked.as_str(), path.to_str().unwrap());
        assert_eq!(error, OsError::from(source()));
    }

    #[test]
    fn a_late_nul_discards_even_full_parts() {
        let root = tempfile::tempdir().unwrap();
        let file = root.path().join("input");
        let binary = format!("{}\0hidden", "needle\n".repeat(20_000));
        std::fs::write(&file, binary).unwrap();
        let (events, end) = searched(root.path(), &file, &json!({"pattern":"needle"}));
        assert!(events.is_empty());
        let skipped = end.unwrap();
        let [skipped] = skipped.as_slice() else {
            panic!("{skipped:?}");
        };
        assert_eq!(skipped.reason, SkipReason::Binary);
    }

    /// A long line's window is placed by the match as searched, even one on its `\r`,
    /// and cut only between characters.
    #[test]
    fn long_line_windows_follow_the_match_and_character_boundaries() {
        let root = tempfile::tempdir().unwrap();
        std::fs::write(
            root.path().join("crlf.txt"),
            format!("{}end\r\n", "x".repeat(2000)),
        )
        .unwrap();
        // The seven-byte match ends where the window's end lands inside a character.
        std::fs::write(
            root.path().join("wide.txt"),
            format!("{}needles{}\n", "é".repeat(1000), "é".repeat(1000)),
        )
        .unwrap();
        let args = json!({"pattern":"end\\r$|needles"});
        let (files, end) = searched(root.path(), root.path(), &args);
        end.unwrap();
        let excerpt = |name: &str| {
            let lines = files.iter().find_map(|file| match file {
                SearchEvent::File { path, lines } if path == name => Some(lines),
                _ => None,
            });
            let [line] = lines.unwrap().as_slice() else {
                panic!("{name}");
            };
            line.excerpt.clone()
        };
        let crlf = excerpt("crlf.txt");
        assert!(crlf.cut_before && !crlf.cut_after && crlf.text.ends_with("end"));
        assert_eq!(crlf.length, Some(2003));
        let wide = excerpt("wide.txt");
        assert!(wide.text.contains("needles") && !wide.text.contains('\u{FFFD}'));
        // Malformed bytes neither widen the window nor grow it in replacement characters.
        let mut malformed = vec![0x80; 5000];
        malformed.extend_from_slice(b"needles");
        malformed.extend(std::iter::repeat_n(0x80, 5000));
        malformed.push(b'\n');
        std::fs::write(root.path().join("malformed.txt"), malformed).unwrap();
        let found = search(root.path(), root.path(), json!({"pattern":"needles"}));
        let [malformed] = found["malformed.txt"].as_slice() else {
            panic!("{found:?}");
        };
        assert!(malformed.contains("needles"), "{malformed}");
        assert!(
            malformed.len() <= 5 * MATCH_CONTEXT_BYTES,
            "{}",
            malformed.len()
        );
    }

    #[test]
    fn glob_and_search_follow_the_same_visibility_rules() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        // Walk order, contents, hidden, ignored. The binary has a matching
        // first line and is eligible for every walk, but never contributes matches.
        let files = [
            (".config/.b.yaml", "Needle", true, false),
            (".config/a.yaml", "Needle", true, false),
            (".git/config", "Needle", true, false),
            (".gitignore", "/src/generated.rs\nbuild/", true, false),
            (".ignore", "skip.rs", true, false),
            ("build/.hidden", "Needle", true, true),
            ("build/generated", "Needle", false, true),
            ("src/.cache/c", "Needle", true, false),
            ("src/binary.rs", "Needle\n\0hidden", false, false),
            ("src/generated.rs", "Needle", false, true),
            ("src/lower.rs", "needle", false, false),
            ("src/nested/file.rs", "Needle", false, false),
            ("src/skip.rs", "Needle", false, true),
            ("src/skip.txt", "Needle", false, false),
            ("src/upper.rs", "Needle", false, false),
        ];
        for (path, text, ..) in files {
            let path = root.join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, format!("{text}\n")).unwrap();
        }
        for hidden in [false, true] {
            for no_ignore in [false, true] {
                let visible = files
                    .into_iter()
                    .filter(|&(_, _, dot, ignored)| (!dot || hidden) && (!ignored || no_ignore));
                let pattern = if hidden == no_ignore { "**/*" } else { "*" };
                let args = json!({"pattern":pattern, "hidden":hidden, "no_ignore":no_ignore});
                let paths = visible.clone().map(|(path, ..)| path);
                assert_eq!(glob(root, root, args), Vec::from_iter(paths));
                let args = json!({"pattern":"Needle", "case":"smart", "glob":[pattern],
                    "hidden":hidden, "no_ignore":no_ignore});
                let matches = visible
                    .filter(|&(_, text, ..)| text == "Needle")
                    .map(|(path, ..)| (path.to_owned(), vec!["1: Needle".to_owned()]));
                assert_eq!(search(root, root, args), BTreeMap::from_iter(matches));
            }
        }

        // A named hidden root or literal prefix does not expose hidden children.
        let config = root.join(".config");
        for (at, pattern) in [(config.as_path(), "*.yaml"), (root, ".config/*.yaml")] {
            assert_eq!(
                glob(root, at, json!({"pattern":pattern})),
                [".config/a.yaml"]
            );
        }
        let matches = search(root, &config, json!({"pattern":"needle"}));
        assert_eq!(matches.keys().collect::<Vec<_>>(), [".config/a.yaml"]);
        let args = json!({"pattern":"needle", "glob":["src/.cache/*"]});
        assert_eq!(
            search(root, root, args).into_keys().collect::<Vec<_>>(),
            ["src/.cache/c"]
        );

        // A subdirectory inherits both ignores but roots its own globs.
        let src = root.join("src");
        let paths = glob(root, &src, json!({"pattern":"*.rs"}));
        assert_eq!(
            paths,
            [
                "src/binary.rs",
                "src/lower.rs",
                "src/nested/file.rs",
                "src/upper.rs"
            ]
        );
        let args = json!({"pattern":"needle", "glob":["*.rs", "!nested/*.rs"]});
        let matches = search(root, &src, args);
        assert_eq!(
            matches.keys().collect::<Vec<_>>(),
            ["src/lower.rs", "src/upper.rs"]
        );
        assert!(glob(root, root, json!({"pattern":"*.missing"})).is_empty());
    }
}
