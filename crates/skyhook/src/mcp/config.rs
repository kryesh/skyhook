use crate::provider::http::credentials::ConfiguredHeaders;
use serde::{Serialize, Serializer};
use skyhook_base::{
    bounded::TimeoutSecs,
    decode::{
        Context, Decode, Diagnostics, Field, Fields, Map, Node, Reach, Record, Segment, Shape,
    },
    path::TargetPath,
    string_newtype,
};
use skyhook_config::mcp::FileMcp;
use skyhook_display::CatalogMcp;
use skyhook_display::mcp::McpDefault;
use skyhook_display::tool::policy::{Capability, CapabilitySet, HostCapabilityDeclaration};
use std::{
    collections::{BTreeMap, BTreeSet},
    time::Duration,
};

/// A configured server, admitted as written: without startup or secret lookup.
/// It serializes in the flat shape and URL spelling it was written in.
#[derive(Clone, Debug, Decode)]
pub struct McpServerConfig {
    #[decode(flatten)]
    connection: Placed,
    #[decode(flatten)]
    settings: Settings,
    /// Whether a new session gets the server unless its opening leaves it out. Only a
    /// host's own layers turn a server off: a configuration file has no such key.
    #[decode(skip)]
    pub default: McpDefault,
}

const MCP: &str = "mcp";
/// How [`McpConnection::StreamableHttp`] is written.
const HTTP: &str = "streamable_http";

/// What every transport takes.
#[derive(Clone, Debug, Serialize, Decode)]
struct Settings {
    #[serde(default)]
    #[decode(label = "Required capabilities")]
    capabilities: Vec<Capability>,
    #[serde(default = "default_startup_timeout_secs")]
    #[decode(label = "Wait for it to start, s", group = "Time-outs")]
    startup_timeout_secs: TimeoutSecs,
    #[serde(default = "default_call_timeout_secs")]
    #[decode(label = "Wait for each call, s", group = "Time-outs")]
    call_timeout_secs: TimeoutSecs,
}

const fn default_startup_timeout_secs() -> TimeoutSecs {
    TimeoutSecs::new::<30>()
}
const fn default_call_timeout_secs() -> TimeoutSecs {
    TimeoutSecs::new::<120>()
}

/// Where a server is called from, and how it is reached there. Only the host that
/// configures a server places it in its own process ([`McpServerConfig::central`]): what
/// a document writes is its root's.
#[derive(Clone, Debug)]
pub(super) enum Placed {
    /// From the session's root: its command runs there, and its endpoint is reached on
    /// the root's network with the header values the root reads.
    Rooted(McpConnection),
    /// From the host's own process, over HTTP alone: on that process's network, with the
    /// header values it reads, and with no command to start.
    Central(Endpoint),
}

/// Written as its root's server.
impl Fields for Placed {
    fn keys(map: &Map, keys: &mut Vec<&'static str>) {
        McpConnection::keys(map, keys);
    }

    fn describe_fields(reach: Reach, record: &mut Record) {
        McpConnection::describe_fields(reach, record);
    }

    fn decode_fields(
        node: &Node,
        map: &Map,
        cx: &mut Context,
        missing: &mut Vec<&'static str>,
    ) -> Option<Self> {
        McpConnection::decode_fields(node, map, cx, missing).map(Self::Rooted)
    }
}

/// As a server reached over HTTP is written, wherever it is called from.
impl Serialize for Placed {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        #[derive(Serialize)]
        #[serde(tag = "transport", rename_all = "snake_case")]
        enum Central<'a> {
            StreamableHttp {
                #[serde(flatten)]
                endpoint: &'a Endpoint,
            },
        }
        match self {
            Self::Rooted(connection) => connection.serialize(serializer),
            Self::Central(endpoint) => Central::StreamableHttp { endpoint }.serialize(serializer),
        }
    }
}

/// How a server is reached, tagged by `transport`.
#[derive(Clone, Debug, Serialize, Decode)]
#[serde(tag = "transport", rename_all = "snake_case")]
#[decode(label = "Reached by")]
pub(super) enum McpConnection {
    #[decode(label = "Running a command", short = "Command")]
    Stdio(CommandSpec),
    #[decode(label = "An HTTP address", short = "HTTP")]
    StreamableHttp {
        #[serde(flatten)]
        endpoint: Endpoint,
        /// Run only while the endpoint is unreachable.
        #[serde(flatten)]
        #[decode(group = "Start if no answer")]
        start_if_unreachable: Option<CommandSpec>,
    },
}

#[derive(Clone, Debug, Serialize, Decode)]
pub(super) struct Endpoint {
    #[decode(label = "Address")]
    pub(super) url: Url,
    /// Header names mapped to their values, read only when the server is contacted.
    #[serde(default)]
    #[decode(label = "Headers", key_label = "Header")]
    pub(super) headers: ConfiguredHeaders,
}

string_newtype! {
    /// An MCP endpoint, kept as written.
    pub struct Url(&'static str) = |url| {
        let absolute = reqwest::Url::parse(url)
            .is_ok_and(|url| matches!(url.scheme(), "http" | "https") && url.host_str().is_some());
        absolute.then_some(()).ok_or("MCP HTTP url must be an absolute http or https URL")
    };
}

/// Strings are used exactly as written; only executable shape is checked. A relative
/// `cwd` resolves against the directory of the file that writes it, and one no file
/// writes against the session's workspace on its root, where a command without one
/// runs.
#[derive(Clone, Debug, Serialize, Decode)]
#[decode(check = "CommandSpec::resolved")]
pub(super) struct CommandSpec {
    #[decode(label = "Command")]
    pub(super) start_command: Argv,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[decode(label = "Working directory")]
    pub(super) cwd: Option<TargetPath>,
    #[serde(default)]
    #[decode(label = "Environment", key_label = "Variable")]
    pub(super) env: BTreeMap<String, EnvValue>,
}

/// A value of the environment a server's command is started with: written as itself,
/// naming no source, and read back as no more than that it is set, as any secret is.
#[derive(Clone, Debug, Serialize)]
#[serde(transparent)]
pub(super) struct EnvValue(String);

impl EnvValue {
    pub(super) fn as_str(&self) -> &str {
        &self.0
    }
}

impl Decode for EnvValue {
    fn decode(node: &Node, cx: &mut Context) -> Option<Self> {
        String::decode(node, cx).map(Self)
    }

    fn describe(_: Reach) -> Shape {
        Shape::Secret(skyhook_base::decode::Sources::None)
    }
}

impl CommandSpec {
    fn resolved(&mut self, node: &Node, cx: &mut Context) {
        let (Some(cwd), Some(base)) = (&mut self.cwd, node.at.directory()) else {
            return;
        };
        if cwd.native().is_relative() {
            match base.join(cwd.native()).to_str() {
                Some(joined) => *cwd = joined.into(),
                None => cx.error_within(
                    node,
                    vec![Segment::Key("cwd".into())],
                    "cwd cannot be represented as UTF-8",
                ),
            }
        }
    }
}

/// A program and its arguments.
#[derive(Clone, Debug, Serialize)]
#[serde(into = "Vec<String>")]
pub(super) struct Argv(Vec<String>);

impl TryFrom<Vec<String>> for Argv {
    type Error = &'static str;

    fn try_from(argv: Vec<String>) -> Result<Self, &'static str> {
        match argv.first() {
            Some(program) if !program.trim().is_empty() => Ok(Self(argv)),
            _ => Err("must contain a nonempty executable"),
        }
    }
}

/// A program, so never an empty list.
impl Decode for Argv {
    fn decode(node: &Node, cx: &mut Context) -> Option<Self> {
        skyhook_base::decode::via::<Vec<String>, Self>(node, cx)
    }

    fn describe(reach: Reach) -> Shape {
        Shape::List {
            item: Box::new(String::describe(reach)),
            empty: false,
        }
    }
}

impl From<Argv> for Vec<String> {
    fn from(argv: Argv) -> Self {
        argv.0
    }
}

impl Argv {
    pub(super) fn program(&self) -> &str {
        &self.0[0]
    }

    pub(super) fn args(&self) -> &[String] {
        &self.0[1..]
    }
}

impl Serialize for McpServerConfig {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut fields = crate::config::object(&self.connection);
        fields.extend(crate::config::object(&self.settings));
        fields.serialize(serializer)
    }
}

impl McpServerConfig {
    /// The servers the configuration file `document` defines, as the root it is given
    /// keeps them: each decoded as that machine's own, a relative `cwd` resolved against
    /// the file's directory, and written out as it decoded. The rest of the file is not
    /// read. Where the host supplies its declarations, refuse unknown capabilities
    /// before discarding the file positions of the settings.
    pub fn file(
        document: &Node,
        declared: Option<&[HostCapabilityDeclaration]>,
    ) -> Result<FileMcp, Diagnostics> {
        let mut cx = Context::default();
        let servers =
            skyhook_config::file::section::<BTreeMap<String, Self>>(document, MCP, &mut cx);
        if let (Some(servers), Some(declared)) = (&servers, declared) {
            for refusal in crate::config::undeclared_capabilities([], servers, declared) {
                refusal.report(document, &mut cx);
            }
        }
        let written = |(name, server): (String, Self)| {
            let server = serde_json::to_value(server).expect("configuration serializes");
            (name, server)
        };
        Ok(cx.finish(servers)?.into_iter().map(written).collect())
    }

    /// Each of a configuration file's `servers` as a person is shown it: its settings as
    /// the file writes them, every secret as where it comes from alone.
    pub fn shown(servers: &FileMcp) -> BTreeMap<String, serde_json::Value> {
        let shape = Self::describe(Reach::Process);
        let shown = servers.iter().map(|(name, written)| {
            let mut written = written.clone();
            shape.conceal_sources(&mut written);
            (name.to_owned(), written)
        });
        shown.collect()
    }

    /// The servers of a session rooted where `file` was given: `host`'s, each the file
    /// defines in place of the one of its name, as a root file's targets stand in for
    /// its host's; and the names of the file's that do not decode, which stand in
    /// unstarted. The file's are decoded as its machine's own, which reads and runs them.
    pub(crate) fn rooted(
        host: &BTreeMap<String, Self>,
        file: FileMcp,
    ) -> (BTreeMap<String, Self>, BTreeSet<String>) {
        let (mut servers, mut undecoded) = (host.clone(), BTreeSet::new());
        for (name, written) in file {
            match skyhook_config::yaml::parse(&written.to_string()) {
                Ok(server) => drop(servers.insert(name, server)),
                Err(_) => {
                    servers.remove(&name);
                    undecoded.insert(name);
                }
            }
        }
        (servers, undecoded)
    }

    /// The server called from the host's own process rather than from each session's
    /// root, as only one reached over HTTP with no command to start can be; none for any
    /// other.
    pub fn central(self) -> Option<Self> {
        let endpoint = match self.connection {
            Placed::Rooted(McpConnection::StreamableHttp {
                endpoint,
                start_if_unreachable: None,
            })
            | Placed::Central(endpoint) => endpoint,
            Placed::Rooted(_) => return None,
        };
        Some(Self {
            connection: Placed::Central(endpoint),
            ..self
        })
    }

    pub fn is_central(&self) -> bool {
        matches!(self.connection, Placed::Central(_))
    }

    /// `server`, a description of a record holding a server's fields, as what may be
    /// written for a [central](Self::central) server: one reached over HTTP, with no
    /// command to start while it is unreachable.
    ///
    /// # Panics
    ///
    /// If `server` holds no server's transports.
    pub fn unstarted(server: &mut Record) {
        let mut command = Record::default();
        <CommandSpec as Fields>::describe_fields(Reach::Process, &mut command);
        let tag = server
            .tag
            .as_mut()
            .expect("a server is tagged by its transport");
        tag.variants.retain(|variant| variant.name == HTTP);
        for variant in &mut tag.variants {
            let started = |field: &Field| command.field(&field.key).is_some();
            variant.record.fields.retain(|field| !started(field));
        }
    }

    pub(super) fn connection(&self) -> &Placed {
        &self.connection
    }
    pub fn capabilities(&self) -> &[Capability] {
        &self.settings.capabilities
    }

    /// What a catalog offers of the server: every capability an agent needs to use it,
    /// and whether a new session gets it.
    pub fn catalogued(&self) -> CatalogMcp {
        let listed = self.capabilities().iter().cloned();
        CatalogMcp {
            requires: listed.chain([Capability::Mcp]).collect(),
            default: self.default,
        }
    }
    /// Whether an agent holding `capabilities` may use this server: MCP itself
    /// and every capability the server lists.
    pub fn permitted_by(&self, capabilities: &CapabilitySet) -> bool {
        capabilities.contains(&Capability::Mcp)
            && (self.settings.capabilities.iter()).all(|cap| capabilities.contains(cap))
    }
    pub fn startup_timeout(&self) -> Duration {
        self.settings.startup_timeout_secs.into()
    }
    pub fn call_timeout(&self) -> Duration {
        self.settings.call_timeout_secs.into()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use skyhook_worker::secret::Credential;

    const STDIO: &str = "transport: 'stdio'\nstart_command: ['server']";
    const STDIO_FLOW: &str = "transport: stdio, start_command: [server]";

    /// Each transport takes its own fields, and a server dumps as written with its
    /// defaults in effect; admission is pure, leaving existence, access and
    /// environment values to startup, and header names are normalized.
    #[test]
    fn transports_take_their_own_fields_and_dump_as_written() {
        for text in [
            "transport: 'stdio'\nstart_command: [' server name ', 'a b', '$UNEXPANDED']\nenv: {}\ncapabilities: []\nstartup_timeout_secs: 30\ncall_timeout_secs: 120",
            "transport: 'streamable_http'\nurl: 'HTTPS://Example.COM:443/a%2Fb?q=x#fragment'\nheaders: {}\ncapabilities: []\nstartup_timeout_secs: 30\ncall_timeout_secs: 120",
            "transport: 'streamable_http'\nurl: 'http://[::1]:1234/mcp'\nheaders: { authorization: { env: 'MISSING_MCP_TEST_TOKEN' }, x-command: { command: 'printf v' } }\nstart_command: ['/nonexistent/mcp-command', '--flag']\ncwd: 'relative/path'\nenv: { KEY: 'value' }\ncapabilities: ['read', 'exec']\nstartup_timeout_secs: 2\ncall_timeout_secs: 9",
        ] {
            let config: McpServerConfig = skyhook_config::yaml::parse(text).unwrap();
            let written = skyhook_config::yaml::from_str(text).unwrap();
            assert_eq!(serde_json::to_value(&config).unwrap(), written);
            // Only a server reached over HTTP with nothing to start is central, and it
            // dumps as written there.
            match config.central() {
                Some(central) => assert_eq!(serde_json::to_value(central).unwrap(), written),
                None => assert!(text.contains("start_command"), "{text}"),
            }
        }
        let config: McpServerConfig = skyhook_config::yaml::parse(
            "transport: streamable_http\nurl: http://h/mcp\nheaders: {Authorization: x}",
        )
        .unwrap();
        let dumped = serde_json::to_value(config).unwrap();
        let literal = serde_json::to_value(Credential::Literal("x".into())).unwrap();
        assert_eq!(
            dumped["headers"],
            serde_json::json!({"authorization": literal})
        );
    }

    /// A file's servers are decoded by themselves, the rest of the file unread, each as
    /// written but for a relative `cwd`, which is resolved against the file's directory;
    /// one that does not decode is refused where the file writes it.
    #[test]
    fn a_files_servers_are_taken_by_themselves_and_refused_where_written() {
        let path = std::path::Path::new("/home/me/config.yaml");
        let file = |text: &str| {
            let document = skyhook_config::yaml::read(text, Some(path.into())).unwrap();
            McpServerConfig::file(&document, None).map_err(|refused| refused.to_string())
        };
        let other = "server: https://skyhook.example\nproviders: {mine: {dialect: nonsense}}\n";
        let servers = file(&format!("{other}mcp:\n  s: {{{STDIO_FLOW}, cwd: work}}\n")).unwrap();
        let [(name, written)] = Vec::from_iter(servers).try_into().unwrap();
        assert_eq!(
            (name.as_str(), &written["cwd"]),
            ("s", &json!("/home/me/work"))
        );
        assert_eq!(
            file("mcp:\n  s: {transport: sse}\n").unwrap_err(),
            "/home/me/config.yaml:2:18: `mcp.s.transport`: unknown variant `sse`, expected one \
             of `stdio`, `streamable_http`"
        );
    }

    /// As the description says: a command is never an empty list.
    #[test]
    fn misplaced_or_missing_fields_are_refused_by_name() {
        let Shape::Record(server) = McpServerConfig::describe(Reach::Process) else {
            panic!("a server is a record");
        };
        let mut stdio = server.tag.unwrap().variants.remove(0).record;
        let command = Shape::List {
            item: Box::new(Shape::Text),
            empty: false,
        };
        assert_eq!(stdio.field_mut("start_command").shape, command);
        let http = "transport: 'streamable_http'\nurl: 'https://example.com/mcp'";
        for (text, expected) in [
            (
                "transport: 'stdio'".to_owned(),
                "`mcp.s`: missing required field `start_command`",
            ),
            (
                "transport: 'stdio'\nstart_command: []".into(),
                "start_command`: must contain a nonempty executable",
            ),
            (
                "transport: 'stdio'\nstart_command: ['   ']".into(),
                "start_command`: must contain a nonempty executable",
            ),
            (
                format!("{STDIO}\nurl: 'https://example.com/mcp'"),
                "url`: unknown field `url`",
            ),
            (
                format!("{STDIO}\nheaders: {{ Authorization: 'TOKEN' }}"),
                "headers`: unknown field `headers`",
            ),
            (
                "transport: 'streamable_http'".into(),
                "`mcp.s`: missing required field `url`",
            ),
            (
                "transport: 'streamable_http'\ncwd: 'work'".into(),
                "`mcp.s`: missing required fields `url`, `start_command`",
            ),
            (
                "transport: 'streamable_http'\nurl: '/mcp'".into(),
                "url`: MCP HTTP url must be an absolute http or https URL",
            ),
            (
                "transport: 'streamable_http'\nurl: 'ftp://example.com/mcp'".into(),
                "url`: MCP HTTP url must be an absolute http or https URL",
            ),
            (
                format!("{http}\nheaders: {{ 'invalid name': 'TOKEN' }}"),
                "`mcp.s.headers.invalid name`: `invalid name` is not a valid header name",
            ),
            (
                format!("{http}\ncwd: 'work'"),
                "`mcp.s`: missing required field `start_command`",
            ),
            (
                format!("{http}\nenv: {{ MODE: 'test' }}"),
                "`mcp.s`: missing required field `start_command`",
            ),
            (
                format!("{http}\nstart_command: []"),
                "start_command`: must contain a nonempty executable",
            ),
            (
                "start_command: ['server']".into(),
                "`mcp.s`: missing required field `transport`",
            ),
            (
                "transport: 'sse'\nstart_command: ['server']".into(),
                "unknown variant `sse`",
            ),
            (
                format!("{STDIO}\ncommand: ['other']"),
                "`mcp.s.command`: unknown field `command`, expected one of `transport`, \
                 `start_command`,",
            ),
            (
                format!("{http}\nheader: {{}}"),
                "`mcp.s.header`: unknown field `header`, expected one of `transport`, `url`, \
                 `headers`, `start_command`,",
            ),
            (
                format!("{STDIO}\ncapabilities: ['Read']"),
                "capabilities[0]`: unknown capability `Read`, expected one of",
            ),
            (
                format!("{STDIO}\nstartup_timeout_secs: 0"),
                "startup_timeout_secs`: must be 1 through 86400",
            ),
            (
                format!("{STDIO}\ncall_timeout_secs: '120'"),
                "call_timeout_secs`: expected a nonnegative integer, found a string",
            ),
        ] {
            let mcp = format!("mcp:\n  s:\n    {}", text.replace('\n', "\n    "));
            let error = crate::config::Config::from_yaml(&mcp)
                .unwrap_err()
                .to_string();
            assert!(error.contains(expected), "{text}: {error}");
        }
    }
}
