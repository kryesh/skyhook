//! Prompt text: embedded Tera templates, each checked at registration to read only the
//! names its context defines. Every template renders from one agent's context: the
//! library's for its system prompt, and a host's, beside them, for its persona and its
//! modes' instructions.

use std::{
    collections::BTreeMap,
    fmt::Write as _,
    sync::{Arc, LazyLock},
};

use indexmap::IndexMap;
use serde::Serialize;

use crate::config::mode::Instructions;
use crate::target::TargetDefinition;
use skyhook_base::{
    newtype::{Blank, Prose, nonblank},
    string_newtype,
};
use skyhook_config::target::TargetRef;
use skyhook_display::config::mode::ModeName;
use skyhook_display::product::Rooting;
use skyhook_display::provider::model::StateMode;
use skyhook_display::tool::policy::{Capability, CapabilitySet, HostCapabilityDeclaration};
use skyhook_display::{
    config::mode::{Edition, Mode},
    session::{cell, path_cell},
};
use skyhook_worker::target::Facts;

string_newtype! {
    /// The name a template is registered and included under, such as `skyhook/system.md`.
    pub struct TemplateName(Blank) = |name| nonblank("template name", name);
}

/// A template's text as embedded. Its final newline is not part of it, so an include
/// can sit mid-line.
pub enum Source {
    Template(&'static str),
    /// Included as written and never parsed, such as a script shown to the model, which
    /// stays valid in its own language.
    Verbatim(&'static str),
}

#[derive(Debug, thiserror::Error)]
#[error("prompt template: {0}")]
pub struct TemplateError(Box<tera::Error>);

impl From<tera::Error> for TemplateError {
    fn from(error: tera::Error) -> Self {
        Self(Box::new(error))
    }
}

/// Each template `name` under `prefix/`, from its file in the invoking crate's `src/prompts`:
/// a Tera template's file name adds `.tera`, a verbatim one's is the name.
#[macro_export]
macro_rules! templates {
    ($prefix:literal: $($kind:ident $name:literal),* $(,)?) => {
        [$((
            concat!($prefix, "/", $name),
            $crate::prompts::Source::$kind(include_str!($crate::templates!(@$kind $name))),
        )),*]
    };
    (@Template $name:literal) => { concat!("prompts/", $name, ".tera") };
    (@Verbatim $name:literal) => { concat!("prompts/", $name) };
}

/// The library's templates, and a host's beside them.
pub struct Templates {
    tera: Arc<tera::Tera>,
    keys: Arc<Keys>,
}

impl Templates {
    /// The library's templates with the host's `sources` under their names. Every agent's
    /// context holds a key for each built-in capability, each of the host's `declared`
    /// capabilities and each of the `modes` its templates may name, configured or not. A
    /// template reading a name its context does not define is refused, with the names its
    /// includes read: only the system prompt reads the parts placed around an agent's
    /// context. Two names read alike are refused.
    pub fn with(
        sources: impl IntoIterator<Item = (&'static str, Source)>,
        declared: &[HostCapabilityDeclaration],
        modes: &[ModeName],
    ) -> Result<Self, TemplateError> {
        let keys = Arc::new(Keys::new(declared, modes)?);
        // Which names a context defines does not depend on what the agent holds.
        let capabilities = CapabilitySet::default();
        let workspace = skyhook_base::path::TargetPath::from("");
        let agent = Agent {
            depth: 0,
            available_depth: 0,
            capabilities: &capabilities,
            mode: None,
            modes: &IndexMap::new(),
            workspace: &workspace,
            target: &TargetRef::Root,
            definition: None,
            facts: None,
            rooting: Rooting::Workspace,
        };
        let context = PromptContext::new(&agent, &keys, None);
        let system = System::new(context, false, None, None, &[]);
        let agent = tera::Context::from_serialize(&system.agent)?;
        let system = tera::Context::from_serialize(&system)?;
        let tera = registered(
            LIBRARY.into_iter().chain(sources),
            |template, read| match template {
                SYSTEM | INSTRUCTIONS => system.contains_key(read),
                _ => agent.contains_key(read),
            },
        )?;
        Ok(Self {
            tera: Arc::new(tera),
            keys,
        })
    }
}

/// `sources` under their names, refusing a template that reads a name for which
/// `defined(template, name)` is false.
fn registered(
    sources: impl IntoIterator<Item = (&'static str, Source)>,
    defined: impl Fn(&str, &str) -> bool,
) -> Result<tera::Tera, TemplateError> {
    let mut tera = tera::Tera::default();
    tera.autoescape_on(Vec::<&str>::new());
    tera.register_filter(
        "json",
        |value: tera::Value, _: tera::Kwargs, _: &tera::State| {
            serde_json::to_string(&value).map_err(tera::Error::message)
        },
    );
    // Verbatim text reaches the render as a value, so the parser never sees it; its
    // template only outputs that value, keeping it includable by name.
    let mut verbatim = BTreeMap::new();
    let sources: Vec<_> = (sources.into_iter())
        .map(|(name, source)| match source {
            Source::Template(text) => (name, text.trim_suffix('\n').to_owned()),
            Source::Verbatim(text) => {
                verbatim.insert(name, text.trim_suffix('\n'));
                (name, format!("{{{{ {VERBATIM}[{name:?}] }}}}"))
            }
        })
        .collect();
    tera.global_context().insert(VERBATIM, &verbatim);
    tera.add_raw_templates(sources.iter().map(|(name, text)| (name, text)))?;
    let mut reads = (sources.iter())
        .map(|(name, _)| Ok((*name, tera.get_template_variables(name)?)))
        .collect::<Result<Vec<_>, tera::Error>>()?;
    // An included template reads no more than its includer, so a name it reads is
    // refused as its own.
    reads.sort_by_key(|(_, read)| read.len());
    for (name, read) in reads {
        let defined = |read: &&str| *read == VERBATIM || defined(name, read);
        if let Some(undefined) = read.iter().find(|read| !defined(read)) {
            let message = format!("template `{name}` reads undefined `{undefined}`");
            return Err(tera::Error::message(message).into());
        }
    }
    Ok(tera)
}

/// The name a template reads `name` of `kind` by: `kind_name`, with every character of
/// `name` but an ASCII letter or digit spelt `_`.
fn key(kind: &str, name: &str) -> String {
    let name = name
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' });
    format!("{kind}_{}", name.collect::<String>())
}

/// What every agent's context holds a key for beside its own fields: each built-in and
/// declared capability, and each mode a host's templates may name.
struct Keys {
    capabilities: Vec<(String, Capability)>,
    modes: Vec<(ModeName, String)>,
}

impl Keys {
    /// The keys of the built-in capabilities, `declared` and `modes`; two names spelt as
    /// one key are refused.
    fn new(
        declared: &[HostCapabilityDeclaration],
        modes: &[ModeName],
    ) -> Result<Self, tera::Error> {
        let mut spelt = BTreeMap::new();
        let mut keyed = |kind, name: &str| {
            let key = key(kind, name);
            match spelt.insert(key.clone(), name.to_owned()) {
                Some(other) => Err(tera::Error::message(format!(
                    "`{other}` and `{name}` are both read as `{key}`"
                ))),
                None => Ok(key),
            }
        };
        let declared = declared
            .iter()
            .map(|declared| Capability::Host(declared.name.clone()));
        let capabilities = (Capability::ALL.into_iter().chain(declared))
            .map(|capability| Ok((keyed("capability", capability.as_str())?, capability)))
            .collect::<Result<_, tera::Error>>()?;
        let modes = (modes.iter())
            .map(|mode| Ok((mode.clone(), keyed("mode", mode.as_str())?)))
            .collect::<Result<_, tera::Error>>()?;
        Ok(Self {
            capabilities,
            modes,
        })
    }
}

const LIBRARY: [(&str, Source); 10] = crate::templates!["skyhook":
    Template "system.md",
    Template "instructions.md",
    Template "root.md",
    Template "child.md",
    Template "workspace.md",
    Template "scratch.md",
    Template "todo.md",
    Template "lifecycle.md",
    Template "targets.md",
    Template "agents.md",
];

const SYSTEM: &str = "skyhook/system.md";
const INSTRUCTIONS: &str = "skyhook/instructions.md";
const STATE: &str = concat!("\n\n", include_str!("prompts/state.md")).trim_ascii_end();

/// Rendered once for an agent's mode. Only the state explanation depends on the model.
#[derive(Clone)]
pub(crate) struct SystemPrompt {
    before_state: String,
    after_state: String,
}

impl SystemPrompt {
    pub(crate) fn text(&self, mode: StateMode) -> String {
        let state = if mode.is_sent() { STATE } else { "" };
        [self.before_state.as_str(), state, &self.after_state].concat()
    }
}

/// The global holding every verbatim source's text by name.
const VERBATIM: &str = "verbatim";

/// What renders every agent's prompt in a session: the templates and the host's persona
/// template.
#[derive(Clone)]
pub struct Prompts {
    tera: Arc<tera::Tera>,
    keys: Arc<Keys>,
    persona: Option<TemplateName>,
}

impl Default for Prompts {
    /// The library's templates alone.
    fn default() -> Self {
        static LIBRARY: LazyLock<Templates> =
            LazyLock::new(|| Templates::with([], &[], &[]).expect("library templates parse"));
        Self {
            tera: LIBRARY.tera.clone(),
            keys: LIBRARY.keys.clone(),
            persona: None,
        }
    }
}

impl Prompts {
    /// The host's `templates`, with its `persona` template placed after each agent's role.
    pub fn host(templates: &Templates, persona: TemplateName) -> Self {
        Self {
            tera: templates.tera.clone(),
            keys: templates.keys.clone(),
            persona: Some(persona),
        }
    }

    /// `mode` as `agent`, entering it, runs it: a template instructing it rendered for it.
    pub fn edition(
        &self,
        mode: &Mode<Instructions>,
        agent: &Agent<'_>,
    ) -> Result<Edition, TemplateError> {
        let instructions = match &mode.instructions {
            Some(Instructions::Text(text)) => Some(text.clone()),
            Some(Instructions::Template(name)) => {
                let text = self.render(name.as_str(), agent)?;
                let blank = |_| tera::Error::message(format!("template `{name}` renders blank"));
                Some(text.parse().map_err(blank)?)
            }
            None => None,
        };
        Ok(Edition {
            capabilities: mode.capabilities.clone(),
            instructions,
            hint: mode.hint.clone(),
        })
    }

    /// The system prompt of `agent`: the library's parts with the persona rendered for it,
    /// its mode's `instructions` and the workspace's `files`, as written.
    pub(crate) fn system(
        &self,
        agent: &Agent<'_>,
        instructions: Option<&Prose>,
        files: &[String],
    ) -> Result<SystemPrompt, TemplateError> {
        let child = agent.depth != 0;
        let agent = self.context(agent);
        let persona = self.persona.as_ref();
        let persona = persona
            .map(|name| self.rendered(name.as_str(), &agent))
            .transpose()?;
        let persona = persona.as_deref();
        let system = System::new(agent, child, persona, instructions, files);
        let context = tera::Context::from_serialize(&system)?;
        Ok(SystemPrompt {
            before_state: self.tera.render(SYSTEM, &context)?,
            after_state: self.tera.render(INSTRUCTIONS, &context)?,
        })
    }

    fn context(&self, agent: &Agent<'_>) -> PromptContext {
        // The library templates don't read the full type. Hosts can read it even when
        // Tera doesn't list it, through __tera_context or an implicit component argument.
        let job_view = self
            .persona
            .is_some()
            .then(crate::tool::catalog::job_view_type);
        PromptContext::new(agent, &self.keys, job_view)
    }

    /// Template `name` rendered from `agent`'s context.
    fn render(&self, name: &str, agent: &Agent<'_>) -> Result<String, TemplateError> {
        self.rendered(name, &self.context(agent))
    }

    fn rendered(&self, name: &str, agent: &PromptContext) -> Result<String, TemplateError> {
        let context = tera::Context::from_serialize(agent)?;
        Ok(self.tera.render(name, &context)?)
    }
}

/// An agent's contract as its prompt describes it.
pub struct Agent<'a> {
    pub depth: usize,
    pub available_depth: usize,
    pub capabilities: &'a CapabilitySet,
    pub mode: Option<&'a ModeName>,
    /// The configured modes, of which it may give a child those offered to it.
    pub modes: &'a IndexMap<ModeName, Mode<Instructions>>,
    pub workspace: &'a skyhook_base::path::TargetPath,
    pub target: &'a TargetRef,
    /// The target's definition; None on the session host.
    pub definition: Option<TargetDefinition>,
    /// What the target's machine reported about itself, when it is known.
    pub facts: Option<Facts>,
    pub rooting: Rooting,
}

/// What the system prompt renders from: the agent's context and the parts around it.
#[derive(Serialize)]
struct System {
    #[serde(flatten)]
    agent: PromptContext,
    /// Task roles include unattended roots, but only children must drain owned work.
    child: bool,
    persona: Option<String>,
    /// The mode's instructions, then the workspace's files.
    instructions: Vec<String>,
}

impl System {
    fn new(
        agent: PromptContext,
        child: bool,
        persona: Option<&str>,
        instructions: Option<&Prose>,
        files: &[String],
    ) -> Self {
        let mode = instructions.map(|text| {
            let name = serde_json::json!(agent.mode);
            format!("<mode name={name}>\n{}\n</mode>", text.as_str().trim())
        });
        Self {
            child,
            persona: persona.map(|text| text.trim().to_owned()),
            instructions: mode.into_iter().chain(files.iter().cloned()).collect(),
            agent,
        }
    }
}

/// Whether an agent converses with the user, as a root that can ask them, or works an
/// assigned task to its result, as a child or as a root no one answers.
#[derive(Serialize)]
#[serde(rename_all = "lowercase")]
enum Role {
    Root,
    Child,
}

/// What every library template may read.
#[derive(Serialize)]
struct PromptContext {
    role: Role,
    /// How deep its children may delegate.
    available_depth: usize,
    /// Each capability's key, whether the agent holds it, and each mode's, whether it is
    /// offered to the agent.
    #[serde(flatten)]
    flags: BTreeMap<String, bool>,
    mode: Option<ModeName>,
    rooting: Rooting,
    /// Its `context` lines: the workspace, the target where it may choose one, its
    /// machine's operating system and time zone when they are known, with the shell where it
    /// may run commands, and how deep its children may delegate where it may start them.
    context: String,
    /// The type every direct tool result follows.
    job_view: Option<&'static str>,
}

impl PromptContext {
    fn new(agent: &Agent<'_>, keys: &Keys, job_view: Option<&'static str>) -> Self {
        let definition = agent.definition.as_ref();
        let mut context = format!("workspace:{}", path_cell(agent.workspace.as_str()));
        if let Some(name) = agent.capabilities.visible_target(agent.target) {
            write!(context, "\ntarget:{}", cell(&name.to_string())).expect("strings take writes");
            // A machine its host links is reached by no host of its own.
            let remote = match definition {
                None => Some(("localhost", None, None)),
                Some(target) => (target.remote())
                    .map(|remote| (&*remote.host, remote.via.as_ref(), remote.origin.target())),
            };
            if let Some((host, via, origin)) = remote {
                write!(context, " host={}", cell(host)).expect("strings take writes");
                for (key, route) in [("via", via), ("origin", origin)] {
                    if let Some(route) = route {
                        write!(context, " {key}={}", cell(route.as_str()))
                            .expect("strings take writes");
                    }
                }
            }
        }
        if let Some(facts) = &agent.facts {
            let os = facts.platform.os;
            write!(context, "\nos:{os}").expect("strings take writes");
            if agent.capabilities.contains(&Capability::Exec) {
                write!(context, " shell={}", os.shell()).expect("strings take writes");
            }
            let zone = &facts.zone;
            let name = zone.name.as_deref().map(|name| format!("{} ", cell(name)));
            let sign = if zone.offset < 0 { '-' } else { '+' };
            let seconds = zone.offset.unsigned_abs();
            write!(
                context,
                "\ntz:{}{sign}{:02}:{:02}",
                name.unwrap_or_default(),
                seconds / 3600,
                seconds % 3600 / 60
            )
            .expect("strings take writes");
        }
        if agent.capabilities.contains(&Capability::Agents) {
            write!(context, "\navailable_depth:{}", agent.available_depth)
                .expect("strings take writes");
        }
        let offered = |mode: &Mode<Instructions>| mode.offered_to(agent.capabilities);
        let held = (keys.capabilities.iter())
            .map(|(key, capability)| (key.clone(), agent.capabilities.contains(capability)));
        let named = (keys.modes.iter())
            .map(|(name, key)| (key.clone(), agent.modes.get(name).is_some_and(offered)));
        Self {
            role: match agent.depth {
                0 if agent.capabilities.contains(&Capability::Interactive) => Role::Root,
                _ => Role::Child,
            },
            available_depth: agent.available_depth,
            flags: held.chain(named).collect(),
            mode: agent.mode.cloned(),
            rooting: agent.rooting,
            context,
            job_view,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use skyhook_base::{
        host::{Arch, Os, Platform},
        path::TargetPath,
    };
    use skyhook_worker::target::TimeZone;

    static WORKSPACE: std::sync::LazyLock<skyhook_base::path::TargetPath> =
        std::sync::LazyLock::new(|| "/workspace".into());

    static UNCONFIGURED: LazyLock<IndexMap<ModeName, Mode<Instructions>>> =
        LazyLock::new(IndexMap::new);

    /// A root on the session host holding `capabilities`, in no mode and with none
    /// configured.
    fn root(capabilities: &CapabilitySet) -> Agent<'_> {
        Agent {
            depth: 0,
            available_depth: 0,
            capabilities,
            mode: None,
            modes: &UNCONFIGURED,
            workspace: &WORKSPACE,
            target: &TargetRef::Root,
            definition: None,
            facts: None,
            rooting: Rooting::Workspace,
        }
    }

    /// What follows the paragraph `text` opens with, when that paragraph ends in its agent's
    /// `role`.
    fn after_role<'a>(text: &'a str, role: &str) -> Option<&'a str> {
        let (opening, rest) = text.split_once("\n\n")?;
        opening.ends_with(role).then_some(rest)
    }

    /// A bare root's prompt carries no capability-gated fragment, and works its task as a
    /// child does until it can ask the user; a child given every part carries the fragments
    /// its grants open, and its persona, its mode's instructions as they render for it, its
    /// instruction file and its target, in order.
    #[test]
    fn system_prompts_carry_the_parts_their_agent_is_given() {
        let gated = ["skyhook/targets.md", "skyhook/agents.md"];
        let inputs = ["Persona text.", "Mode text.", "Instruction file.", "jump"];

        let read = [Capability::Read].into_iter().collect();
        let bare = root(&read);
        let library = Prompts::default();
        let text = library
            .system(&bare, None, &[])
            .unwrap()
            .text(StateMode::Dynamic);
        let fragments = gated.map(|name| library.render(name, &bare).unwrap());
        for absent in &fragments {
            assert!(!text.contains(absent), "{absent}");
        }
        let task = library.render("skyhook/child.md", &bare).unwrap();
        let role = format!("{task} Wait for needed work before returning.");
        assert!(after_role(&text, &role).is_some(), "{text}");
        assert!(!text.contains("cannot complete"));
        let interactive = [Capability::Read, Capability::Interactive]
            .into_iter()
            .collect();
        let asking = root(&interactive);
        let text = library
            .system(&asking, None, &[])
            .unwrap()
            .text(StateMode::Dynamic);
        let role = "Report jobs you leave running.";
        assert!(after_role(&text, role).is_some(), "{text}");
        assert!(!text.contains(&task));

        let declared = [HostCapabilityDeclaration {
            name: "host.look".parse().unwrap(),
            title: "Look".into(),
        }];
        let capabilities = [Capability::Read, Capability::Targets, Capability::Agents];
        let capabilities = capabilities
            .into_iter()
            .chain([Capability::Host(declared[0].name.clone())]);
        let capabilities: CapabilitySet = capabilities.collect();
        let look = Mode {
            capabilities: capabilities.clone().try_into().unwrap(),
            instructions: Some(Instructions::Template("host/look.md".parse().unwrap())),
            hint: Some("Looks".parse().unwrap()),
            description: None,
        };
        let modes = IndexMap::from([("look-up".parse().unwrap(), look)]);
        let look = "{% if capability_agents %}Mode text.{% endif %}";
        let sources = [
            (
                "host/persona.md",
                Source::Template("Persona text. {{ role }}"),
            ),
            ("host/look.md", Source::Template(look)),
            (
                "host/keys.md",
                Source::Template("{{ capability_host_look }}/{{ mode_look_up }}"),
            ),
        ];
        let named: Vec<_> = modes.keys().cloned().collect();
        let templates = Templates::with(sources, &declared, &named).unwrap();
        let prompts = Prompts::host(&templates, "host/persona.md".parse().unwrap());
        let unattended = prompts
            .system(&bare, None, &[])
            .unwrap()
            .text(StateMode::Dynamic);
        assert!(unattended.contains("Persona text. child"));
        let target = TargetDefinition {
            name: "box".parse().unwrap(),
            os: Os::Windows,
            workspace: "/remote".into(),
            endpoint: skyhook_config::target::Endpoint::Remote(Box::new(
                skyhook_config::target::Remote {
                    host: "box.example".into(),
                    connection: skyhook_config::target::Connection::Ssh(Default::default()),
                    via: Some("jump".parse().unwrap()),
                    origin: skyhook_config::target::Origin::Root,
                },
            )),
            source: crate::target::tests::CONFIGURED,
            revision: 1,
        };
        let child = Agent {
            depth: 1,
            available_depth: 2,
            capabilities: &capabilities,
            mode: Some(&named[0]),
            modes: &modes,
            workspace: &"/remote/work".into(),
            target: &TargetRef::Named(target.name.clone()),
            definition: Some(target.clone()),
            facts: Some(Facts {
                platform: Platform {
                    os: Os::Windows,
                    arch: Arch::X86_64,
                },
                zone: TimeZone {
                    name: Some("America/St_Johns".into()),
                    offset: -(3 * 3600 + 30 * 60),
                },
                authorization_root: TargetPath::new("/remote"),
                cache: None,
            }),
            rooting: Rooting::Workspace,
        };
        let edition = prompts.edition(&modes[0], &child).unwrap();
        let files = ["Instruction file.".to_owned()];
        let text = prompts
            .system(&child, edition.instructions.as_ref(), &files)
            .unwrap()
            .text(StateMode::Dynamic);
        let role = format!("{task} You cannot complete while owned work is active.");
        assert!(after_role(&text, &role).is_some(), "{text}");
        for name in gated {
            let fragment = prompts.render(name, &child).unwrap();
            assert!(text.contains(&fragment), "{name}");
        }
        // Only an agent with depth to give is told what a child does with it.
        let gives = |available_depth| {
            let agent = Agent {
                available_depth,
                definition: None,
                facts: None,
                ..child
            };
            let fragment = prompts.render("skyhook/agents.md", &agent).unwrap();
            fragment.contains("A child given depth")
        };
        assert_eq!([1, 2].map(gives), [false, true]);
        let positions = inputs.map(|part| text.find(part).unwrap_or_else(|| panic!("{part}")));
        assert!(positions.is_sorted());
        // It reads that it holds the host's capability and is offered the mode, which it is
        // not where the mode is not configured; an agent holding neither reads that it is not.
        assert_eq!(prompts.render("host/keys.md", &child).unwrap(), "true/true");
        let unconfigured = Agent {
            modes: &UNCONFIGURED,
            definition: None,
            facts: None,
            ..child
        };
        let unconfigured = prompts.render("host/keys.md", &unconfigured).unwrap();
        assert_eq!(unconfigured, "true/false");
        let reading = Agent {
            capabilities: &read,
            definition: None,
            facts: None,
            ..child
        };
        let read_only = prompts.render("host/keys.md", &reading).unwrap();
        assert_eq!(read_only, "false/false");
        // The context is plain lines: a visible target's, its machine's platform and zone
        // when known, with its shell for an agent that may run commands, and the delegation
        // depth of an agent that may start children.
        let block = |lines: &str| format!("<context>\n{lines}\n</context>");
        let remote = |os: &str| {
            format!(
                "workspace:/remote/work\ntarget:box host=box.example via=jump\n{os}\n\
                tz:America/St_Johns -03:30\navailable_depth:2"
            )
        };
        assert!(text.ends_with(&block(&remote("os:windows"))));
        let mut running = capabilities.clone();
        running.insert(Capability::Exec);
        let runs = Agent {
            capabilities: &running,
            ..child
        };
        let text = prompts
            .system(&runs, None, &[])
            .unwrap()
            .text(StateMode::Dynamic);
        assert!(text.ends_with(&block(&remote("os:windows shell=powershell-5.1"))));
        // A machine its host links is reached by no host of its own.
        let daemon = crate::target::tests::daemon("build-1", 7);
        let on_daemon = Agent {
            target: &TargetRef::Named(daemon.name.clone()),
            definition: Some(daemon),
            facts: None,
            ..child
        };
        let text = prompts
            .system(&on_daemon, None, &[])
            .unwrap()
            .text(StateMode::Dynamic);
        let context = "workspace:/remote/work\ntarget:build-1\navailable_depth:2";
        assert!(text.ends_with(&block(context)), "{text}");
        let bare = library
            .system(&bare, None, &[])
            .unwrap()
            .text(StateMode::Dynamic);
        assert!(bare.ends_with(&block("workspace:/workspace")));
    }

    /// A session rooted in a workspace is told how workspaces scope paths; one rooted in
    /// the host's scratch place is told, in that paragraph's place, that its files are
    /// confined to its own directory.
    #[test]
    fn the_paragraph_after_the_role_describes_where_the_session_is_rooted() {
        let capabilities = [Capability::Interactive].into_iter().collect();
        let library = Prompts::default();
        for (rooting, fragment) in [
            (Rooting::Workspace, "skyhook/workspace.md"),
            (Rooting::Scratch, "skyhook/scratch.md"),
        ] {
            let agent = Agent {
                rooting,
                ..root(&capabilities)
            };
            let text = library
                .system(&agent, None, &[])
                .unwrap()
                .text(StateMode::Dynamic);
            let role = library.render("skyhook/root.md", &agent).unwrap();
            let rooted = after_role(&text, &role).unwrap_or_else(|| panic!("{text}"));
            let given = library.render(fragment, &agent).unwrap();
            assert!(rooted.starts_with(&format!("{given}\n\n")), "{text}");
        }
    }

    #[test]
    fn host_includes_can_read_the_job_view_type_directly_or_through_the_context() {
        for body in [
            "{{ job_view }}",
            "{% component show(@job_view) %}{{ job_view }}{% endcomponent show %}{{<show />}}",
            "{% set data = __tera_context %}{{ data['job_' ~ 'view'] }}",
        ] {
            let sources = [
                (
                    "host/persona.md",
                    Source::Template("{% include \"host/view.md\" %}"),
                ),
                ("host/view.md", Source::Template(body)),
            ];
            let templates = Templates::with(sources, &[], &[]).unwrap();
            let prompts = Prompts::host(&templates, "host/persona.md".parse().unwrap());
            let text = prompts
                .system(&root(&CapabilitySet::default()), None, &[])
                .unwrap()
                .text(StateMode::Dynamic);
            assert!(
                text.contains(crate::tool::catalog::job_view_type()),
                "{body}"
            );
        }
    }

    /// A template may read only the names its context defines, in any branch, those its
    /// includes read among them, and is named for one it reads itself: a host's reads an
    /// agent's context, with a key for each capability its host declares and each mode its
    /// templates name, and only the system prompt reads the parts placed around an agent's
    /// context. Two names read alike are refused. Verbatim text is never parsed.
    #[test]
    fn templates_read_only_their_context_and_verbatim_text_is_never_parsed() {
        let declared = [HostCapabilityDeclaration {
            name: "host.look".parse().unwrap(),
            title: "Look".into(),
        }];
        let modes = ["sweep-part".parse().unwrap()];
        let host = |template: &'static str, modes: &[ModeName]| {
            let including = Source::Template("{{ role }}{% include \"host/b.md\" %}");
            let sources = [
                ("host/a.md", including),
                ("host/b.md", Source::Template(template)),
            ];
            let templates = Templates::with(sources, &declared, modes);
            templates.err().map(|error| error.to_string())
        };
        let keyed = "{% if capability_host_look or mode_sweep_part %}{% endif %}";
        assert_eq!(host(keyed, &modes), None);
        assert!(host("{{ persona }}", &modes).is_some());
        let undefined = |name| {
            Some(format!(
                "prompt template: template `host/b.md` reads undefined `{name}`"
            ))
        };
        let unknown = "{% if capability_agents %}{{ capability_host_lok }}{% endif %}";
        assert_eq!(host(unknown, &modes), undefined("capability_host_lok"));
        let unknown = "{% if capability_agents %}{% elif mode_sweep_prat %}{% endif %}";
        assert_eq!(host(unknown, &modes), undefined("mode_sweep_prat"));
        let clashing = ["sweep-part".parse().unwrap(), "sweep_part".parse().unwrap()];
        let clash =
            "prompt template: `sweep-part` and `sweep_part` are both read as `mode_sweep_part`";
        assert_eq!(host("", &clashing).as_deref(), Some(clash));

        let script = Source::Verbatim("{{ missing }} {% if %} {% endraw %}\n");
        let shown = Source::Template("```js\n{% include \"host/script.js\" %}\n```\n");
        let sources = [("host/script.js", script), ("host/t.md", shown)];
        let templates = Templates::with(sources, &[], &[]).unwrap();
        let prompts = Prompts::host(&templates, "host/t.md".parse().unwrap());
        let rendered = prompts.render("host/t.md", &root(&CapabilitySet::default()));
        assert_eq!(
            rendered.unwrap(),
            "```js\n{{ missing }} {% if %} {% endraw %}\n```"
        );
    }
}
