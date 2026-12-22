use super::commands::Command;
use chrono::{DateTime, NaiveDate};
use skyhook_display::config::delegation::ModelChoice;
use skyhook_display::provider::{
    model::ModelRef,
    protocol::{UsageTotals, WireModel},
};
use skyhook_display::session::ContextUsage;
use skyhook_display::words::{count, duration, input};
pub fn footer(usage: UsageTotals, context: Option<&ContextUsage>) -> String {
    footer_stats(usage, context).join(" · ")
}

pub fn footer_stats(usage: UsageTotals, context: Option<&ContextUsage>) -> [String; 3] {
    let context = context.and_then(|context| {
        let share = context.share()?;
        Some(format!(
            "{share} ({}/{})",
            count(context.tokens),
            count(context.capacity)
        ))
    });
    [
        count(usage.output_tokens),
        input(&usage),
        context.unwrap_or_else(|| "—".into()),
    ]
}

/// What a model or delegation the configuration does not offer reads as: it points at
/// /model.
pub fn unknown(choice: &ModelChoice) -> String {
    let choose = Command::Model;
    match choice {
        ModelChoice::Model(model) => {
            format!("model `{model}` is not configured; choose another with {choose}")
        }
        ModelChoice::Delegation(name) => {
            format!("delegation `{name}` is not offered; choose another with {choose}")
        }
    }
}

pub fn refusal(refusal: &skyhook_display::Refusal) -> String {
    match refusal {
        skyhook_display::Refusal::UnknownModel(model) => unknown(&model.clone().into()),
        skyhook_display::Refusal::UnknownDelegation(name) => {
            unknown(&ModelChoice::Delegation(name.clone()))
        }
        skyhook_display::Refusal::UnknownMode(name) => {
            format!("mode `{name}` is not configured; choose another with /mode")
        }
        _ => refusal.to_string(),
    }
}

/// Remove terminal controls while preserving line boundaries and expanding tabs.
pub fn clean(text: &str) -> String {
    let mut output = String::with_capacity(text.len());
    append_clean(&mut output, text);
    output
}

fn append_clean(output: &mut String, text: &str) {
    for ch in text.chars() {
        match ch {
            '\t' => output.push_str("    "),
            '\n' => output.push(ch),
            ch if !ch.is_control() => output.push(ch),
            _ => {}
        }
    }
}

/// Text that is safe to paint: `clean` has been applied.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Clean(String);

impl Clean {
    pub fn append(&mut self, text: &str) -> bool {
        let old = self.0.len();
        append_clean(&mut self.0, text);
        old != self.0.len()
    }
}

impl From<String> for Clean {
    fn from(text: String) -> Self {
        if text.contains(|ch: char| ch.is_control() && ch != '\n') {
            Self(clean(&text))
        } else {
            Self(text)
        }
    }
}

impl From<&str> for Clean {
    fn from(text: &str) -> Self {
        Self::from(text.to_owned())
    }
}

impl std::ops::Deref for Clean {
    type Target = str;
    fn deref(&self) -> &str {
        &self.0
    }
}

/// Wall time, in epoch milliseconds, that live counters are painted at.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Clock(i64);

impl Clock {
    pub fn now() -> Self {
        Self(chrono::Utc::now().timestamp_millis())
    }

    /// The time it reads, in epoch milliseconds.
    pub fn millis(self) -> i64 {
        self.0
    }

    /// The local day, which decides whether a time shows its date.
    pub fn day(self) -> NaiveDate {
        let at = DateTime::from_timestamp_millis(self.0).unwrap_or_default();
        at.with_timezone(&chrono::Local).date_naive()
    }
}

/// How long something has taken, as epoch milliseconds from the journal's clock.
/// A live timing counts on as the clock moves.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Timing {
    Untimed,
    /// Under way since this time.
    Since(i64),
    /// Waiting until this time.
    Until(i64),
    Took {
        since: i64,
        until: i64,
    },
}

impl Timing {
    pub fn live(self) -> bool {
        matches!(self, Self::Since(_) | Self::Until(_))
    }

    /// When it began, if it counts from a start.
    pub fn since(self) -> Option<i64> {
        match self {
            Self::Since(since) | Self::Took { since, .. } => Some(since),
            Self::Untimed | Self::Until(_) => None,
        }
    }

    pub fn text(self, now: Clock) -> Option<String> {
        match self {
            Self::Untimed | Self::Took { .. } => self.took(),
            Self::Since(since) => Some(span(since, now.0)),
            Self::Until(until) if until <= now.0 => Some("now".into()),
            Self::Until(until) => Some(format!("in {}", span(now.0, until))),
        }
    }

    /// A finished duration, which reads the same at any time.
    pub fn took(self) -> Option<String> {
        match self {
            Self::Took { since, until } => Some(span(since, until)),
            Self::Untimed | Self::Since(_) | Self::Until(_) => None,
        }
    }
}

impl From<skyhook_display::job::RunTiming> for Timing {
    fn from(timing: skyhook_display::job::RunTiming) -> Self {
        use skyhook_display::job::RunTiming;
        match timing {
            RunTiming::Unstarted => Self::Untimed,
            RunTiming::Since(since) => Self::Since(since),
            RunTiming::Took { since, until } => Self::Took { since, until },
        }
    }
}

/// How long from `since` to `until` (epoch milliseconds).
pub fn span(since: i64, until: i64) -> String {
    duration(until.saturating_sub(since))
}

pub fn pretty(value: &impl serde::Serialize) -> String {
    serde_json::to_string_pretty(value).unwrap_or_default()
}

/// A model by its configured `provider/model` name, with the API model ID when it
/// differs from the model key.
pub fn model_label(name: &ModelRef, wire: Option<&WireModel>) -> String {
    match wire {
        Some(wire) if wire.as_str() != name.model.as_str() => format!("{name} ({wire})"),
        _ => name.to_string(),
    }
}

/// What `choice` runs on as `catalog` offers it: a delegation by its name before its
/// model's label, a model alone by its label.
pub fn choice_label(catalog: &skyhook_display::Catalog, choice: &ModelChoice) -> String {
    let label = |model: &ModelRef| {
        let served = catalog.model(model).map(|model| &model.served);
        model_label(model, served)
    };
    match (choice, catalog.runs_on(choice)) {
        (ModelChoice::Delegation(name), Some(model)) => format!("{name} · {}", label(model)),
        (ModelChoice::Delegation(name), None) => name.to_string(),
        (ModelChoice::Model(model), _) => label(model),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    impl Clock {
        pub(crate) fn at(millis: i64) -> Self {
            Self(millis)
        }
    }

    #[test]
    fn terminal_cleaning_preserves_unicode_lines_and_expands_tabs() {
        for (text, expected) in [
            ("plain 界👩‍💻", "plain 界👩‍💻"),
            ("a\tb\n", "a    b\n"),
            ("\u{1b}[31mred\u{1b}[0m\r\0", "[31mred[0m"),
        ] {
            assert_eq!(clean(text), expected);
            assert_eq!(*Clean::from(text), *expected);
        }
    }

    #[test]
    fn model_labels_add_the_api_model_only_when_it_differs() {
        let name: ModelRef = "openai/fast".parse().unwrap();
        for (wire, expected) in [
            (Some("gpt-5-mini"), "openai/fast (gpt-5-mini)"),
            (Some("fast"), "openai/fast"),
            (None, "openai/fast"),
        ] {
            let wire = wire.map(|wire| wire.parse::<WireModel>().unwrap());
            assert_eq!(model_label(&name, wire.as_ref()), expected);
        }
    }

    #[test]
    fn timings_count_up_down_or_stay_fixed() {
        let now = Clock::at(60_950);
        assert_eq!(Timing::Untimed.text(now), None);
        assert_eq!(Timing::Since(48_400).text(now).unwrap(), "12.5s");
        assert_eq!(Timing::Until(65_000).text(now).unwrap(), "in 4.0s");
        assert_eq!(Timing::Until(60_900).text(now).unwrap(), "now");
        let took = Timing::Took {
            since: 1_000,
            until: 4_200,
        };
        assert_eq!(took.text(now).unwrap(), "3.2s");
        assert_eq!(took.took().unwrap(), "3.2s");
        assert_eq!(Timing::Since(0).took(), None);
        assert_eq!(took.since(), Some(1_000));
        assert!(Timing::Since(0).live() && Timing::Until(0).live() && !took.live());
    }
}
