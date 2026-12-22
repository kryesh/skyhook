//! Pages of a JSON field's elements or members: whole consecutive values within
//! the page budget. A first value that is not whole within it is sampled; any
//! later one starts the next page.
use serde_json::{Map, Value};
use struson::reader::JsonReader;

use super::{
    AdmissionError, FieldPointer, JsonField, Presented, check_cancelled,
    preview::saved_json,
    preview::{self, Accounting, Pooled},
};
use crate::output::OutputTruncation;
use crate::output::products::{ElementPage, MemberPage, OutputPreview};

/// Up to `limit` values of the container `json` is positioned at, from `index`.
pub(super) fn page(
    json: &mut JsonField,
    container: Container,
    field: &FieldPointer,
    index: usize,
    limit: usize,
    cancellation: &tokio_util::sync::CancellationToken,
) -> Result<OutputPreview, AdmissionError> {
    let JsonField {
        reader, clipped, ..
    } = json;
    let object = match container {
        Container::Object => reader.begin_object().map(|()| true),
        Container::Array => reader.begin_array().map(|()| false),
    }
    .map_err(saved_json)?;
    let (mut position, mut next, mut budget) = (0, None, Budget::default());
    let mut elements = Vec::new();
    let mut members = Map::new();
    while reader.has_next().map_err(saved_json)? {
        check_cancelled(cancellation)?;
        if position < index || next.is_some() || budget.shown == limit {
            if position >= index {
                next.get_or_insert(position);
            }
            if object {
                reader.skip_name().map_err(saved_json)?;
            }
            reader.skip_value().map_err(saved_json)?;
            position += 1;
            continue;
        }
        let key = object
            .then(|| reader.next_name_owned())
            .transpose()
            .map_err(saved_json)?;
        let child = key
            .as_ref()
            .map_or_else(|| field.index(position), |key| field.property(key));
        let pooled = preview::pool(
            reader,
            &child,
            &Presented::default(),
            clipped,
            cancellation,
            Accounting::Page,
        )?;
        // A member's name and colon count toward the page as well as its value.
        let name = key.as_ref().map_or(0, |key| preview::json_bytes(key) + 1);
        match (budget.admit(&pooled, &child, name), key) {
            (None, _) => next = Some(position),
            (Some(value), Some(key)) => {
                members.insert(key, value);
            }
            (Some(value), None) => elements.push(value),
        }
        position += 1;
    }
    let (shape, truncated) = budget.finish();
    Ok(if object {
        OutputPreview::Members(MemberPage {
            field: Some(field.clone()),
            members,
            total_members: position,
            next_start: next.map(|position| position + 1),
            shape,
            truncated,
        })
    } else {
        OutputPreview::Elements(ElementPage {
            field: Some(field.clone()),
            elements,
            total_elements: position,
            next_start: next.map(|position| position + 1),
            shape,
            truncated,
        })
    })
}

/// What one page holds so far: values shown whole within the page budget,
/// except a first one that is not whole, which is sampled to fit it.
pub(super) struct Budget {
    used: usize,
    pub(super) shown: usize,
    shape: Option<Value>,
    truncated: Vec<OutputTruncation>,
}

impl Default for Budget {
    fn default() -> Self {
        Self {
            // The brackets or braces around the page's values.
            used: 2,
            shown: 0,
            shape: None,
            truncated: Vec::new(),
        }
    }
}

impl Budget {
    /// What the page shows of `pooled`, the value at `field` with `extra` bytes
    /// of framing besides the separator before it; none when it starts the next
    /// page instead.
    pub(super) fn admit(
        &mut self,
        pooled: &Pooled,
        field: &FieldPointer,
        extra: usize,
    ) -> Option<Value> {
        let budget = Accounting::Page.budget();
        let framing = self.used + extra + usize::from(self.shown > 0);
        let room = budget.saturating_sub(framing);
        let (shown, bytes) = pooled.page(field, room, self.shown == 0)?;
        self.used = framing + bytes;
        self.shape = self.shape.take().or(shown.shape);
        self.truncated.extend(shown.truncated);
        self.shown += 1;
        Some(shown.value)
    }

    /// The sampled value's shape and every cut, when any.
    pub(super) fn finish(self) -> (Option<Value>, Option<Vec<OutputTruncation>>) {
        (
            self.shape,
            (!self.truncated.is_empty()).then_some(self.truncated),
        )
    }
}

/// The container a JSON field is, which names the unit it pages in.
#[derive(Clone, Copy)]
pub(super) enum Container {
    Object,
    Array,
}

impl Container {
    pub(super) fn name(self) -> &'static str {
        match self {
            Self::Object => "object",
            Self::Array => "array",
        }
    }

    pub(super) fn unit(self) -> crate::output::products::PageUnit {
        match self {
            Self::Object => crate::output::products::PageUnit::Members,
            Self::Array => crate::output::products::PageUnit::Elements,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};

    fn read(value: &Value, index: usize, limit: usize) -> OutputPreview {
        let bytes = serde_json::to_vec(value).unwrap();
        let mut json = JsonField::new(Box::new(std::io::Cursor::new(bytes)), Default::default());
        let field = FieldPointer::result().property("items");
        let container = if value.is_object() {
            Container::Object
        } else {
            Container::Array
        };
        page(
            &mut json,
            container,
            &field,
            index,
            limit,
            &Default::default(),
        )
        .unwrap()
    }

    fn elements(page: &OutputPreview) -> &ElementPage {
        match page {
            OutputPreview::Elements(page) => page,
            page => panic!("{page:?}"),
        }
    }

    #[test]
    fn pages_continue_by_source_position_until_the_end() {
        let items: Vec<_> = (0..250).map(|index| json!({"id": index})).collect();
        let mut index = 0;
        let mut seen = Vec::new();
        loop {
            let page = read(&Value::Array(items.clone()), index, 100);
            let page = elements(&page);
            assert_eq!(page.total_elements, 250);
            seen.extend(page.elements.iter().cloned());
            match page.next_start {
                Some(next) => index = next - 1,
                None => break,
            }
        }
        assert_eq!(seen, items);
        // Members keep source order and page the same way.
        let members: serde_json::Map<_, _> = (0..5)
            .map(|index| (format!("z{index}"), json!(index)))
            .collect();
        let OutputPreview::Members(page) = read(&Value::Object(members.clone()), 3, 100) else {
            panic!("a member page")
        };
        assert_eq!(
            page.members,
            members
                .into_iter()
                .skip(3)
                .collect::<serde_json::Map<_, _>>()
        );
        assert_eq!((page.total_members, page.next_start), (5, None));
    }

    #[test]
    fn pages_count_everything_they_hold_and_do_not_presample_small_values() {
        // A small value is whole however deeply its arrays nest.
        let deep: Vec<_> = (0..40).map(|_| json!(1)).collect();
        let page = read(&json!([[[deep]]]), 0, 100);
        assert_eq!(elements(&page).elements, [json!([[deep]])]);
        let long = json!(vec![1; 1001]);
        let wide: serde_json::Map<_, _> = (0..101)
            .map(|index| (format!("k{index}"), json!(1)))
            .collect();
        let page = read(&json!([long, wide]), 0, 100);
        assert_eq!(elements(&page).elements, [long, json!(wide)]);
        // Numbers count as shown, not as the source spelled them.
        let spelled = format!("1.{}", "0".repeat(1000));
        let text = format!("[[{}]]", vec![spelled; 40].join(","));
        let mut json = JsonField::new(Box::new(std::io::Cursor::new(text)), Default::default());
        let field = FieldPointer::result();
        let numbers = super::page(
            &mut json,
            Container::Array,
            &field,
            0,
            100,
            &Default::default(),
        )
        .unwrap();
        assert_eq!(elements(&numbers).elements, [json!(vec![1.0; 40])]);
        // Text fields and member names count toward a page like anything else.
        let wide = json!({"a": "x".repeat(20_000), "b": "y".repeat(20_000)});
        let page = read(&json!([wide]), 0, 100);
        let page = elements(&page);
        let bytes = preview::json_bytes(&page.elements[0])
            + preview::json_bytes(&page.shape)
            + preview::json_bytes(&page.truncated);
        assert!(bytes <= Accounting::Page.budget(), "{bytes}");
        assert!(!page.truncated.as_deref().unwrap_or_default().is_empty());
    }

    #[test]
    fn pages_hold_whole_values_within_the_budget_and_sample_only_an_oversized_first() {
        // A whole value pays no charge for absent truncation records. The
        // second fits exactly with its comma, but not one escaped byte over.
        let room = Accounting::Page.budget() - preview::json_bytes(&json!([1, "\\"]));
        let exact = format!("{}\\", "x".repeat(room));
        let page = read(&json!([1, exact, 2]), 0, 100);
        assert_eq!(elements(&page).elements, [json!(1), json!(exact)]);
        assert_eq!(elements(&page).next_start, Some(3));
        let page = read(&json!([1, format!("{exact}x"), 2]), 0, 100);
        assert_eq!(elements(&page).elements, [json!(1)]);
        assert_eq!(elements(&page).next_start, Some(2));

        let medium: Vec<_> = (0..10)
            .map(|_| json!("m".repeat(Accounting::Page.budget() / 4)))
            .collect();
        let page = read(&Value::Array(medium), 0, 100);
        let page = elements(&page);
        assert_eq!(page.elements.len(), 3);
        assert_eq!(page.next_start, Some(4));
        assert!(page.truncated.is_none() && page.shape.is_none());
        let huge: Vec<_> = (0..5000).map(|index| json!({"n": index})).collect();
        let page = read(&json!([huge, 1]), 0, 100);
        let page = elements(&page);
        assert_eq!(page.elements.len(), 1);
        assert_eq!(page.next_start, Some(2));
        assert_eq!(page.shape, Some(json!([5000, {"n": "integer"}])));
        let cut = page.truncated.as_ref().unwrap();
        assert_eq!(cut[0].field().as_str(), "/result/items/0");
    }
}
