use std::collections::BTreeMap;

use serde::{Deserialize, Serialize, de, ser, ser::SerializeMap};
use skyhook_base::decode::{Context, Decode, Diagnostics, Node, Reach, Segment};

use super::{RouteError, Source, TargetConfig, TargetDefinition, TargetName, route};
use crate::file::section;

/// The `targets` of a configuration file: the rest of the file is no concern of its
/// targets', neither decoded nor refused. Each target holds by itself, and its route is
/// judged as a layer's that may name what another layer defines: a route reaching a
/// target the file does not define is left to whoever composes the file with others, and
/// any other fault it lays at the target is refused. Deserializing checks as decoding
/// does, so whatever a peer hands over holds as a file's targets do. Each is kept as the
/// file writes it too, which is what crosses to a peer.
#[derive(Clone, Debug, Default)]
pub struct FileTargets {
    targets: BTreeMap<TargetName, TargetDefinition>,
    written: BTreeMap<TargetName, TargetConfig>,
}

impl FileTargets {
    /// The targets `document` defines, or every refusal of them, each where the document
    /// writes it.
    pub fn of(document: &Node) -> Result<Self, Diagnostics> {
        let mut cx = Context::default();
        let written = section::<BTreeMap<String, TargetConfig>>(document, TARGETS, &mut cx);
        let mut targets = Self::default();
        for (name, config) in written.into_iter().flatten() {
            match config.check(name.clone(), Source::RootFile) {
                Ok(target) => targets.insert(target, config),
                Err(error) => cx.error_within(document, at(name, error.field()), error),
            }
        }
        for (name, error) in targets.faults() {
            cx.error_within(document, at(name.to_string(), error.field()), error);
        }
        cx.finish(Some(targets))
    }

    pub fn names(&self) -> impl Iterator<Item = &TargetName> {
        self.targets.keys()
    }

    /// Each target's settings as the file writes them, every secret as where it comes
    /// from alone ([`Shape::conceal_sources`](skyhook_base::decode::Shape::conceal_sources)).
    pub fn shown(&self) -> BTreeMap<TargetName, serde_json::Value> {
        let shape = TargetConfig::describe(Reach::Process);
        let shown = self.written.iter().map(|(name, config)| {
            let mut written = serde_json::to_value(config).expect("a target serializes");
            shape.conceal_sources(&mut written);
            (name.clone(), written)
        });
        shown.collect()
    }

    fn insert(&mut self, target: TargetDefinition, written: TargetConfig) {
        self.written.insert(target.name.clone(), written);
        self.targets.insert(target.name.clone(), target);
    }

    /// Each fault of a route through these targets, by the target at fault.
    fn faults(&self) -> impl Iterator<Item = (&TargetName, RouteError)> {
        let fault = |(name, target)| match route(&self.targets, target) {
            Ok(_) | Err(RouteError::UnknownReference { .. }) => None,
            Err(error) => (error.target() == name).then_some((name, error)),
        };
        self.targets.iter().filter_map(fault)
    }
}

impl IntoIterator for FileTargets {
    type Item = TargetDefinition;
    type IntoIter = std::collections::btree_map::IntoValues<TargetName, TargetDefinition>;

    fn into_iter(self) -> Self::IntoIter {
        self.targets.into_values()
    }
}

/// Each target as the document a file writes: a compact wire, which places fields by
/// position, could not tell which of the settings a target leaves out it left out.
impl Serialize for FileTargets {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut map = serializer.serialize_map(Some(self.written.len()))?;
        for (name, config) in &self.written {
            let written = serde_json::to_value(config).map_err(ser::Error::custom)?;
            map.serialize_entry(name, &written)?;
        }
        map.end()
    }
}

impl<'de> Deserialize<'de> for FileTargets {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let mut targets = Self::default();
        for (name, written) in BTreeMap::<String, serde_json::Value>::deserialize(deserializer)? {
            let config = TargetConfig::deserialize(written).map_err(de::Error::custom)?;
            let target = config.check(name, Source::RootFile);
            targets.insert(target.map_err(de::Error::custom)?, config);
        }
        if let Some((_, error)) = targets.faults().next() {
            return Err(de::Error::custom(error));
        }
        Ok(targets)
    }
}
/// The setting `field` of the target `name` leads to, the target itself with no field.
pub fn at(name: String, field: impl IntoIterator<Item = &'static str>) -> Vec<Segment> {
    let field = field.into_iter().map(|key| Segment::Key(key.into()));
    [Segment::Key(TARGETS.into()), Segment::Key(name)]
        .into_iter()
        .chain(field)
        .collect()
}

const TARGETS: &str = "targets";

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn decoded(text: &str) -> Result<Vec<String>, String> {
        let file = std::path::Path::new("/home/me/config.yaml");
        let document = crate::yaml::read(text, Some(file.into())).unwrap();
        let targets = FileTargets::of(&document).map_err(|refused| refused.to_string())?;
        Ok(targets
            .into_iter()
            .map(|target| target.name.into())
            .collect())
    }

    /// A file's targets are taken as they hold by themselves, whatever they name, and
    /// the rest of the file is not read; each one that does not hold is refused where
    /// the file writes it, a machine among what no file sets and a password whose form no
    /// machine could read among them.
    #[test]
    fn a_files_targets_hold_by_themselves_and_are_refused_where_written() {
        let blank = "targets:\n  pw:\n    host: h\n    transport: {ssh: {password: ' '}}\n";
        assert_eq!(
            decoded(blank).unwrap_err(),
            "/home/me/config.yaml:4:33: `targets.pw.transport.ssh.password`: ssh.password: \
             must not be blank"
        );
        let behind = "targets:\n  db:\n    host: db\n    transport: {ssh: {}}\n    via: gateway\n";
        let other = "server: https://skyhook.example\nproviders: {mine: {dialect: nonsense}}\n";
        assert_eq!(decoded(&format!("{other}{behind}")).unwrap(), ["db"]);
        assert!(decoded("").unwrap().is_empty());
        let refused = decoded(&format!("{behind}    machine: lab\n")).unwrap_err();
        assert_eq!(
            refused,
            "/home/me/config.yaml:6:5: `targets.db.machine`: unknown field `machine`, expected \
             one of `host`, `os`, `transport`, `workspace`, `via`, `origin`"
        );
        let invalid = "targets:\n  root:\n    host: r\n    transport: {ssh: {}}\n  web:\n    host: 'a b'\n    transport: {ssh: {}}\n";
        assert_eq!(
            decoded(invalid).unwrap_err(),
            "/home/me/config.yaml:3:5: `targets.root`: target name `root` is reserved for the \
             session's root; choose a different name\n/home/me/config.yaml:6:11: \
             `targets.web.host`: invalid target hostname `a b`"
        );
    }

    /// A route among a file's targets that fails at one of them is refused at its
    /// setting, decoded or handed over; a route reaching a target the file does not
    /// define is not.
    #[test]
    fn a_files_targets_are_refused_for_a_fault_on_their_routes() {
        let winrm = json!({"host": "w", "transport": {"winrm":
            {"user": "u", "password": "pw", "auth": "negotiate", "tls": "system"}}});
        let app = json!({"host": "a", "transport": {"ssh": {}}, "via": "win"});
        let winrm_jump = json!({"app": app, "win": winrm});
        let leaving =
            json!({"app": app, "win": {"host": "w", "transport": {"ssh": {}}, "via": "gateway"}});
        let document = |targets: &serde_json::Value| {
            let file = std::path::Path::new("/home/me/config.yaml");
            let text = serde_json::to_string(&json!({ "targets": targets })).unwrap();
            let document = crate::yaml::read(&text, Some(file.into())).unwrap();
            FileTargets::of(&document)
                .map(drop)
                .map_err(|refused| refused.to_string())
        };
        let handed = |targets: &serde_json::Value| {
            let handed = serde_json::from_value::<FileTargets>(targets.clone());
            handed.map(drop).map_err(|refused| refused.to_string())
        };
        let jump = "target `app`: `via` must name a target of type `ssh`; `win` is `winrm`";
        assert_eq!(
            document(&winrm_jump).unwrap_err(),
            format!("/home/me/config.yaml:1:60: `targets.app.via`: {jump}")
        );
        assert_eq!(handed(&winrm_jump).unwrap_err(), jump);
        document(&leaving).unwrap();
        handed(&leaving).unwrap();
    }

    /// What a peer hands over holds as a file's targets do: one that does not hold by
    /// itself is refused as it is deserialized, and one that does crosses unchanged.
    #[test]
    fn a_hand_over_holds_as_a_files_targets_do() {
        let ssh = serde_json::json!({"ssh": {"password": {"env": "PW"}}});
        let handed = |name: &str, target: serde_json::Value| {
            serde_json::from_value::<FileTargets>(serde_json::json!({ name: target }))
        };
        for (name, target) in [
            ("root", serde_json::json!({"host": "h", "transport": ssh})),
            ("db", serde_json::json!({"host": "a b", "transport": ssh})),
            (
                "db",
                serde_json::json!({"host": "h", "transport": ssh, "machine": "lab"}),
            ),
            (
                "db",
                serde_json::json!({"host": "h", "transport": ssh, "via": "root"}),
            ),
            (
                "db",
                serde_json::json!({"host": "h", "transport": ssh, "via": "g", "origin": "g"}),
            ),
        ] {
            assert!(handed(name, target.clone()).is_err(), "{name}: {target}");
        }
        let target = serde_json::json!({"host": "h", "transport": ssh, "via": "gateway"});
        let crossed = serde_json::to_value(handed("db", target).unwrap()).unwrap();
        assert_eq!(crossed["db"]["via"], "gateway");
        let again = serde_json::from_value::<FileTargets>(crossed.clone()).unwrap();
        assert_eq!(serde_json::to_value(again).unwrap(), crossed);
    }
}
