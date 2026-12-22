//! Automatic previews of saved results: one streaming pass collects the value's
//! exhaustive shape and a bounded pool of samples, then the samples are fitted to
//! the preview budget in memory.
//!
//! Strings reached only through record members keep the per-field text limit
//! outside the budget, until together they use up the text allowance, and complete
//! fields are shown whole outside it. Over its limit, a text field keeps its
//! first lines, or both ends where its schema declares that. Arrays and
//! collection objects share one sample count; strings inside samples are clipped.
mod fit;
mod pool;
mod present;
mod shape;
mod text;

use super::{FieldPointer, OutputTruncation, Presented};
use crate::error::AdmissionError;
use pool::Node;
pub use pool::pool;
use present::Fit;
use serde_json::Value;
pub use shape::Shape;
use std::{
    collections::{BTreeMap, BTreeSet},
    io::{Read, Write},
};
pub use text::trailing_lines;
use tokio_util::sync::CancellationToken;

/// Content budget shared by text and JSON pages.
pub const CONTENT_BYTES: usize = 32 * 1024;
/// Budget for a preview's sampled content, its shape and its truncation records.
const PREVIEW_BUDGET: usize = 16 * 1024;
/// Budget for everything one page shows.
const PAGE_BUDGET: usize = CONTENT_BYTES;
/// A text field keeps at most this many bytes and lines.
pub const TEXT_BYTES: usize = 16 * 1024;
pub const TEXT_LINES: usize = 200;
/// The fraction of those limits a text field keeping both ends gives its first
/// lines; its last lines take what that leaves.
const HEAD_SHARE: (usize, usize) = (3, 10);
/// Text fields together keep at most this many bytes outside the budget; later
/// strings are shortened within it.
const TEXT_ALLOWANCE: usize = 64 * 1024;
/// No fit shows more of one string than a page holds.
pub const STRING_BYTES: usize = PAGE_BUDGET;
/// A string inside a sample keeps at most this many bytes, then less if needed.
pub const SAMPLE_TEXT_BYTES: [usize; 3] = [256, 64, 16];
/// The most samples shown of one array or collection; the shape describes the rest.
const SAMPLES: usize = 10;
/// Sample cuts listed individually before the rest are summarized.
const LISTED_CUTS: usize = 32;

/// Stored strings a sampled reading spliced as a prefix.
pub type Clipped = BTreeMap<FieldPointer, ClippedText>;

/// What a sampled reading knows of a stored string beyond its prefix.
pub struct ClippedText {
    pub extent: skyhook_worker::op::Extent,
    /// The string's last bytes, up to `TEXT_BYTES`, when its field keeps both ends.
    pub end: Vec<u8>,
}

/// Count JSON bytes without retaining them, stopping on the first write over `limit`.
pub fn serialized_bytes(
    value: &(impl serde::Serialize + ?Sized),
    limit: usize,
) -> serde_json::Result<usize> {
    struct Budget(usize);
    impl Write for Budget {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0 = self
                .0
                .checked_sub(bytes.len())
                .ok_or_else(|| std::io::Error::other("over budget"))?;
            Ok(bytes.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let mut budget = Budget(limit);
    serde_json::to_writer(&mut budget, value)?;
    Ok(limit - budget.0)
}

pub fn saved_json(error: impl std::fmt::Display) -> AdmissionError {
    AdmissionError::failed(format!("saved output is not valid JSON: {error}"))
}

pub fn check_cancelled(cancellation: &CancellationToken) -> Result<(), AdmissionError> {
    if cancellation.is_cancelled() {
        Err(AdmissionError::cancelled())
    } else {
        Ok(())
    }
}

#[derive(Debug, serde::Serialize, serde::Deserialize)]
pub struct Preview {
    pub value: Value,
    /// Present when any array or collection was cut.
    pub shape: Option<Value>,
    pub truncated: Vec<OutputTruncation>,
}

/// Who a fit is for, which sets what is pooled and what its budget counts.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Accounting {
    /// An automatic preview: text fields keep their own limits and, with complete
    /// values, sit outside the budget.
    Preview,
    /// An explicit page: everything shown counts, and every string is a sample.
    Page,
}

impl Accounting {
    /// The bytes a fit may show, outside what it exempts.
    pub fn budget(self) -> usize {
        match self {
            Self::Preview => PREVIEW_BUDGET,
            Self::Page => PAGE_BUDGET,
        }
    }

    /// The most bytes a shape takes, which leaves the rest of the budget to at
    /// least the outermost level of the value.
    pub fn shape_bytes(self) -> usize {
        self.budget() / 2
    }
}

/// Preview the JSON text `input` of the value at `field`. A value within the
/// budget is only subject to the text-field limits.
pub fn preview(
    input: impl Read,
    field: &FieldPointer,
    presented: &Presented,
    clipped: &Clipped,
    cancellation: &CancellationToken,
) -> Result<Preview, AdmissionError> {
    let mut reader = crate::output::json::reader(input);
    let pooled = pool(
        &mut reader,
        field,
        presented,
        clipped,
        cancellation,
        Accounting::Preview,
    )?;
    Ok(pooled.fitted(field, presented.complete(), PREVIEW_BUDGET))
}

/// A value's exhaustive shape and pooled samples, ready to fit a budget.
pub struct Pooled {
    shape: Shape,
    node: Node,
    /// Whether every element and member of the value was pooled.
    covered: bool,
    accounting: Accounting,
}

impl Pooled {
    fn new(shape: Shape, node: Node, covered: bool, accounting: Accounting) -> Self {
        Self {
            shape,
            node,
            covered,
            accounting,
        }
    }

    /// What an explicit page can admit and how much of its remaining space
    /// that uses. Only the first value may be sampled, filling the page.
    pub fn page(&self, field: &FieldPointer, room: usize, first: bool) -> Option<(Preview, usize)> {
        let complete = BTreeSet::new();
        if self.covered {
            let shown = present::present(&self.node, field, Fit::WHOLE, &complete);
            // A whole value costs only its JSON bytes, not an empty list of cuts.
            if shown.truncated.is_empty() {
                if let Ok(bytes) = serialized_bytes(&shown.value, room) {
                    return Some((shown.preview(None), bytes));
                }
            } else if first && shown.fits(room, 0) {
                // Even a fully pooled container can hold a clipped string.
                return Some((shown.preview(None), room));
            }
        }
        first.then(|| (self.sampled(field, &complete, room), room))
    }

    /// Show the value whole within `budget`, or fit smaller samples. Complete
    /// fields and their positions survive even the shallowest fallback.
    pub fn fitted(
        &self,
        field: &FieldPointer,
        complete: &BTreeSet<FieldPointer>,
        budget: usize,
    ) -> Preview {
        if self.covered {
            let shown = present::present(&self.node, field, Fit::WHOLE, complete);
            if shown.fits(budget, 0) {
                return shown.preview(None);
            }
        }
        self.sampled(field, complete, budget)
    }

    /// After a whole fit fails, try every element with shortened strings, then
    /// smaller samples. Only the winning fit needs to own the rendered shape.
    fn sampled(
        &self,
        field: &FieldPointer,
        complete: &BTreeSet<FieldPointer>,
        budget: usize,
    ) -> Preview {
        let mut shape = None;
        let mut attempt = |fit| {
            let shown = present::present(&self.node, field, fit, complete);
            let bytes = if shown.cut {
                shape
                    .get_or_insert_with(|| self.shape.sized(self.accounting.shape_bytes()))
                    .1
            } else {
                0
            };
            (shown, bytes)
        };
        let limits = fit::Limits::of(&self.node);
        let (shown, _) = limits
            .distinct(limits.candidates(self.covered))
            .filter(|fit| *fit != Fit::WHOLE)
            .map(&mut attempt)
            .find(|(shown, bytes)| shown.fits(budget, *bytes))
            .unwrap_or_else(|| attempt(fit::shallower(0)));
        shown.preview(shape.map(|(value, _)| value))
    }
}

/// Whether `field` is complete or holds a complete field.
fn protects(complete: &BTreeSet<FieldPointer>, field: &FieldPointer) -> bool {
    complete
        .iter()
        .any(|complete| complete == field || field.contains(complete))
}

pub fn json_bytes(value: &impl serde::Serialize) -> usize {
    serialized_bytes(value, usize::MAX).unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::output::FieldPresentation;
    use crate::output::preview::shape::COLLECTION_MEMBERS;
    use serde_json::json;
    use std::assert_matches;

    fn run(value: &Value, complete: &[&str]) -> Preview {
        presented(value, complete, &[])
    }

    fn presented(value: &Value, complete: &[&str], ends: &[&str]) -> Preview {
        let fields = |fields: &[&str], presentation| {
            let fields = fields
                .iter()
                .map(|field| (field.parse().unwrap(), presentation));
            fields.collect::<Vec<_>>()
        };
        let presented = [
            fields(complete, FieldPresentation::Complete),
            fields(ends, FieldPresentation::Ends),
        ];
        let presented = presented.into_iter().flatten().collect();
        let bytes = serde_json::to_vec(value).unwrap();
        let cancellation = CancellationToken::new();
        let clipped = Clipped::new();
        preview(
            bytes.as_slice(),
            &FieldPointer::result(),
            &presented,
            &clipped,
            &cancellation,
        )
        .unwrap()
    }

    /// Bytes the budget counts, when no text field or complete value is shown.
    fn budgeted(preview: &Preview) -> usize {
        serde_json::to_vec(&preview.value).unwrap().len()
            + serde_json::to_vec(&preview.shape).unwrap().len()
            + serde_json::to_vec(&preview.truncated).unwrap().len()
    }

    fn cut<'a>(preview: &'a Preview, field: &str) -> &'a OutputTruncation {
        preview
            .truncated
            .iter()
            .find(|cut| cut.field().as_str() == field)
            .unwrap_or_else(|| panic!("no cut at {field}: {:?}", preview.truncated))
    }

    #[test]
    fn values_within_the_budget_are_whole_except_long_text_fields() {
        // The text field alone exceeds the budget, which it sits outside.
        let items: Vec<Vec<usize>> = vec![(0..300).collect()];
        let log = "line\n".repeat(10_000);
        let value = json!({"notes": ["x".repeat(5000)], "items": items, "log": log});
        let preview = run(&value, &[]);
        assert_eq!(preview.value["notes"], value["notes"]);
        assert_eq!(preview.value["items"], value["items"]);
        assert_eq!(preview.value["log"], "line\n".repeat(TEXT_LINES));
        assert!(preview.shape.is_none());
        assert_matches!(
            cut(&preview, "/result/log"),
            OutputTruncation::Text {
                total_lines: 10_000,
                next_start: 201,
                next_offset: None,
                ..
            }
        );
        assert_eq!(preview.truncated.len(), 1);
    }

    /// A field declared to keep both ends shows its first and last whole lines
    /// around a marker, within the limits a field cut at its end has.
    #[test]
    fn declared_fields_keep_both_ends_around_a_marker() {
        let run = |text: &str| presented(&json!({"stdout": text}), &[], &["/result/stdout"]);
        let short = "x\n".repeat(300);
        let numbered: String = (1..=5000).map(|line| format!("line {line}\n")).collect();
        let wide: String = (1..=1000).map(|line| format!("{line:0200}\n")).collect();
        let head_bytes = TEXT_BYTES * HEAD_SHARE.0 / HEAD_SHARE.1;
        let wide_head = head_bytes / 201;
        for (text, head, tail) in [
            // Within the preview budget, and beyond it.
            (short.clone(), 60, 140),
            (numbered.clone(), 60, 140),
            (format!("{}🦀", "é🦀\r\n".repeat(8193)), 60, 140),
            // One line over the limit leaves out one line.
            ("x\n".repeat(TEXT_LINES + 1), 60, 140),
            // The head keeps its share of the bytes, the tail what that leaves.
            (wide, wide_head, (TEXT_BYTES - wide_head * 201) / 201),
            // A final line without a terminator is a line.
            (format!("{short}end"), 60, 140),
            // A first line over the head's bytes leaves the head empty.
            (format!("{}\n{short}", "y".repeat(head_bytes)), 0, 140),
        ] {
            let lines: Vec<_> = text.split_inclusive('\n').collect();
            let (next_start, tail_start) = (head + 1, lines.len() - tail + 1);
            let preview = run(&text);
            assert_eq!(
                preview.value["stdout"],
                format!(
                    "{}… lines {next_start}–{} omitted …\n{}",
                    lines[..head].concat(),
                    tail_start - 1,
                    lines[tail_start - 1..].concat()
                )
            );
            assert_eq!(
                preview.truncated,
                [OutputTruncation::TextGap {
                    field: "/result/stdout".parse().unwrap(),
                    total_lines: lines.len(),
                    next_start,
                    tail_start,
                }]
            );
            assert!(preview.shape.is_none());
        }

        // Within the limits nothing is cut, and a last line over the tail's bytes
        // leaves a cut at the end, which a position inside a line can continue.
        let whole = "x\n".repeat(TEXT_LINES);
        let preview = run(&whole);
        assert_eq!(preview.value["stdout"], whole);
        assert!(preview.truncated.is_empty());
        let preview = run(&format!("{short}{}", "y".repeat(2 * TEXT_BYTES)));
        assert_eq!(preview.value["stdout"], "x\n".repeat(TEXT_LINES));
        assert_matches!(
            cut(&preview, "/result/stdout"),
            OutputTruncation::Text {
                total_lines: 301,
                next_start: 201,
                next_offset: None,
                ..
            }
        );
        // Undeclared, the same text keeps only its first lines.
        let preview = presented(&json!({"stdout": short}), &[], &[]);
        assert_eq!(preview.value["stdout"], "x\n".repeat(TEXT_LINES));
        // Declared text that is not a text field, as under an array, is a sample
        // like any other, cut at its end.
        let field = "/result/runs/0/stdout";
        let preview = presented(&json!({"runs": [{"stdout": numbered}]}), &[], &[field]);
        let shown = preview.value["runs"][0]["stdout"].as_str().unwrap();
        assert!(numbered.starts_with(shown) && shown.len() <= SAMPLE_TEXT_BYTES[0]);
        assert_matches!(
            cut(&preview, field),
            OutputTruncation::Text {
                total_lines: 5000,
                ..
            }
        );
    }

    #[test]
    fn text_fields_share_one_allowance_outside_the_budget() {
        let data: serde_json::Map<_, _> = (0..14)
            .map(|index| (format!("k{index:02}"), json!("v".repeat(7 * 1024))))
            .collect();
        let preview = run(&json!({"data": data}), &[]);
        let shown = preview.value["data"].as_object().unwrap();
        let whole = (shown.values()).filter(|text| text.as_str().unwrap().len() == 7 * 1024);
        assert_eq!(whole.count(), TEXT_ALLOWANCE / (7 * 1024));
        assert!(budgeted(&preview) <= TEXT_ALLOWANCE + PREVIEW_BUDGET);
    }

    #[test]
    fn records_keep_every_member_however_heavy_their_first_sample() {
        // Long keys put the nested record past the pool without thousands of values.
        let inner: serde_json::Map<_, _> = (0..10)
            .map(|index| (format!("g{index:0140}"), json!(index)))
            .collect();
        let heavy: serde_json::Map<_, _> = (0..100)
            .map(|index| (format!("m{index:02}"), json!(inner)))
            .collect();
        let value = json!({"stdout": "done\n", "items": [heavy], "later": [42, 43, 44], "exit": {"code": 0}});
        let preview = run(&value, &[]);
        assert_eq!(preview.value["stdout"], "done\n");
        assert_eq!(preview.value["exit"]["code"], 0);
        assert_eq!(preview.value["later"], json!([42]));
        let items = preview.value["items"].as_array().unwrap();
        assert_eq!(items.len(), 1);
        let sample = items[0].as_object().unwrap();
        assert_eq!(
            sample.keys().collect::<Vec<_>>(),
            heavy.keys().collect::<Vec<_>>()
        );
        assert!(budgeted(&preview) <= PREVIEW_BUDGET);
    }

    #[test]
    fn a_collections_strings_are_samples_leaving_the_allowance_to_text_fields() {
        let labels: serde_json::Map<_, _> = (0..150)
            .map(|index| (format!("m{index:03}"), json!("v".repeat(1000))))
            .collect();
        // A text field needing more allowance than the collection would have left.
        let log = "a line of the log\n".repeat(TEXT_LINES);
        let preview = run(&json!({"labels": labels, "stdout": log}), &[]);
        assert_eq!(preview.value["stdout"], log);
        let shown = preview.value["labels"].as_object().unwrap();
        assert!(!shown.is_empty());
        assert!(
            shown
                .values()
                .all(|text| text.as_str().unwrap().len() <= SAMPLE_TEXT_BYTES[0])
        );
    }

    #[test]
    fn every_element_shows_when_shortening_strings_is_enough() {
        let mut items: Vec<_> = (0..20).map(|id| json!({"id": id})).collect();
        items[0]["log"] = json!("x".repeat(20_000));
        let preview = run(&Value::Array(items), &[]);
        assert_eq!(preview.value.as_array().unwrap().len(), 20);
        assert!(preview.shape.is_none());
        assert_matches!(
            &preview.truncated[..],
            [OutputTruncation::Text { field, .. }] if field.as_str() == "/result/0/log");
        // Long strings pool only what a sample shows once no whole fit remains.
        let preview = run(&json!(vec!["x".repeat(1024); 20]), &[]);
        let shown = preview.value.as_array().unwrap();
        assert_eq!(shown.len(), 20);
        assert!(
            shown
                .iter()
                .all(|text| text.as_str().unwrap().len() == SAMPLE_TEXT_BYTES[0])
        );
        assert!(preview.shape.is_none());
        // Where they do not all fit, the sample count still applies.
        let preview = run(&json!(vec!["x".repeat(1024); 100]), &[]);
        let shown = preview.value.as_array().unwrap().len();
        assert!((1..=SAMPLES).contains(&shown), "{shown}");
    }

    /// A string is cut only where that saves more than the cut's record takes.
    #[test]
    fn a_cut_saving_less_than_its_record_is_not_made() {
        let near = "n".repeat(SAMPLE_TEXT_BYTES[0] + 40);
        let far = "f".repeat(4 * SAMPLE_TEXT_BYTES[0]);
        let preview = run(&json!({"items": vec![json!([near, far]); 24]}), &[]);
        let shown = preview.value["items"][0].as_array().unwrap();
        assert_eq!(shown[0], json!(near));
        assert_eq!(shown[1].as_str().unwrap().len(), SAMPLE_TEXT_BYTES[0]);
        assert!(budgeted(&preview) <= PREVIEW_BUDGET);

        // Charge the escaped suffix, including a tie where the cut saves nothing.
        let prefix = "\\".repeat(SAMPLE_TEXT_BYTES[0]);
        let bytes = json_bytes(&OutputTruncation::Text {
            field: "/result/0".parse().unwrap(),
            total_lines: 1,
            next_start: 1,
            next_offset: Some(prefix.len()),
        });
        let tie = format!("{prefix}\\{}", "x".repeat(bytes - 2));
        let preview = run(&json!([tie, format!("{tie}x"), far.repeat(20)]), &[]);
        assert_eq!(preview.value[0], tie);
        assert_eq!(preview.value[1], prefix);
    }

    #[test]
    fn earlier_candidates_never_crowd_out_a_later_first_sample() {
        // Wide records fill the pool before the last candidate.
        let record: serde_json::Map<_, _> = (0..100)
            .map(|index| (format!("f{index}"), json!("x".repeat(300))))
            .collect();
        let preview = run(&json!({"a": vec![record; 6], "b": [42, 43, 44]}), &[]);
        assert_eq!(preview.value["a"].as_array().unwrap().len(), 1);
        assert_eq!(preview.value["b"], json!([42]));
        assert!(budgeted(&preview) <= PREVIEW_BUDGET);
        // A collection's leading members count as its first sample only until it
        // proves a collection.
        let member: serde_json::Map<_, _> = (0..6)
            .map(|index| (format!("s{index}"), json!("x".repeat(300))))
            .collect();
        let collection: serde_json::Map<_, _> = (0..=COLLECTION_MEMBERS)
            .map(|index| (format!("m{index:03}"), json!(member)))
            .collect();
        let later = Vec::from_iter(42..42 + SAMPLES);
        let preview = run(&json!({"a": [collection], "b": later}), &[]);
        let shown = preview.value["a"][0].as_object().unwrap().len();
        assert!(shown > 0);
        assert_eq!(preview.value["b"], json!(later[..shown]));
    }

    #[test]
    fn shapes_leave_room_for_the_value() {
        // Each sample's many long member names make its shape nearly the budget.
        let record: serde_json::Map<_, _> = (0..90)
            .map(|index| (format!("{index:0>80}"), json!(index)))
            .collect();
        let preview = run(&json!(vec![record; 20]), &[]);
        assert!(json_bytes(&preview.shape) <= PREVIEW_BUDGET / 2);
        assert!(budgeted(&preview) <= PREVIEW_BUDGET);
        assert_matches!(
            cut(&preview, "/result"),
            OutputTruncation::Elements {
                total_elements: 20,
                ..
            }
        );
    }

    #[test]
    fn large_values_show_an_exhaustive_shape_and_samples_fitted_to_the_budget() {
        let items: Vec<_> = (0..200)
            .map(|index| {
                json!({
                    "metadata": {"name": format!("pod-{index}"), "labels": {"app": "api"}},
                    "spec": {"containers": ["a", "b", "c"]},
                    "status": {"phase": "Running"},
                })
            })
            .collect();
        let preview = run(&json!({"cluster": "prod", "items": items}), &[]);
        assert_eq!(
            preview.shape,
            Some(json!({
                "cluster": "string",
                "items": [200, {
                    "metadata": {"name": "string", "labels": {"app": "string"}},
                    "spec": {"containers": [3, "string"]},
                    "status": {"phase": "string"},
                }],
            }))
        );
        let shown = preview.value["items"].as_array().unwrap().len();
        assert!((1..=SAMPLES).contains(&shown), "{shown}");
        assert_eq!(preview.value["items"][0], items[0]);
        assert_matches!(
            cut(&preview, "/result/items"),
            OutputTruncation::Elements { shown: listed, total_elements: 200, kept: None, .. }
                if *listed == shown);
        // The record's own text field sits outside the budget.
        let text = json_bytes(&preview.value["cluster"]);
        assert!(budgeted(&preview) - text <= PREVIEW_BUDGET);
    }

    #[test]
    fn collections_lose_members_while_records_keep_theirs() {
        let record: serde_json::Map<_, _> = (0..COLLECTION_MEMBERS)
            .map(|index| (format!("field-{index}"), json!(index)))
            .collect();
        let collection: serde_json::Map<_, _> = (0..500)
            .map(|index| (format!("label-{index:04}"), json!("v".repeat(20))))
            .collect();
        let preview = run(&json!({"record": record, "labels": collection}), &[]);
        assert_eq!(preview.value["record"], json!(record));
        let shown = preview.value["labels"].as_object().unwrap().len();
        assert!(shown < 500);
        assert_eq!(preview.value["labels"]["label-0000"], "v".repeat(20));
        assert_matches!(
            cut(&preview, "/result/labels"),
            OutputTruncation::Members {
                total_members: 500,
                ..
            }
        );
        assert_eq!(
            preview.shape.unwrap()["labels"],
            json!({"*": "string", "#": 500})
        );
    }

    #[test]
    fn complete_fields_stay_whole_at_their_source_positions() {
        // Enough string cuts to summarize must not hide the source positions,
        // even with a complete value larger than the entire budget.
        let note = "n".repeat(400);
        let mut items = vec![json!({"a": note, "b": note, "c": note, "d": note}); 30];
        items[25] = json!({"id": 25, "answer": "a".repeat(PREVIEW_BUDGET + 1)});
        let preview = run(&json!({"items": items}), &["/result/items/25/answer"]);
        assert_matches!(
            preview.truncated.last(),
            Some(OutputTruncation::Summary { .. })
        );
        let shown = preview.value["items"].as_array().unwrap();
        assert_eq!(shown.last().unwrap(), &items[25]);
        let OutputTruncation::Elements {
            kept: Some(kept), ..
        } = cut(&preview, "/result/items")
        else {
            panic!("{:?}", preview.truncated)
        };
        assert_eq!(kept.last(), Some(&[25, 25]));
        assert_eq!(kept[0][0], 0);
    }

    #[test]
    fn massive_strings_are_read_past_to_a_prefix_with_their_whole_extent() {
        // Exceed the retained prefix and span many decoder buffers.
        let total_lines = PREVIEW_BUDGET / 2;
        let log = "line\n".repeat(total_lines);
        let rows: Vec<_> = (0..200)
            .map(|index| json!({"row": format!("{index:0100}")}))
            .collect();
        let preview = run(&json!({"logs": [log], "rows": rows}), &[]);
        let prefix = preview.value["logs"][0].as_str().unwrap();
        assert!(prefix.len() <= PREVIEW_BUDGET && log.starts_with(prefix));
        assert_matches!(
            cut(&preview, "/result/logs/0"),
            OutputTruncation::Text { total_lines: lines, .. } if *lines == total_lines);
        let shown = preview.value["rows"].as_array().unwrap();
        assert!(!shown.is_empty());
        assert_eq!(shown, &rows[..shown.len()]);
        assert_matches!(
            cut(&preview, "/result/rows"),
            OutputTruncation::Elements { shown: listed, total_elements, kept: None, .. }
                if *listed == shown.len() && *total_elements == rows.len());
        assert!(budgeted(&preview) <= PREVIEW_BUDGET);
    }

    #[test]
    fn cuts_beyond_the_listed_count_are_summarized_at_their_common_parent() {
        // Each sample holds several cut arrays, more cuts in all than are listed.
        let values: Vec<_> = (0..200).collect();
        let items: Vec<_> = (0..=SAMPLES)
            .map(|_| json!({"a": values, "b": values, "c": values, "d": values, "e": values}))
            .collect();
        let total_cuts = 1 + SAMPLES * items[0].as_object().unwrap().len();
        let preview = run(&json!({"items": items}), &[]);
        assert_eq!(preview.truncated.len(), LISTED_CUTS);
        // A container's own record, which continues it, comes before those inside.
        assert_eq!(preview.truncated[0].field().as_str(), "/result/items");
        assert_matches!(
            preview.truncated.last().unwrap(),
            OutputTruncation::Summary { field, cuts }
                if field.as_str() == "/result/items" && *cuts == total_cuts - (LISTED_CUTS - 1));
        assert!(budgeted(&preview) <= PREVIEW_BUDGET);
    }
}
