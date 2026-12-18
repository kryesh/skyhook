//! Delegations: the model a session that selects one runs on, and the models its agents
//! may choose for their children, each described by the delegation's hint.
use std::fmt;

use indexmap::IndexMap;
use serde::{Deserialize, Serialize};
use skyhook_base::{
    decode::{Context, Decode, Node, Reach, Shape},
    newtype::{Blank, Prose, nonblank},
    string_newtype,
};

use super::row::Row;
use crate::provider::model::ModelRef;

string_newtype! {
    /// The name a delegation is declared under and selected by.
    #[derive(PartialOrd, Ord)]
    pub struct DelegationName(Blank) = |name| nonblank("delegation name", name);
}

/// What an agent is offered for its children: models in the order offered, each with the
/// hint it is offered with. Made only from a mapping, so no model is offered twice.
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
pub struct Delegates(Vec<(ModelRef, Prose)>);

impl Delegates {
    pub fn iter(&self) -> impl Iterator<Item = (&ModelRef, &Prose)> {
        self.0.iter().map(|(model, hint)| (model, hint))
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

impl FromIterator<(ModelRef, Prose)> for Delegates {
    fn from_iter<I: IntoIterator<Item = (ModelRef, Prose)>>(children: I) -> Self {
        let children: IndexMap<_, _> = children.into_iter().collect();
        Self(children.into_iter().collect())
    }
}

/// Written as a mapping of model to hint, set whole.
impl Decode for Delegates {
    fn decode(node: &Node, cx: &mut Context) -> Option<Self> {
        let children = IndexMap::<ModelRef, Prose>::decode(node, cx)?;
        Some(children.into_iter().collect())
    }

    /// Its children are offered in the order written.
    fn describe(reach: Reach) -> Shape {
        IndexMap::<ModelRef, Prose>::describe(reach).ordered()
    }
}

impl Serialize for Delegates {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_map(self.iter())
    }
}

impl<'de> Deserialize<'de> for Delegates {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let children = IndexMap::<ModelRef, Prose>::deserialize(deserializer)?;
        Ok(children.into_iter().collect())
    }
}

/// A delegation as configured: the model a session that selects it runs on, which is a
/// model and never another delegation, and what its agents are offered.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, Decode)]
#[serde(deny_unknown_fields)]
pub struct Delegation {
    #[decode(label = "Model")]
    pub model: ModelRef,
    #[decode(label = "Children", key_label = "Model", called = "child", writing = Words)]
    pub children: Delegates,
}

/// What a configuration leaves out of the delegations it offers, as it says so to the
/// people who load it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, thiserror::Error)]
#[serde(rename_all = "snake_case")]
pub enum LeftOut {
    #[error("Delegation `{name}` is not offered: its model `{model}` is not configured.")]
    Delegation {
        name: DelegationName,
        model: ModelRef,
    },
    #[error("Delegation `{delegation}` offers no `{model}`: it is not configured.")]
    Child {
        delegation: DelegationName,
        model: ModelRef,
    },
    #[error(
        "The default delegation `{name}` is not offered, so new sessions start on the default \
         model."
    )]
    Default { name: DelegationName },
}

impl LeftOut {
    /// Where the setting is that names what is not configured, of a delegation whose
    /// children are under `children`: its model, or its child of that model; none for the
    /// row as a whole.
    pub fn path(&self, children: &str) -> Vec<String> {
        match self {
            Self::Delegation { .. } => vec!["model".to_owned()],
            Self::Child { model, .. } => vec![children.to_owned(), model.to_string()],
            Self::Default { .. } => Vec::new(),
        }
    }

    /// The row of the shared configuration that writes what it leaves out of its own
    /// delegations, the delegation's or `default_delegation`, where a row can be named so.
    /// What a product leaves out of its own delegation is of its settings, which this names
    /// no row of.
    pub fn row(&self) -> Option<Row> {
        Some(match self {
            Self::Delegation { name, .. }
            | Self::Child {
                delegation: name, ..
            } => Row::Entry {
                machine: None,
                section: "delegations".parse().ok()?,
                name: name.as_str().parse().ok()?,
            },
            Self::Default { .. } => Row::Value {
                machine: None,
                key: "default_delegation".parse().ok()?,
            },
        })
    }
}

/// What a person selects a session to run on: a delegation, or a model alone, whose
/// agents are offered no model.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ModelChoice {
    Delegation(DelegationName),
    Model(ModelRef),
}

impl From<ModelRef> for ModelChoice {
    fn from(model: ModelRef) -> Self {
        Self::Model(model)
    }
}

impl fmt::Display for ModelChoice {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Delegation(name) => name.fmt(f),
            Self::Model(model) => model.fmt(f),
        }
    }
}

#[cfg(test)]
mod tests {
    use skyhook_base::decode::Names;

    use super::*;

    #[test]
    fn a_delegation_names_a_model_and_describes_each_child() {
        let delegation = |model: &str, children: serde_json::Value| {
            crate::tests::decode::<Delegation>(serde_json::json!({
                "model": model,
                "children": children,
            }))
        };
        let children = serde_json::json!({"beta/mini": "Bulk renames", "alpha/large": "Deep"});
        let decoded = delegation("alpha/large", children.clone()).unwrap();
        let order = Vec::from_iter(decoded.children.iter().map(|(model, _)| model.to_string()));
        assert_eq!(order, ["beta/mini", "alpha/large"]);
        let unqualified = delegation("beta", children).unwrap_err().to_string();
        assert!(
            unqualified.ends_with("`model`: a model is named provider/model"),
            "{unqualified}"
        );
        let blank = delegation("alpha/large", serde_json::json!({"alpha/small": " "}));
        let blank = blank.unwrap_err().to_string();
        assert!(
            blank.ends_with("`children.alpha/small`: text must not be blank"),
            "{blank}"
        );
    }

    /// A delegation's model is described as naming a configured model, and its children by
    /// the models they name, in the order written, each added as a child.
    #[test]
    fn a_delegations_model_and_children_name_models() {
        let Shape::Record(record) = Delegation::describe(Reach::Process) else {
            panic!("a delegation is a record");
        };
        let model = record.field("model").map(|field| &field.shape);
        assert_eq!(model, Some(&Shape::Names(Names::Model)));
        let Some(Shape::Map {
            key,
            names,
            ordered,
            called,
            ..
        }) = record.field("children").map(|field| &field.shape)
        else {
            panic!("children are a mapping");
        };
        assert_eq!(
            (key.as_deref(), *names, *ordered, called.as_deref()),
            (Some("Model"), Some(Names::Model), true, Some("child"))
        );
    }

    /// What is not configured is named at the setting that names it: a delegation's model,
    /// its child of that model, or the row as a whole.
    #[test]
    fn what_is_left_out_is_placed_at_its_setting() {
        let (name, model): (DelegationName, ModelRef) =
            ("review".parse().unwrap(), "alpha/large".parse().unwrap());
        let delegation = LeftOut::Delegation {
            name: name.clone(),
            model: model.clone(),
        };
        let child = LeftOut::Child {
            delegation: name.clone(),
            model,
        };
        assert_eq!(delegation.path("children"), ["model"]);
        assert_eq!(child.path("children"), ["children", "alpha/large"]);
        assert!(LeftOut::Default { name }.path("children").is_empty());
    }
}
