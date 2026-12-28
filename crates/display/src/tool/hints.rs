//! What a front end shows of a tool call: builtin hints and generic fallbacks share one
//! table.
use super::names::{AGENT, SCRIPT};
use crate::agent::QuestionHeader;
use crate::code::Language;
use crate::job::{JobRole, JobSpec};
use crate::provider::protocol::ToolCall;
use serde_json::Value;
use skyhook_config::target::TargetRef;
use skyhook_tools::output::FieldPointer;
use std::borrow::Cow;
use {Emphasis::*, Hint::*, Syntax::*};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Syntax {
    /// Shown as written, without highlighting.
    Verbatim,
    /// Formatted when it holds a JSON container, otherwise plain.
    Detect,
    /// A JSON document: formatted when it parses, highlighted as JSON either way.
    Json,
    /// Model-written prose, laid out as Markdown.
    Markdown,
    Named(&'static str),
    /// The file type of the path in the call's argument of this name.
    Path(&'static str),
}

impl Syntax {
    pub fn detects_json(self) -> bool {
        matches!(self, Detect | Json)
    }
}

/// How a literal source argument reads as a change.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Emphasis {
    Plain,
    Removed,
    Added,
}

#[derive(Clone, Copy)]
enum Hint {
    /// An argument whose value summarizes the job in its header.
    Summary(&'static str),
    /// A source workflow whose calls are shown beneath it.
    Script,
    /// An argument holding literal source, never prose.
    Source(&'static str, Syntax, Emphasis),
    /// A result text field shown as its own labelled block.
    Text(&'static str, &'static str, Syntax),
    /// The call starts a child agent on its `target` argument's target.
    ChildTarget,
    /// A result field that says how the job went, as an exit status.
    Outcome(&'static str),
    /// The call reaches out from where it runs, rather than working in a directory there.
    Reaches,
}

/// Rows for a specific tool precede the rows for every tool, so they win.
const HINTS: &[(Option<&str>, Hint)] = &[
    (Some(AGENT), ChildTarget),
    (Some(AGENT), Text("reply", "Reply", Markdown)),
    (Some(SCRIPT), Script),
    (Some("search"), Summary("pattern")),
    (Some("glob"), Summary("pattern")),
    (Some("fetch"), Summary("url")),
    (Some(SCRIPT), Source("source", Named("js"), Plain)),
    (Some("exec"), Source("command", Named("sh"), Plain)),
    (Some("exec"), Outcome("exit")),
    (Some("copy"), Summary("to")),
    (Some("write"), Source("content", Path("path"), Plain)),
    (Some("replace"), Source("old", Path("path"), Removed)),
    (Some("replace"), Source("new", Path("path"), Added)),
    (Some("read"), Text("content", "File content", Path("path"))),
    (Some("fetch"), Reaches),
    (None, Summary("command")),
    (None, Summary("path")),
    (None, Summary("pattern")),
    (None, Source("command", Verbatim, Plain)),
    (None, Source("commands", Verbatim, Plain)),
    (None, Source("source", Verbatim, Plain)),
    (None, Source("script", Verbatim, Plain)),
    (None, Source("code", Verbatim, Plain)),
    (None, Source("content", Verbatim, Plain)),
    (None, Source("old", Verbatim, Removed)),
    (None, Source("new", Verbatim, Added)),
    (None, Text("content", "File content", Verbatim)),
    (None, Text("stdout", "stdout", Detect)),
    (None, Text("stderr", "stderr", Detect)),
    (None, Text("console", "Console", Detect)),
];

fn rows(tool: &str) -> impl Iterator<Item = Hint> {
    let rows = HINTS
        .iter()
        .filter(move |(only, _)| only.is_none_or(|only| only == tool));
    rows.map(|(_, hint)| *hint)
}

/// Whether a call of `tool`, even before admission, starts a child agent.
pub fn starts_child(tool: &str) -> bool {
    rows(tool).any(|hint| matches!(hint, Hint::ChildTarget))
}

/// Whether a call of `tool` reaches out from where it runs, rather than working in a
/// directory there.
pub fn reaches(tool: &str) -> bool {
    rows(tool).any(|hint| matches!(hint, Hint::Reaches))
}

/// What a finished job of `tool` says of how it went, read from its `result`.
pub fn outcome(tool: &str, result: &Value) -> Option<crate::job::Outcome> {
    rows(tool).find_map(|hint| match hint {
        Hint::Outcome(field) => {
            let status = serde_json::from_value(result.get(field)?.clone()).ok()?;
            Some(crate::job::Outcome::Exit(status))
        }
        _ => None,
    })
}

/// What follows a call's literal tool name. A script has its own subject so a
/// compact row can show the count of its calls in place of the description.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Subject {
    Text(String),
    Path(String),
    Question(QuestionHeader),
    Script,
}

impl Subject {
    pub fn text(&self) -> &str {
        match self {
            Self::Text(text) | Self::Path(text) => text,
            Self::Question(header) => header.as_str(),
            Self::Script => "JavaScript workflow",
        }
    }

    /// The directory prefix and the rest of the first line. Paths can belong
    /// to a different OS than the front end's.
    pub fn first_line(&self) -> (&str, &str) {
        let line = self.text().lines().next().unwrap_or_default().trim();
        if matches!(self, Self::Path(_))
            && let Some(at) = line.rfind(['/', '\\'])
        {
            return line.split_at(at + 1);
        }
        ("", line)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ToolSummary {
    /// A named target, never the session root.
    pub target: Option<String>,
    pub subject: Subject,
}

fn child(name: Option<&str>, prompt: Option<&str>) -> Subject {
    let text = [name, prompt]
        .into_iter()
        .flatten()
        .map(str::trim)
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join(" · ");
    Subject::Text(text)
}

fn subject<'a>(tool: &str, get: impl Fn(&str) -> Option<&'a Value>) -> Subject {
    rows(tool)
        .find_map(|hint| match hint {
            Script => Some(Subject::Script),
            Summary(argument) => match get(argument)? {
                Value::String(text) if argument == "path" => Some(Subject::Path(text.clone())),
                Value::String(text) => Some(Subject::Text(text.clone())),
                // A path on a target, as each end of a copy is.
                Value::Object(held) => {
                    let path = held.get("path")?.as_str()?;
                    Some(Subject::Path(path.to_owned()))
                }
                Value::Array(words) => {
                    let words = words.iter().filter_map(Value::as_str);
                    Some(Subject::Text(words.collect::<Vec<_>>().join(" ")))
                }
                _ => None,
            },
            _ => None,
        })
        .unwrap_or_else(|| Subject::Text(String::new()))
}

impl JobSpec {
    /// An admitted job records where it runs, including a child agent's target.
    pub fn summary(&self) -> ToolSummary {
        let argument = |key: &str| self.arguments.get(key)?.as_str();
        let subject = match self.role {
            JobRole::Agent => child(
                self.name.as_ref().map(|name| name.as_str()),
                argument("prompt"),
            ),
            JobRole::Question => argument("header")
                .and_then(|header| header.parse().ok())
                .map_or_else(|| Subject::Text(String::new()), Subject::Question),
            JobRole::Script => Subject::Script,
            JobRole::Tool | JobRole::Wait => subject(&self.tool, |key| self.arguments.get(key)),
        };
        ToolSummary {
            target: self.location.target.name().map(ToString::to_string),
            subject,
        }
    }
}

impl ToolCall {
    /// A call without a job has only its arguments. A target refused on
    /// admission still shows as requested.
    pub fn summary(&self, caller: Option<&TargetRef>) -> ToolSummary {
        if starts_child(self.name()) {
            let argument = |key: &str| self.arguments().get(key)?.as_str();
            let target = match argument("target") {
                Some(requested) => match requested.parse::<TargetRef>() {
                    Ok(target) => target.name().map(ToString::to_string),
                    Err(_) => Some(requested.to_owned()),
                },
                None => caller.and_then(TargetRef::name).map(ToString::to_string),
            };
            return ToolSummary {
                target,
                subject: child(argument("name"), argument("prompt")),
            };
        }
        ToolSummary {
            target: None,
            subject: subject(self.name(), |key| self.arguments().get(key)),
        }
    }
}

/// A call's tool and arguments, which select its hints.
#[derive(Clone, Copy)]
pub struct Hints<'a> {
    tool: &'a str,
    args: &'a Value,
}

impl<'a> Hints<'a> {
    pub fn new(tool: &'a str, args: &'a Value) -> Self {
        Self { tool, args }
    }

    pub fn args(self) -> &'a Value {
        self.args
    }

    fn rows(self) -> impl Iterator<Item = Hint> + 'a {
        rows(self.tool)
    }

    pub fn script(self) -> bool {
        self.rows().any(|hint| matches!(hint, Script))
    }

    /// The call's arguments as a front end shows them under [`ARGUMENTS`]: each member or
    /// item in the order the call gives them, a list's items numbered, an argument holding
    /// source as that source; none where the call has none, which [`NO_ARGUMENTS`] says.
    pub fn arguments(self) -> Option<Shown<'a>> {
        let none = self.args.as_object().is_some_and(serde_json::Map::is_empty);
        (!none).then(|| self.shown(self.args, false))
    }

    /// A literal ancestor keeps its descendants literal; lack of syntax never turns literal
    /// data into prose.
    fn shown(self, value: &'a Value, literal: bool) -> Shown<'a> {
        let entries: Vec<(String, &Value)> = match value {
            Value::Object(members) if !members.is_empty() => (members.iter())
                .map(|(name, value)| (name.replace('\n', " "), value))
                .collect(),
            Value::Array(items) if !items.is_empty() => (items.iter().enumerate())
                .map(|(index, value)| (format!("{}.", index + 1), value))
                .collect(),
            value => return scalar(value, literal),
        };
        let entries = entries.into_iter().map(|(name, value)| {
            let source = self.source(&name);
            let value = match (source, value) {
                (Some((language, emphasis)), Value::String(text)) => Shown::Source {
                    text,
                    language,
                    emphasis,
                },
                (source, value) => self.shown(value, literal || source.is_some()),
            };
            Argument { name, value }
        });
        Shown::Fields(entries.collect())
    }

    /// The language and change emphasis of a literal source argument.
    pub fn source(self, argument: &str) -> Option<(Option<Language>, Emphasis)> {
        self.rows().find_map(|hint| match hint {
            Hint::Source(name, syntax, emphasis) if name == argument => {
                Some((self.language(syntax), emphasis))
            }
            _ => None,
        })
    }

    /// Result text fields as `(field, label, syntax)`, each field by the first row naming it.
    pub fn texts(self) -> impl Iterator<Item = (&'static str, &'static str, Syntax)> {
        let mut named = Vec::new();
        self.rows().filter_map(move |hint| match hint {
            Hint::Text(field, label, syntax) if !named.contains(&field) => {
                named.push(field);
                Some((field, label, syntax))
            }
            _ => None,
        })
    }

    /// A saved output field's syntax; the whole document is JSON, and so is
    /// a result of undeclared syntax.
    pub fn field_syntax(self, field: &FieldPointer) -> Syntax {
        let result = FieldPointer::result();
        let mut texts = self.texts();
        match texts.find(|(name, ..)| result.property(name) == *field) {
            Some((.., syntax)) => syntax,
            None if *field == result || field.is_root() => Json,
            None => Detect,
        }
    }

    /// What a text of `syntax` is written in, where it is code: by its tool, or by the file it
    /// is of, which its call names. Every front end colours a tool's views by this.
    pub fn language(self, syntax: Syntax) -> Option<Language> {
        match syntax {
            Verbatim | Detect | Markdown => None,
            Json => Some(Language::Named("json".into())),
            Named(language) => Some(Language::Named(language.into())),
            Path(argument) => Language::file(self.args[argument].as_str().unwrap_or_default()),
        }
    }
}

/// What heads a call's arguments.
pub const ARGUMENTS: &str = "Arguments";
/// What a call with no arguments shows under [`ARGUMENTS`].
pub const NO_ARGUMENTS: &str = "No arguments";

/// One of a call's arguments as a front end shows it, under its name or its item's number,
/// which is one line.
#[derive(Clone, Debug, PartialEq)]
pub struct Argument<'a> {
    pub name: String,
    pub value: Shown<'a>,
}

impl Emphasis {
    pub fn label(self, name: &str) -> Cow<'_, str> {
        match self {
            Removed => format!("{name} (removed)").into(),
            Added => format!("{name} (added)").into(),
            Plain => Cow::Borrowed(name),
        }
    }
}

impl Argument<'_> {
    /// Its name, saying how a source reads as a change.
    pub fn label(&self) -> Cow<'_, str> {
        match self.value {
            Shown::Source { emphasis, .. } => emphasis.label(&self.name),
            _ => Cow::Borrowed(&self.name),
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum Shown<'a> {
    /// Literal source, in its language where it has one.
    Source {
        text: &'a str,
        language: Option<Language>,
        emphasis: Emphasis,
    },
    /// Text a model wrote, laid out as prose.
    Prose(Cow<'a, str>),
    /// A value shown exactly as written.
    Literal(Cow<'a, str>, Literal),
    /// An object's members or a list's items.
    Fields(Vec<Argument<'a>>),
}

impl Shown<'_> {
    /// Whether it is one line, shown beside its label rather than under it.
    pub fn beside(&self) -> bool {
        match self {
            Self::Prose(text) | Self::Literal(text, _) => !text.contains('\n'),
            Self::Source { .. } | Self::Fields(_) => false,
        }
    }
}

/// What a literal value is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Literal {
    Text,
    Number,
    Constant,
    /// An empty list or object, which shows as words saying so.
    Empty,
}

fn scalar(value: &Value, literal: bool) -> Shown<'_> {
    let (text, kind): (Cow<'_, str>, _) = match value {
        Value::String(text) => {
            let text = match text.as_str() {
                "" => "(empty text)",
                text => text,
            };
            if !literal {
                return Shown::Prose(text.into());
            }
            (text.into(), Literal::Text)
        }
        Value::Null => ("none".into(), Literal::Constant),
        Value::Bool(value) => (value.to_string().into(), Literal::Constant),
        Value::Number(value) => (value.to_string().into(), Literal::Number),
        Value::Array(_) => ("(empty list)".into(), Literal::Empty),
        Value::Object(_) => ("(empty object)".into(), Literal::Empty),
    };
    Shown::Literal(text, kind)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::job::Outcome;
    use serde_json::json;
    use skyhook_base::process::ExitStatus::{Exited, Terminated};

    #[test]
    fn summaries_distinguish_paths_from_patterns_urls_and_commands() {
        let summary = |tool: &str, args| {
            ToolCall::new("c", tool, args)
                .unwrap()
                .summary(None)
                .subject
        };
        let pattern = json!({"path":"src", "pattern":"a/b"});
        for tool in ["search", "glob"] {
            assert_eq!(summary(tool, pattern.clone()).first_line(), ("", "a/b"));
        }
        let url = json!({"url":"https://example.org/a"});
        assert_eq!(
            summary("fetch", url).first_line(),
            ("", "https://example.org/a")
        );
        let path = json!({"path":r"dir\file"});
        assert_eq!(summary("read", path).first_line(), (r"dir\", "file"));
        let copy = json!({"from":{"path":"out"}, "to":{"path":r"backup\out"}});
        assert_eq!(summary("copy", copy).first_line(), (r"backup\", "out"));
        let command = "cd crates/web\ncargo test --lib";
        let exec = summary("exec", json!({"command":command}));
        assert_eq!(exec.text(), command);
        assert_eq!(exec.first_line(), ("", "cd crates/web"));
        assert_eq!(summary("script", json!({})), Subject::Script);
    }

    #[test]
    fn a_child_summary_uses_the_recorded_target_once_admitted() {
        let mut spec = crate::job::tests::spec("agent");
        spec.role = JobRole::Agent;
        spec.arguments = json!({"prompt":"inspect", "target":"bad name"});
        let before = ToolCall::new("c", &spec.tool, spec.arguments.clone())
            .unwrap()
            .summary(None);
        assert_eq!(before.target.as_deref(), Some("bad name"));
        spec.name = Some("review".parse().unwrap());
        spec.location.target = "worker".parse().unwrap();
        let summary = spec.summary();
        assert_eq!(summary.target.as_deref(), Some("worker"));
        assert_eq!(summary.subject.text(), "review · inspect");
    }

    /// A command's result tells how its process ended; another tool's tells nothing.
    #[test]
    fn an_exec_results_outcome_is_its_exit_status() {
        let exited = json!({"exit": {"code": 3}, "stdout": ""});
        assert_eq!(outcome("exec", &exited), Some(Outcome::Exit(Exited(3))));
        let killed = json!({"exit": {"signal": 9}});
        assert_eq!(outcome("exec", &killed), Some(Outcome::Exit(Terminated(9))));
        assert_eq!(outcome("read", &exited), None);
    }

    /// A result's text fields are each named once, by the tool's own row where it has one,
    /// and a file's text is in the language its call's path names.
    #[test]
    fn a_tools_own_text_row_names_its_field_and_language() {
        let args = json!({"path": "src/main.rs"});
        let hints = Hints::new("read", &args);
        let texts: Vec<_> = (hints.texts())
            .map(|(field, _, syntax)| (field, hints.language(syntax)))
            .collect();
        let rust = Some(Language::File("main.rs".into()));
        let expected = [
            ("content", rust),
            ("stdout", None),
            ("stderr", None),
            ("console", None),
        ];
        assert_eq!(texts, expected);
    }

    /// A call's arguments show in its own order, a list's items numbered; an argument its
    /// hints call source shows as that source, labelled by the change it reads as, and
    /// everything under a source argument stays literal while other text is prose.
    #[test]
    fn arguments_show_in_order_with_sources_and_literals_marked() {
        let args = json!({
            "path": "src/main.rs",
            "old": "a\nb",
            "new": "",
            "line\nbreak": [],
            "commands": [{"value": "  raw  ", "count": 2, "text": "a\nb"}],
            "nested": {"prose": "two\nlines", "none": null, "flag": true, "empty": {}},
        });
        let Some(Shown::Fields(shown)) = Hints::new("replace", &args).arguments() else {
            panic!("an object's arguments are its members");
        };
        let labels: Vec<_> = shown.iter().map(Argument::label).collect();
        let expected = [
            "path",
            "old (removed)",
            "new (added)",
            "line break",
            "commands",
            "nested",
        ];
        assert_eq!(labels, expected);
        let source = |text, emphasis| Shown::Source {
            text,
            language: Some(Language::File("main.rs".into())),
            emphasis,
        };
        let literal = |text: &'static str, kind| Shown::Literal(text.into(), kind);
        let field = |name: &str, value| Argument {
            name: name.into(),
            value,
        };
        let values: Vec<_> = shown.into_iter().map(|argument| argument.value).collect();
        let expected = [
            Shown::Prose("src/main.rs".into()),
            source("a\nb", Removed),
            source("", Added),
            literal("(empty list)", Literal::Empty),
            Shown::Fields(vec![field(
                "1.",
                Shown::Fields(vec![
                    field("value", literal("  raw  ", Literal::Text)),
                    field("count", literal("2", Literal::Number)),
                    field("text", literal("a\nb", Literal::Text)),
                ]),
            )]),
            Shown::Fields(vec![
                field("prose", Shown::Prose("two\nlines".into())),
                field("none", literal("none", Literal::Constant)),
                field("flag", literal("true", Literal::Constant)),
                field("empty", literal("(empty object)", Literal::Empty)),
            ]),
        ];
        assert_eq!(values, expected);
        let beside: Vec<_> = values.iter().map(Shown::beside).collect();
        assert_eq!(beside, [true, false, false, true, false, false]);
        // A value of more than one line, prose or literal, shows under its label.
        let multiline = [
            Shown::Prose("two\nlines".into()),
            literal("a\nb", Literal::Text),
        ];
        assert!(multiline.iter().all(|value| !value.beside()));
        let empty = json!({"text": ""});
        let Some(Shown::Fields(shown)) = Hints::new("lookup", &empty).arguments() else {
            panic!("an object's arguments are its members");
        };
        assert_eq!(shown[0].value, Shown::Prose("(empty text)".into()));
        // No arguments at all are an empty object, never an empty list of fields.
        let none = json!({});
        assert_eq!(Hints::new("lookup", &none).arguments(), None);
    }
}
