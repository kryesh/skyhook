//! What a front end shows of a job's output, in order, as every front end draws it.
use super::output::OutputPreview;
use super::{JobView, Notice, OutputTruncation, Presentation};
use crate::agent::Question;
use crate::tool::hints::{Hints, Syntax};
use serde::Deserialize;
use serde_json::Value;
use skyhook_tools::output::FieldPointer;
use skyhook_tools::output::json::container;

/// What heads a job's output, once [`headed`] says it shows.
pub const OUTPUT: &str = "Output";

/// Whether a job's output shows under [`OUTPUT`]: once its `view` was read, or a failure of
/// it is `told`; until then there is nothing yet to head.
pub fn headed(view: Option<&JobView>, told: &[&str]) -> bool {
    view.is_some() || !told.is_empty()
}

/// A part of what a job's output shows.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Part<'a> {
    /// What went wrong, said once however often it is told, before what it describes.
    Error(&'a str),
    /// What the output says of how it was captured, never of what it holds.
    Notice(Notice),
    /// A waiting child agent's questions, in place of a result.
    Questions(&'a [Question]),
    /// A page of the output.
    Preview(&'a OutputPreview),
    /// The whole result, where no page of it is shown.
    Result(&'a Value),
    /// What a presentation of the whole result left out of it, and the whole result's shape.
    Cuts {
        truncated: &'a [OutputTruncation],
        shape: Option<&'a Value>,
    },
    /// A capture whose page could not be read, and why.
    Unread {
        field: &'a FieldPointer,
        error: &'a str,
    },
    /// The latest page of a running job's capture follows, of this many lines in all.
    Latest(usize),
}

/// The parts of `view` after the failures `told` of its job, in the order they show.
pub fn parts<'a>(view: Option<&'a JobView>, told: &[&'a str]) -> Vec<Part<'a>> {
    let mut parts = Vec::new();
    let mut said = Vec::new();
    for error in told
        .iter()
        .copied()
        .chain(view.and_then(|view| view.error.as_deref()))
    {
        if !said.contains(&error) {
            said.push(error);
            parts.push(Part::Error(error));
        }
    }
    let Some(view) = view else {
        return parts;
    };
    let presentation = view.presentation.as_ref();
    parts.extend(
        presentation
            .and_then(|presentation| presentation.notice)
            .map(Part::Notice),
    );
    let questions = presentation.map_or(&[][..], Presentation::questions);
    if !questions.is_empty() {
        parts.push(Part::Questions(questions));
    }
    let captures = presentation.map_or(&[][..], Presentation::captures);
    let pages = captures.iter().filter_map(|capture| {
        let page = capture.output.as_deref()?;
        let preview = page.presentation.as_ref().and_then(|p| p.preview.as_ref());
        Some((&capture.field, page, preview))
    });
    match presentation.and_then(|presentation| presentation.preview.as_ref()) {
        // Live output may have no saved whole document yet: its capture pages say more
        // than an empty whole result.
        Some(preview @ OutputPreview::Lines(page))
            if preview.field().is_some_and(FieldPointer::is_root)
                && page.lines().is_empty()
                && pages.clone().any(|(.., page)| page.is_some()) => {}
        Some(preview) => parts.push(Part::Preview(preview)),
        None => {
            parts.extend(view.result.as_ref().map(Part::Result));
            parts.extend(presentation.map(|presentation| Part::Cuts {
                truncated: presentation.truncated(),
                shape: presentation.shape.as_ref(),
            }));
        }
    }
    for (field, page, preview) in pages {
        if let Some(error) = page.error.as_deref().filter(|error| !said.contains(error)) {
            said.push(error);
            parts.push(Part::Unread { field, error });
        }
        if let Some(preview) = preview {
            // A running job's capture pages follow the end of its output.
            if let OutputPreview::Lines(lines) = preview
                && !view.state().is_terminal()
                && let Some(total) = lines.total_lines
                && total > lines.lines().len()
            {
                parts.push(Part::Latest(total));
            }
            parts.push(Part::Preview(preview));
        }
    }
    parts
}

/// A whole result as it shows: what is left of it once the text fields its hints name are
/// taken out, then those fields in the hints' order. A result that is itself a text is that
/// text alone.
#[derive(Clone, Debug, PartialEq)]
pub struct Whole<'a> {
    /// The result apart from its text fields; none where those fields were all of it.
    pub rest: Option<Value>,
    pub texts: Vec<Text<'a>>,
}

/// A text a result holds.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Text<'a> {
    /// The label of the field it is; none for a result that is itself a text.
    pub label: Option<&'static str>,
    pub syntax: Syntax,
    pub text: &'a str,
}

impl<'a> Whole<'a> {
    /// The terminal form omits a null result and null object members.
    pub fn of(hints: Hints<'_>, result: &'a Value) -> Self {
        let mut whole = Self::split(hints, result);
        if let Some(rest) = &mut whole.rest {
            omit_nulls(rest);
            if rest.is_null() || rest.as_object().is_some_and(serde_json::Map::is_empty) {
                whole.rest = None;
            }
        }
        whole
    }

    /// Separate the named text blocks without losing explicit nulls or empty containers.
    pub fn split(hints: Hints<'_>, result: &'a Value) -> Self {
        if let Value::String(text) = result {
            let syntax = Syntax::Detect;
            let texts = vec![Text {
                label: None,
                syntax,
                text,
            }];
            return Self { rest: None, texts };
        }
        let fields: Vec<_> = hints.texts().collect();
        let texts: Vec<_> = (fields.iter())
            .filter_map(|&(field, label, syntax)| {
                let text = result.get(field)?.as_str()?;
                let label = Some(label);
                Some(Text {
                    label,
                    syntax,
                    text,
                })
            })
            .collect();
        let text = |field: &str, value: &Value| {
            value.is_string() && fields.iter().any(|(name, ..)| *name == field)
        };
        let rest: Value = match result {
            Value::Object(members) => (members.iter())
                .filter(|(field, value)| !text(field, value))
                .map(|(field, value)| (field.clone(), value.clone()))
                .collect(),
            value => value.clone(),
        };
        let empty = !texts.is_empty() && rest.as_object().is_some_and(serde_json::Map::is_empty);
        Self {
            rest: (!empty).then_some(rest),
            texts,
        }
    }
}

/// A text as its syntax reads it.
#[derive(Clone, Debug, PartialEq)]
pub enum Written<'a> {
    /// The one JSON object or array the whole text holds, with every member it writes: a
    /// text with a member no value holds as written, such as a repeated one, stays text.
    Json(Value),
    Text(&'a str),
}

impl<'a> Written<'a> {
    pub fn of(text: &'a str, syntax: Syntax) -> Self {
        let json = syntax.detects_json().then(|| container(text)).flatten();
        json.map_or(Self::Text(text), Self::Json)
    }
}

/// Omit null-valued object members from a display copy; never from model, history, saved
/// output, or script data. Null array entries and literal strings stay intact to preserve
/// indices and text.
pub fn omit_nulls(value: &mut Value) {
    match value {
        Value::Object(fields) => fields.retain(|_, value| {
            omit_nulls(value);
            !value.is_null()
        }),
        Value::Array(values) => values.iter_mut().for_each(omit_nulls),
        _ => {}
    }
}

impl JobView {
    /// The view a model received as a tool's result, where `result` is one. Every view
    /// field is optional and unknown fields are ignored, so only a view that reproduces the
    /// value exactly is one: `{"stdout": …}` would otherwise read as an empty view.
    pub fn received(result: &Value) -> Option<Self> {
        let view = JobView::deserialize(result).ok()?;
        (serde_json::to_value(&view).is_ok_and(|value| value == *result)).then_some(view)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn view(fields: Value) -> JobView {
        serde_json::from_value(fields).unwrap()
    }

    /// Each failure shows once, first, then the notice and a waiting child's questions; a
    /// running job's empty page of its whole result gives way to its capture's latest page,
    /// under how many lines it has, and its unread field's failure shows once; a whole
    /// result shows where no page does; and an output is headed once it is read or failed.
    #[test]
    fn a_views_parts_say_each_failure_once_and_a_running_capture_its_latest_page() {
        let page = json!({"field": "/result/stdout", "lines": ["late"], "total_lines": 40, "next_start": 41});
        let capture = |field: &str, error: &str, page: Value| json!({"field": field, "complete": false, "output": {"state": "completed", "error": error, "presentation": {"preview": page}}});
        let question = json!({"header": "pick", "prompt": "Which?", "options": []});
        let running = view(
            json!({"state": "running", "error": "broke", "presentation": {
                "notice": Notice::OutputIncomplete.as_str(),
                "question": {"questions": [question.clone()]},
                "preview": {"field": "", "lines": [], "total_lines": 0},
                "captures": [capture("/result/stdout", "broke", page.clone()), capture("/result/stderr", "unread", Value::Null)],
            }}),
        );
        let questions: Vec<Question> = vec![serde_json::from_value(question).unwrap()];
        let parts = parts(Some(&running), &["broke"]);
        let pointer = |field: &str| field.parse::<FieldPointer>().unwrap();
        let stderr = pointer("/result/stderr");
        let preview: OutputPreview = serde_json::from_value(page).unwrap();
        let expected = [
            Part::Error("broke"),
            Part::Notice(Notice::OutputIncomplete),
            Part::Questions(&questions),
            Part::Latest(40),
            Part::Preview(&preview),
            Part::Unread {
                field: &stderr,
                error: "unread",
            },
        ];
        assert_eq!(parts, expected);
        let done = view(json!({"result": {"stdout": "x"}}));
        // Nothing is headed until a view is read or a failure told.
        let heads = [
            headed(None, &[]),
            headed(None, &["broke"]),
            headed(Some(&done), &[]),
        ];
        assert_eq!(heads, [false, true, true]);
        assert_eq!(
            super::parts(Some(&done), &[]),
            [Part::Result(&json!({"stdout": "x"}))]
        );
    }

    /// A whole result shows what is left beside the text fields its hints name, null members
    /// omitted, then those fields; a result that is a text is that text alone. A text that
    /// detects JSON reads as the container it holds whole, but for one with a member no value
    /// holds as written, such as a repeated one.
    #[test]
    fn a_whole_result_keeps_what_is_left_beside_its_texts() {
        let result =
            json!({"kind": "file", "content": "hello", "gone": null, "at": {"x": null, "y": 1}});
        let path = json!({"path": "notes.md"});
        let hints = Hints::new("read", &path);
        let whole = Whole::of(hints, &result);
        assert_eq!(whole.rest, Some(json!({"kind": "file", "at": {"y": 1}})));
        let texts: Vec<_> = (whole.texts.iter())
            .map(|text| (text.label, text.text))
            .collect();
        assert_eq!(texts, [(Some("File content"), "hello")]);
        let exec = Hints::new("exec", &Value::Null);
        let only = json!({"stdout": "out", "stderr": "", "exit": null});
        assert_eq!(Whole::of(exec, &only).rest, None);
        let text = json!("{\"x\": 1}");
        let whole = Whole::of(exec, &text);
        assert_eq!((whole.rest, whole.texts[0].label), (None, None));
        let detected = |text| Written::of(text, Syntax::Detect);
        assert_eq!(detected("{\"x\": 1}"), Written::Json(json!({"x": 1})));
        for text in [r#"{"x":1,"x":2}"#, "{} {}", "plain"] {
            assert_eq!(detected(text), Written::Text(text));
        }
        assert_eq!(Written::of("[1]", Syntax::Verbatim), Written::Text("[1]"));
    }

    /// A tool's result is the view the model received only where it reads back exactly.
    #[test]
    fn a_result_is_a_received_view_only_where_it_reads_back_exactly() {
        let received = |value| JobView::received(&value).is_some();
        assert!(received(json!({"result": "done"})));
        assert!(!received(json!({"stdout": "done"})));
        assert!(!received(json!({"state": "completed", "stdout": "done"})));
    }
}
