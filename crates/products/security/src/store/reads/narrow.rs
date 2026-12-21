//! What a search's arguments require of the text they match, as trigrams of that text folded
//! to one case: the search index holds each live node's folded text by trigram, and a search
//! reads only the nodes holding what it requires.
//!
//! A requirement only ever narrows to a superset of the matches: each rule here states what
//! every match holds, or less, never more. A part that states nothing leaves every node to be
//! read.

use indexmap::IndexSet;
use regex_syntax::hir::{ClassUnicode, ClassUnicodeRange, Hir, HirKind, literal::Extractor};

/// The most strings a part of a pattern is followed through as, before its neighbours are
/// required apart from it.
const EXACT: usize = 8;

/// The trigrams a search asks the index for where thinning them allows: the index reads the
/// list of nodes holding each one, in every segment it keeps.
const TERMS: usize = 96;

/// Each nested alternative can leave a parenthesis and two operands with their operators
/// on FTS5's 100-entry parser stack. Leave deeper queries to the matcher alone.
const NESTING: usize = 12;

type Gram = [char; 3];

/// `c` as the index holds it and as a search asks for it: the least character of its simple
/// case-folding orbit by the regex engine's own tables, so a character a case-insensitive
/// pattern matches folds to what one of the pattern's own does. The index's tokenizer ends a
/// text at a NUL, which therefore folds to a character it reads.
pub(super) fn fold(c: char) -> char {
    match c {
        '\0' => char::REPLACEMENT_CHARACTER,
        c if c.is_ascii() => c.to_ascii_uppercase(),
        c => {
            let mut orbit = ClassUnicode::new([ClassUnicodeRange::new(c, c)]);
            orbit.case_fold_simple();
            orbit.ranges()[0].start()
        }
    }
}

/// What a text must hold: every trigram of `all`, in the order first required, and for each
/// list of `either` what one of its alternatives needs. Nothing when both are empty.
#[derive(Debug, Default)]
pub(super) struct Needs {
    all: IndexSet<Gram>,
    either: Vec<Vec<Needs>>,
}

impl Needs {
    /// Every trigram of `text`, already folded: a text holding it holds each of them.
    fn of(text: Vec<char>) -> Self {
        Self {
            all: text.array_windows().copied().collect(),
            either: Vec::new(),
        }
    }

    fn nothing(&self) -> bool {
        self.all.is_empty() && self.either.is_empty()
    }

    pub(super) fn and(mut self, other: Self) -> Self {
        self.all.extend(other.all);
        self.either.extend(other.either);
        self
    }

    /// What a text matching one of `alternatives` holds: the trigrams they all need, and what
    /// one of them needs beyond those, unless one needs no more.
    fn any(mut alternatives: Vec<Self>) -> Self {
        if alternatives.len() < 2 {
            return alternatives.pop().unwrap_or_default();
        }
        let mut needs = Self::default();
        for gram in &alternatives[0].all {
            if alternatives[1..]
                .iter()
                .all(|other| other.all.contains(gram))
            {
                needs.all.insert(*gram);
            }
        }
        for alternative in &mut alternatives {
            alternative.all.retain(|gram| !needs.all.contains(gram));
            if alternative.nothing() {
                return needs;
            }
        }
        needs.either.push(alternatives);
        needs
    }

    /// How many nonempty lists share the term budget, if they fit within `depth` levels.
    fn lists(&self, depth: usize) -> Option<usize> {
        let mut lists = usize::from(!self.all.is_empty());
        for needs in self.either.iter().flatten() {
            lists += needs.lists(depth.checked_sub(1)?)?;
        }
        Some(lists)
    }

    /// Spread the selected trigrams evenly: neighbours overlap, so the ones apart tell most.
    fn grams(&self, cap: usize) -> impl Iterator<Item = &Gram> {
        let len = self.all.len();
        (0..len.min(cap)).map(move |i| {
            let index = match cap {
                1 => len / 2,
                _ if len <= cap => i,
                _ => i * (len - 1) / (cap - 1),
            };
            &self.all[index]
        })
    }

    /// Share the term budget among the lists, keeping at least one trigram per list. Scan
    /// instead if the expression nests too deeply or requires nothing.
    pub(super) fn query(self) -> Option<String> {
        let cap = TERMS.checked_div(self.lists(NESTING)?)?;
        let mut query = String::new();
        self.write(&mut query, cap.max(1));
        Some(query)
    }

    fn write(&self, query: &mut String, cap: usize) {
        let mut and = "";
        for gram in self.grams(cap) {
            query.push_str(and);
            and = " AND ";
            query.push('"');
            for &c in gram {
                query.push(c);
                if c == '"' {
                    query.push('"');
                }
            }
            query.push('"');
        }
        // AND binds more tightly than OR, so only disjunctions need parentheses.
        for alternatives in &self.either {
            query.push_str(and);
            and = " AND ";
            query.push('(');
            let mut or = "";
            for alternative in alternatives {
                query.push_str(or);
                or = " OR ";
                alternative.write(query, cap);
            }
            query.push(')');
        }
    }
}

/// One of a few folded strings, or just what must occur somewhere in a match.
enum Part {
    Exact(Vec<Vec<char>>),
    Needs(Needs),
}

fn distinct(mut strings: Vec<Vec<char>>) -> Vec<Vec<char>> {
    strings.sort_unstable();
    strings.dedup();
    strings
}

/// A folded case-insensitive word usually adds one character at a time. Extend in place
/// rather than copying every prefix. Multiple tails can create duplicate strings.
fn append(heads: &mut Vec<Vec<char>>, tails: &[Vec<char>]) {
    if let [tail] = tails {
        for head in heads {
            head.extend_from_slice(tail);
        }
    } else {
        let joined = heads.iter().flat_map(|head| {
            tails
                .iter()
                .map(move |tail| [head.as_slice(), tail].concat())
        });
        *heads = distinct(joined.collect());
    }
}

impl Part {
    fn needs(self) -> Needs {
        match self {
            Self::Exact(strings) => Needs::any(strings.into_iter().map(Needs::of).collect()),
            Self::Needs(needs) => needs,
        }
    }

    fn any(parts: impl IntoIterator<Item = Self>) -> Self {
        let mut strings = Vec::new();
        let mut alternatives = Vec::new();
        for part in parts {
            match part {
                Self::Exact(words) => strings.extend(words),
                Self::Needs(needs) => alternatives.push(needs),
            }
        }
        let strings = distinct(strings);
        if alternatives.is_empty() && strings.len() <= EXACT {
            return Self::Exact(strings);
        }
        alternatives.extend(strings.into_iter().map(Needs::of));
        Self::Needs(Needs::any(alternatives))
    }
}

/// Extract literals at the leaves: whole-pattern extraction stops at an unknown prefix and
/// expands a case-insensitive word into all its spellings before we can fold them together.
fn part(hir: &Hir) -> Part {
    match hir.kind() {
        HirKind::Empty | HirKind::Look(_) | HirKind::Literal(_) | HirKind::Class(_) => {
            let seq = Extractor::new()
                .limit_class(4 * EXACT) // Up to four characters share a simple fold.
                .limit_literal_len(usize::MAX)
                .extract(hir);
            let Some(literals) = seq.literals() else {
                return Part::Needs(Needs::default());
            };
            let strings = literals.iter().map(|literal| {
                let text = std::str::from_utf8(literal.as_bytes()).expect("UTF-8 regex");
                text.chars().map(fold).collect()
            });
            Part::Exact(distinct(strings.collect()))
        }
        HirKind::Capture(capture) => part(&capture.sub),
        HirKind::Repetition(rep) => match (rep.min, rep.max) {
            (0, Some(1)) => Part::any([part(&rep.sub), Part::Exact(vec![Vec::new()])]),
            (0, _) => Part::Needs(Needs::default()),
            _ => Part::Needs(part(&rep.sub).needs()),
        },
        HirKind::Alternation(parts) => Part::any(parts.iter().map(part)),
        HirKind::Concat(parts) => {
            // Keep joining neighbours while the product is small. At each break, require
            // the run so far independently, then start a new run with the next part.
            let mut needs: Option<Needs> = None;
            let mut run = part(&parts[0]);
            for next in parts[1..].iter().map(part) {
                if let (Part::Exact(heads), Part::Exact(tails)) = (&mut run, &next)
                    && heads.len() * tails.len() <= EXACT
                {
                    append(heads, tails);
                } else {
                    needs = Some(needs.unwrap_or_default().and(run.needs()));
                    run = next;
                }
            }
            match needs {
                Some(needs) => Part::Needs(needs.and(run.needs())),
                None => run,
            }
        }
    }
}

/// What every text a regex built from `pattern` finds a match in holds, the regex read as its
/// builder reads it by default.
pub(super) fn pattern(pattern: &str) -> Needs {
    regex_syntax::parse(pattern).map_or_else(|_| Needs::default(), |hir| part(&hir).needs())
}

/// What every path the gitignore-style `glob` matches holds: each run of its plain characters
/// between wildcards and separators, a space ending one because trailing ones are not part of
/// the glob. A glob with a class, alternates or an escape needs nothing: what those leave of
/// its text is its parser's to say.
pub(super) fn glob(glob: &str) -> Needs {
    if glob.contains(['[', '{', '\\']) {
        return Needs::default();
    }
    (glob.split(['*', '?', '/', ' '])).fold(Needs::default(), |needs, run| {
        needs.and(Needs::of(run.chars().map(fold).collect()))
    })
}

#[cfg(test)]
pub(super) mod tests {
    use std::collections::HashSet;

    use ignore::overrides::OverrideBuilder;
    use regex::Regex;
    use regex_syntax::hir::Class;

    use super::*;

    /// A fixed sequence of numbers that looks random.
    pub(in crate::store::reads) struct Dice(pub(in crate::store::reads) u64);

    impl Dice {
        pub(in crate::store::reads) fn below(&mut self, sides: usize) -> usize {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            (self.0 % sides as u64) as usize
        }

        pub(in crate::store::reads) fn pick<'a, T: ?Sized>(&mut self, of: &[&'a T]) -> &'a T {
            of[self.below(of.len())]
        }

        fn text(&mut self, most: usize) -> String {
            (0..self.below(most + 1))
                .map(|_| *self.pick(&LETTERS))
                .collect()
        }
    }

    /// Letters whose cases fold across scripts and beyond ASCII, with what breaks a word.
    const LETTERS: [&char; 14] = [
        &'a',
        &'A',
        &'b',
        &'k',
        &'K',
        &'\u{212A}',
        &'s',
        &'ſ',
        &'σ',
        &'ς',
        &'Σ',
        &' ',
        &'-',
        &'\0',
    ];

    /// A pattern of `depth` nested parts over [`LETTERS`].
    pub(in crate::store::reads) fn generated(dice: &mut Dice, depth: usize) -> String {
        let part = |dice: &mut Dice| generated(dice, depth.saturating_sub(1));
        match dice.below(if depth == 0 { 3 } else { 9 }) {
            0..3 => regex::escape(&format!("{}{}", dice.pick(&LETTERS), dice.text(4))),
            3 => format!("{}|{}", part(dice), part(dice)),
            4 => {
                let times = dice.pick(&["", "?", "*", "+", "{2,3}", "{0,1}"]);
                format!("({}){times}", part(dice))
            }
            5 => {
                let between = dice.pick(&[".*", ".", ".?", "[ab]", "[^k]", "[a-s]", "\\b", "\\s+"]);
                format!("{}{between}{}", part(dice), part(dice))
            }
            6 => format!("(?i){}", part(dice)),
            7 => format!("(?i:{}){}", part(dice), part(dice)),
            _ => format!(
                "{}{}{}",
                dice.pick(&["^", ""]),
                part(dice),
                dice.pick(&["$", ""])
            ),
        }
    }

    /// A text `hir` matches, any anchors and boundaries in it aside.
    fn matching(hir: &Hir, dice: &mut Dice) -> String {
        match hir.kind() {
            HirKind::Empty | HirKind::Look(_) | HirKind::Class(Class::Bytes(_)) => String::new(),
            HirKind::Literal(literal) => String::from_utf8_lossy(&literal.0).into_owned(),
            HirKind::Class(Class::Unicode(class)) => {
                let ranges = class.ranges();
                let Some(range) = ranges.get(dice.below(ranges.len().max(1))) else {
                    return String::new();
                };
                let within = dice.below(range.end() as usize - range.start() as usize + 1);
                char::from_u32(range.start() as u32 + within as u32)
                    .unwrap_or(range.start())
                    .to_string()
            }
            HirKind::Capture(capture) => matching(&capture.sub, dice),
            HirKind::Repetition(repetition) => (0..repetition.min as usize + dice.below(2))
                .map(|_| matching(&repetition.sub, dice))
                .collect(),
            HirKind::Concat(parts) => parts.iter().map(|part| matching(part, dice)).collect(),
            HirKind::Alternation(alternatives) => {
                matching(&alternatives[dice.below(alternatives.len())], dice)
            }
        }
    }

    /// Whether a text holds what `needs` asks, as the index decides it of its rows.
    fn held(needs: &Needs, text: &str, cap: usize) -> bool {
        fn holds(needs: &Needs, grams: &HashSet<Gram>, cap: usize) -> bool {
            needs.grams(cap).all(|gram| grams.contains(gram))
                && (needs.either.iter())
                    .all(|alternatives| alternatives.iter().any(|needs| holds(needs, grams, cap)))
        }
        let folded: Vec<char> = text.chars().map(fold).collect();
        holds(needs, &folded.array_windows().copied().collect(), cap)
    }

    #[test]
    fn both_sides_of_a_wildcard_narrow_across_folded_alternatives() {
        let needs = pattern("(?i).*(di|ma)sk.*(read|write).*");
        assert!(held(&needs, "diſK read", TERMS));
        assert!(held(&needs, "MASK WRITE", TERMS));
        assert!(!held(&needs, "read write", TERMS));
        assert!(!held(&needs, "disk mask", TERMS));
    }

    /// Whatever the pattern or glob, a text it matches holds what it is said to need, however
    /// thinned: over generated patterns with texts built to match them, in any context, and
    /// generated globs with paths built to match them.
    #[test]
    fn a_match_holds_what_its_arguments_need() {
        let mut dice = Dice(0x5EA2C4);
        let (mut matched, mut needing) = (0, 0);
        for _ in 0..600 {
            let source = generated(&mut dice, 3);
            let (Ok(regex), Ok(hir)) = (Regex::new(&source), regex_syntax::parse(&source)) else {
                continue;
            };
            let needs = pattern(&source);
            for _ in 0..4 {
                let text = [dice.text(3), matching(&hir, &mut dice), dice.text(3)].concat();
                if !regex.is_match(&text) {
                    continue;
                }
                matched += 1;
                needing += usize::from(!needs.nothing());
                assert!(
                    held(&needs, &text, usize::MAX) && held(&needs, &text, 1 + dice.below(4)),
                    "{source:?} matches {text:?}, which lacks {needs:?}"
                );
            }
        }
        assert!(
            matched > 1_000 && needing > 500,
            "{matched} matched, {needing} needing"
        );

        let (mut matched, mut needing) = (0, 0);
        for _ in 0..4_000 {
            // Each part of a glob with a text it matches.
            let parts: [(&str, &[&str]); 16] = [
                ("ab", &["ab"]),
                ("src", &["src"]),
                ("ring.c", &["ring.c"]),
                ("Ab c", &["Ab c"]),
                ("/", &["/"]),
                ("/", &["/"]),
                ("*", &["", "x", "ring"]),
                ("**/", &["", "x/", "x/yz/"]),
                ("/**", &["/x", "/x/y"]),
                ("?", &["x", "é"]),
                ("[a-c]", &["a", "c"]),
                ("[!a]", &["b", "]"]),
                ("{ab,c*}", &["ab", "c", "cxy"]),
                ("\\*", &["*"]),
                ("\\[x", &["[x"]),
                (" ", &[" ", ""]),
            ];
            let (mut source, mut path) = (String::new(), String::new());
            for _ in 0..1 + dice.below(5) {
                let (part, texts) = parts[dice.below(parts.len())];
                source.push_str(part);
                path.push_str(dice.pick(texts));
            }
            let path = format!("{}{path}", dice.pick(&["", "", "top/", "./", "/"]));
            let mut builder = OverrideBuilder::new("");
            let Ok(matcher) = builder.add(&source).and_then(|builder| builder.build()) else {
                continue;
            };
            if !matcher.matched(&path, false).is_whitelist() {
                continue;
            }
            matched += 1;
            let needs = glob(&source);
            needing += usize::from(!needs.nothing());
            assert!(
                held(&needs, &path, usize::MAX),
                "{source:?} matches {path:?}, which lacks {needs:?}"
            );
        }
        assert!(
            matched > 1_000 && needing > 100,
            "{matched} matched, {needing} needing"
        );
    }
}
