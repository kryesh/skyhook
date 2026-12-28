//! Skyhook is a provider-neutral coding-agent harness whose registered tools are
//! available both as model tool calls and inside a sandboxed JavaScript runtime.

// Whether the display connection's server loop is `Send` is proven through every type a
// viewer of an open session holds, which nest deeper than the default limit.
#![recursion_limit = "256"]

// The Selected derive names this crate by its path, within it too.
extern crate self as skyhook;

pub mod agent;
pub mod attachment;
pub mod config;
pub mod db;
pub mod display;
pub mod interaction;
pub mod job;
pub mod launch;
pub mod mcp;
pub mod product;
pub mod prompts;
pub mod provider;
pub mod remote;
pub mod session;
pub mod target;
pub mod tool;

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use tokio_util::sync::CancellationToken;

    use crate::{
        job::{JobLease, JobManager, stage, tests::JobWorker},
        session::SessionStore,
        tool::{
            ToolContext, ToolRegistryBuilder,
            authorization::AuthorizationSubject,
            catalog::{Admitted, Invocation},
            executor::ToolExecutor,
            policy::{AllowAll, Approval, Policy, PolicyDecision},
        },
    };
    use skyhook_base::job::JobId;
    use skyhook_display::identity::AgentId;
    use skyhook_display::provider::protocol::{
        AssistantItem, Entry, Message, ModelRequest, State, StateLifetime,
    };
    use skyhook_display::tool::policy::ResourceId;
    use skyhook_display::{
        provider::model::ModelProfile,
        tool::policy::{AuthorizationRequest, PermissionUse},
    };
    use skyhook_tools::{error::AdmissionError, target::ExecutionLocation};

    /// The id of a session no test has created.
    pub(crate) fn new_id() -> skyhook_display::identity::SessionId {
        skyhook_display::identity::SessionId::generate().unwrap()
    }

    /// A test's own path as the session host spells it.
    pub(crate) fn text(path: impl AsRef<std::path::Path>) -> skyhook_base::path::TargetPath {
        path.as_ref().to_str().unwrap().into()
    }

    /// Whether the tests run as root, whom no file's or directory's mode stops.
    pub(crate) fn as_root() -> bool {
        // SAFETY: geteuid has no preconditions and cannot fail.
        unsafe { libc::geteuid() == 0 }
    }

    /// `tree` in a directory, holding one whose entry cannot be removed while this
    /// lives, so removing the tree fails partway; none as root, whom its mode does not
    /// stop.
    pub(crate) struct LockedTree(std::path::PathBuf);

    impl LockedTree {
        pub(crate) fn new(directory: &std::path::Path) -> Option<Self> {
            use std::os::unix::fs::PermissionsExt;
            if as_root() {
                return None;
            }
            let locked = directory.join("tree/locked");
            std::fs::create_dir_all(&locked).unwrap();
            std::fs::write(locked.join("entry"), "entry").unwrap();
            std::fs::set_permissions(&locked, PermissionsExt::from_mode(0o500)).unwrap();
            Some(Self(locked))
        }
    }

    impl Drop for LockedTree {
        fn drop(&mut self) {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&self.0, PermissionsExt::from_mode(0o700));
        }
    }

    /// Await `future`, failing the test at the caller if it stalls.
    #[track_caller]
    pub(crate) fn bounded<T>(future: impl Future<Output = T>) -> impl Future<Output = T> {
        let caller = std::panic::Location::caller();
        async move {
            tokio::time::timeout(std::time::Duration::from_secs(20), future)
                .await
                .unwrap_or_else(|_| panic!("test synchronization timed out at {caller}"))
        }
    }

    /// Wait until the clock is strictly past `millis`, so a record dated now
    /// would show as later.
    pub(crate) async fn past(millis: i64) {
        bounded(async {
            while chrono::Utc::now().timestamp_millis() <= millis {
                tokio::task::yield_now().await;
            }
        })
        .await;
    }

    /// Drive `operation` until `reached` completes, then fire every timer due
    /// within `limit` at once, so the deadline under test expires only after the
    /// state it guards is reached, never racing real work. No other guard may be
    /// pending meanwhile; the rest of `operation` is bounded. Current-thread only.
    pub(crate) async fn expire<T, R>(
        operation: impl Future<Output = T>,
        reached: impl Future<Output = R>,
        limit: std::time::Duration,
    ) -> (T, R) {
        let mut operation = std::pin::pin!(operation);
        let reached = tokio::select! {
            _ = &mut operation => panic!("finished before its deadline expired"),
            reached = reached => reached,
        };
        elapse(limit).await;
        (bounded(operation).await, reached)
    }

    /// Fire every timer due within `limit` at once. Current-thread only.
    pub(crate) async fn elapse(limit: std::time::Duration) {
        tokio::time::pause();
        // Timers fire on whole milliseconds: a deadline `limit` after a moment
        // inside the current one rounds up past `limit`.
        tokio::time::advance(limit + std::time::Duration::from_millis(1)).await;
        tokio::time::resume();
    }

    /// `value` decoded as configuration is.
    pub(crate) fn decode<T: skyhook_base::decode::Decode>(
        value: serde_json::Value,
    ) -> Result<T, skyhook_config::yaml::YamlError> {
        skyhook_config::yaml::parse(&value.to_string())
    }

    pub(crate) fn limit(tokens: u64) -> std::num::NonZeroU64 {
        std::num::NonZeroU64::new(tokens).unwrap()
    }

    /// A profile with a 128k-token context and a 4k-token output limit.
    pub(crate) fn profile(model: &str, supports_images: bool) -> ModelProfile {
        ModelProfile::new(
            model.parse().unwrap(),
            None,
            limit(128_000),
            limit(4096),
            supports_images,
        )
    }

    /// A job of `tool` at the session root, with no arguments.
    pub(crate) fn job_spec(tool: impl Into<String>) -> skyhook_display::job::JobSpec {
        skyhook_display::job::JobSpec {
            origin: None,
            output_schema: None,
            parent: None,
            tool: tool.into(),
            role: skyhook_display::job::JobRole::Tool,
            name: None,
            arguments: serde_json::Value::Object(serde_json::Map::new()),
            accepts_input: false,
            background: false,
            location: ExecutionLocation::root(".".into()),
        }
    }

    /// A context with no system prompt, tools or response schema.
    pub(crate) fn model_context(
        purpose: skyhook_display::session::ModelPurpose,
        profile: skyhook_display::session::ProfileSnapshot,
    ) -> skyhook_display::session::ModelContext {
        skyhook_display::session::ModelContext {
            purpose,
            profile,
            system: Vec::new(),
            tools: Vec::new(),
            response_schema: None,
        }
    }

    /// An empty request for `model`: no history, tools or schema.
    pub(crate) fn model_request(model: &str) -> ModelRequest {
        ModelRequest {
            model: model.parse().unwrap(),
            system: Vec::new(),
            context: Vec::new(),
            history_lifetime: Default::default(),
            tools: Vec::new(),
            response_schema: None,
            reasoning: None,
            max_output_tokens: std::num::NonZeroU64::new(8192).unwrap(),
            blobs: Default::default(),
        }
    }

    /// The states of `request`, in send order.
    pub(crate) fn states(request: &ModelRequest) -> impl Iterator<Item = &State> {
        request.context.iter().filter_map(|entry| match entry {
            Entry::State(state) => Some(state),
            Entry::Message(_) => None,
        })
    }

    /// A reasoning item's readable blocks, concatenated; other kinds project none.
    pub(crate) fn reasoning_text(item: &AssistantItem) -> Option<String> {
        match item {
            AssistantItem::Reasoning { blocks, .. } => {
                Some(blocks.iter().map(|block| block.text.as_str()).collect())
            }
            AssistantItem::Text { .. } | AssistantItem::ToolCall { .. } => None,
        }
    }

    /// A question titled `header` without options.
    pub(crate) fn question(header: &str) -> skyhook_display::agent::Question {
        skyhook_display::agent::Question {
            header: header.parse().unwrap(),
            prompt: "Question?".parse().unwrap(),
            options: Vec::new(),
            multiple: false,
        }
    }

    /// A context of `messages` alone.
    pub(crate) fn entries(messages: impl IntoIterator<Item = Message>) -> Vec<Entry> {
        messages.into_iter().map(Entry::from).collect()
    }

    /// A state entry.
    pub(crate) fn state(text: &str, lifetime: StateLifetime) -> Entry {
        Entry::State(State {
            text: text.into(),
            lifetime,
        })
    }

    /// The body the first section in `text` tagged `tag` holds.
    pub(crate) fn tag_body<'a>(
        tag: &skyhook_display::session::Tag,
        text: &'a str,
    ) -> Option<&'a str> {
        let (_, rest) = text.split_once(&format!("{}\n", tag.open()))?;
        Some(rest.split_once(&format!("\n{}", tag.close()))?.0)
    }

    /// A test's own path, split as this host, the session's, splits it.
    pub(crate) fn path_resource(
        target: &skyhook_config::target::TargetRef,
        path: impl AsRef<std::path::Path>,
    ) -> ResourceId {
        let components = (path.as_ref().components())
            .map(|component| component.as_os_str().to_str().unwrap().to_owned())
            .collect();
        ResourceId::Path {
            target: target.clone(),
            components,
        }
    }

    /// A loopback port that refuses connections: bound, never listening. It stays
    /// reserved while this lives, since a released port can be taken by a
    /// concurrent test's server, which would then receive this test's requests.
    /// On Unix a same-user process can still listen on it with `SO_REUSEPORT`.
    pub(crate) struct RefusedPort(tokio::net::TcpSocket);

    impl RefusedPort {
        pub(crate) fn new() -> Self {
            let socket = tokio::net::TcpSocket::new_v4().unwrap();
            socket.set_reuseport(true).unwrap();
            socket.bind(([127, 0, 0, 1], 0).into()).unwrap();
            Self(socket)
        }

        pub(crate) fn address(&self) -> std::net::SocketAddr {
            self.0.local_addr().unwrap()
        }
    }

    /// A 1x1 PNG followed by `tail`, which decoding ignores: distinct tails make
    /// distinct blobs.
    pub(crate) fn png_bytes(tail: &[u8]) -> Vec<u8> {
        let mut bytes = std::io::Cursor::new(Vec::new());
        image::RgbImage::new(1, 1)
            .write_to(&mut bytes, image::ImageFormat::Png)
            .unwrap();
        [bytes.into_inner(), tail.to_vec()].concat()
    }

    /// Deterministic bytes that do not compress.
    pub(crate) fn noise_bytes() -> impl Iterator<Item = u8> {
        let mut seed = 0x2545_f491_u32;
        std::iter::repeat_with(move || {
            seed ^= seed << 13;
            seed ^= seed >> 17;
            seed ^= seed << 5;
            seed.to_le_bytes()
        })
        .flatten()
    }

    /// Deterministic noise encoded as `format`, so encoded sizes grow with the image.
    pub(crate) fn noise(format: image::ImageFormat, width: u32, height: u32) -> Vec<u8> {
        let pixels = noise_bytes().take(width as usize * height as usize * 4);
        let pixels = image::RgbaImage::from_vec(width, height, pixels.collect()).unwrap();
        let pixels = match format {
            image::ImageFormat::Jpeg => image::DynamicImage::from(pixels).into_rgb8().into(),
            _ => image::DynamicImage::from(pixels),
        };
        let mut bytes = std::io::Cursor::new(Vec::new());
        pixels.write_to(&mut bytes, format).unwrap();
        bytes.into_inner()
    }

    /// [`png_bytes`] as an image.
    pub(crate) async fn png(tail: &[u8]) -> skyhook_media::Image {
        skyhook_media::Image::decode(png_bytes(tail)).await.unwrap()
    }

    /// A GIF of a red frame, then a blue one.
    pub(crate) fn animated_gif() -> Vec<u8> {
        let mut animation = Vec::new();
        let frame = |color| image::Frame::new(image::RgbaImage::from_pixel(4, 2, color));
        image::codecs::gif::GifEncoder::new(&mut animation)
            .encode_frames([
                frame(image::Rgba([255, 0, 0, 255])),
                frame(image::Rgba([0, 0, 255, 255])),
            ])
            .unwrap();
        animation
    }

    /// More image attachments than one submission may carry.
    pub(crate) async fn over_limit_images() -> Vec<skyhook_media::Attachment> {
        let image = skyhook_media::Attachment::Image {
            file: None,
            image: png(b"").await,
        };
        vec![image; crate::agent::ImageBudget::MAX_IMAGES + 1]
    }

    /// Records every authorization request and decides from it, asking for those it
    /// asks about, and settling the rest itself.
    pub(crate) struct RecordingPolicy {
        pub requests: Mutex<Vec<AuthorizationRequest>>,
        pub decide: Box<dyn Fn(&AuthorizationRequest) -> PolicyDecision + Send + Sync>,
        asks: Box<dyn Fn(&PermissionUse) -> bool + Send + Sync>,
    }

    impl RecordingPolicy {
        /// Allowing everything, unasked.
        pub fn allowing() -> Arc<Self> {
            Self::deciding(|_| PolicyDecision::allow())
        }

        /// Allowing everything, asking for requests holding a permission `asks` names.
        pub fn asking(asks: impl Fn(&PermissionUse) -> bool + Send + Sync + 'static) -> Arc<Self> {
            Arc::new(Self {
                requests: Mutex::new(Vec::new()),
                decide: Box::new(|_| PolicyDecision::allow()),
                asks: Box::new(asks),
            })
        }

        pub fn deciding(
            decide: impl Fn(&AuthorizationRequest) -> PolicyDecision + Send + Sync + 'static,
        ) -> Arc<Self> {
            Arc::new(Self {
                requests: Mutex::new(Vec::new()),
                decide: Box::new(decide),
                asks: Box::new(|_| false),
            })
        }
    }

    impl Policy for RecordingPolicy {
        fn authorize(&self, request: AuthorizationRequest) -> Approval<'_> {
            let decision = (self.decide)(&request);
            let asks = request.permissions.iter().any(&self.asks);
            self.requests.lock().unwrap().push(request);
            match asks {
                true => Approval::Ask(Box::pin(std::future::ready(decision))),
                false => Approval::Decided(decision),
            }
        }
    }

    /// Asks for each request in turn, allowing what it proposes once answered.
    /// Dropping a request's decision withdraws it, closing its reply.
    pub(crate) struct PromptingPolicy(pub tokio::sync::mpsc::UnboundedSender<Prompt>);

    pub(crate) type Prompt = (AuthorizationRequest, tokio::sync::oneshot::Sender<()>);

    impl Policy for PromptingPolicy {
        fn authorize(&self, request: AuthorizationRequest) -> Approval<'_> {
            let grants = request.proposed_grants().collect();
            Approval::Ask(Box::pin(async move {
                let (reply, replied) = tokio::sync::oneshot::channel();
                self.0.send((request, reply)).unwrap();
                match replied.await {
                    Ok(()) => PolicyDecision::Allow { grants },
                    Err(_) => PolicyDecision::Deny {
                        reason: "unanswered".into(),
                    },
                }
            }))
        }
    }

    pub(crate) struct TestRuntime {
        pub root: tempfile::TempDir,
        pub store: SessionStore,
        pub agent: AgentId,
        pub jobs: JobManager,
    }

    impl TestRuntime {
        /// Journals under `root/sessions`.
        pub async fn new() -> Self {
            let root = tempfile::tempdir().unwrap();
            let sessions = root.path().join("sessions");
            let store = SessionStore::create(
                &sessions,
                new_id(),
                "test".parse().unwrap(),
                crate::session::Schema::JOURNAL,
            )
            .await
            .unwrap();
            let spill = crate::job::output::Spill {
                root: Some(root.path().join("spills")),
                ..Default::default()
            };
            Self {
                agent: crate::session::tests::started(&store, root.path()).await,
                jobs: JobManager::spilling(store.clone(), spill),
                store,
                root,
            }
        }

        /// This runtime keeping saved fields past `bytes` in files.
        pub fn spilling_past(mut self, bytes: u64) -> Self {
            let spill = crate::job::output::Spill {
                bytes,
                ..self.jobs.spill().clone()
            };
            self.jobs = JobManager::spilling(self.store.clone(), spill);
            self
        }

        pub fn executor(&self, builder: ToolRegistryBuilder) -> ToolExecutor {
            self.executor_with_policy(builder, Arc::new(AllowAll))
        }

        /// An executor over this session's targets, approving with `policy`.
        pub fn executor_with_policy(
            &self,
            builder: ToolRegistryBuilder,
            policy: Arc<dyn Policy>,
        ) -> ToolExecutor {
            let router = crate::target::TargetRouter::over(&self.jobs, self.root.path(), policy);
            self.routed_executor(builder, router)
        }

        /// An executor reaching its root and targets through `router`, approving with
        /// its policy.
        pub(crate) fn routed_executor(
            &self,
            builder: ToolRegistryBuilder,
            router: crate::target::TargetRouter,
        ) -> ToolExecutor {
            ToolExecutor::here(builder.build(), self.jobs.clone(), router)
        }

        pub fn subject(&self, job: JobId, cancellation: CancellationToken) -> AuthorizationSubject {
            AuthorizationSubject {
                agent: self.agent.clone(),
                job,
                parent: None,
                capabilities: Default::default(),
                cancellation,
            }
        }

        /// A root-located context for a running job, and the worker that
        /// keeps it alive.
        pub fn tool_context(&self, lease: JobLease<stage::Running>) -> (ToolContext, JobWorker) {
            let location = ExecutionLocation::root(text(self.root.path()));
            let subject = self.subject(lease.id(), lease.cancellation_token());
            let (input, worker) = lease.split();
            let context = ToolContext::new(
                subject,
                location.clone(),
                location,
                input,
                self.jobs.clone(),
            );
            (context, worker)
        }
    }

    /// The PNG at `image.png` in an image runtime's workspace.
    pub(crate) fn image_png() -> Vec<u8> {
        png_bytes(b"attachment test")
    }

    /// The admission of a host tool whose `handler` produces its output.
    pub(crate) fn producing<I: Send + 'static, Fut>(
        handler: impl Fn(ToolContext, I) -> Fut + Send + Sync + 'static,
    ) -> impl Fn(I) -> Result<Admitted, AdmissionError> + Send + Sync + 'static
    where
        Fut: Future<Output = Result<crate::tool::ToolOutput, crate::tool::ToolError>>
            + Send
            + 'static,
    {
        let handler = Arc::new(handler);
        move |input| {
            let handler = handler.clone();
            Ok(Admitted::host(Invocation::new(move |context| {
                handler(context, input)
            })))
        }
    }

    /// The admission of a host tool whose `handler` returns its result, serialized.
    pub(crate) fn serving<I: Send + 'static, O: serde::Serialize, Fut>(
        handler: impl Fn(ToolContext, I) -> Fut + Send + Sync + 'static,
    ) -> impl Fn(I) -> Result<Admitted, AdmissionError> + Send + Sync + 'static
    where
        Fut: Future<Output = Result<O, crate::tool::ToolError>> + Send + 'static,
    {
        producing(move |context, input| {
            let served = handler(context, input);
            async move { crate::tool::catalog::serialized(served.await?) }
        })
    }

    /// The admission of a host tool whose job `handler` completes without a result.
    pub(crate) fn completing<I: Send + 'static, Fut>(
        handler: impl Fn(ToolContext, I) -> Fut + Send + Sync + 'static,
    ) -> impl Fn(I) -> Result<Admitted, AdmissionError> + Send + Sync + 'static
    where
        Fut: Future<Output = Result<(), crate::tool::ToolError>> + Send + 'static,
    {
        let handler = Arc::new(handler);
        move |input| {
            let handler = handler.clone();
            Ok(Admitted::host(Invocation::unit(move |context| {
                handler(context, input)
            })))
        }
    }

    /// An executor offering the filesystem, job-control and script tools, and
    /// the slot through which its script tool reaches it.
    pub(crate) fn tool_executor(
        jobs: JobManager,
        root: &std::path::Path,
    ) -> (ToolExecutor, Arc<std::sync::OnceLock<ToolExecutor>>) {
        let mut builder = ToolRegistryBuilder::default();
        crate::tool::target_tools::filesystem(&mut builder).unwrap();
        let router = crate::target::TargetRouter::over(&jobs, root, Arc::new(AllowAll));
        let facts = router.root().known_facts().unwrap();
        script_executor(jobs, builder, router, facts)
    }

    pub(crate) fn script_executor(
        jobs: JobManager,
        mut builder: ToolRegistryBuilder,
        router: crate::target::TargetRouter,
        facts: skyhook_worker::target::Facts,
    ) -> (ToolExecutor, Arc<std::sync::OnceLock<ToolExecutor>>) {
        crate::tool::builtins::jobs::register(&mut builder, jobs.clone()).unwrap();
        let slot = Arc::new(std::sync::OnceLock::new());
        crate::tool::builtins::install_script_tool(&mut builder, Arc::downgrade(&slot)).unwrap();
        let executor = ToolExecutor::new(builder.build(), jobs, router, facts);
        assert!(slot.set(executor.clone()).is_ok());
        (executor, slot)
    }

    /// A runtime whose workspace holds [`image_png`], with its [`tool_executor`].
    pub(crate) async fn image_runtime() -> (
        TestRuntime,
        ToolExecutor,
        Arc<std::sync::OnceLock<ToolExecutor>>,
    ) {
        let runtime = TestRuntime::new().await;
        tokio::fs::write(runtime.root.path().join("image.png"), image_png())
            .await
            .unwrap();
        let (executor, slot) = tool_executor(runtime.jobs.clone(), runtime.root.path());
        (runtime, executor, slot)
    }

    /// Run `source` as a model's script call.
    pub(crate) async fn script(
        executor: &ToolExecutor,
        agent: &AgentId,
        source: String,
        bg: bool,
    ) -> crate::tool::executor::ExecutionResult {
        let arguments = serde_json::json!({"source":source, "bg":bg});
        executor
            .run_model(agent, skyhook_display::tool::names::SCRIPT, arguments)
            .await
            .unwrap()
    }

    /// `images` is one PNG whose bytes a model request loads as [`image_png`].
    pub(crate) async fn assert_loaded(store: &SessionStore, images: Vec<skyhook_media::ImageRef>) {
        use crate::provider::codec::common::tests::tool_result;
        use skyhook_display::provider::protocol::ModelRequest;
        assert_eq!(images.len(), 1);
        assert_eq!(images[0].format, skyhook_media::ImageFormat::Png);
        let blob = images[0].blob;
        let result = tool_result("output", "jobs", serde_json::json!({}), images, false);
        let mut request = ModelRequest {
            context: crate::tests::entries(vec![result]),
            ..crate::tests::model_request("image-test")
        };
        store
            .load_blobs(&mut request, &mut Default::default())
            .await
            .unwrap();
        assert_eq!(request.blobs.get(&blob).unwrap(), image_png());
    }

    /// Every value of `wanted` in a raw request head, in wire order.
    pub(crate) fn header_values(head: &str, wanted: &str) -> Vec<String> {
        head.lines()
            .filter_map(|line| line.split_once(':'))
            .filter(|(header, _)| header.eq_ignore_ascii_case(wanted))
            .map(|(_, value)| value.trim().to_owned())
            .collect()
    }

    pub(crate) fn reply(status: &str, headers: &str, body: &str) -> String {
        format!(
            "HTTP/1.1 {status}\r\nConnection: close\r\nContent-Length: {}\r\n{headers}\r\n{body}",
            body.len()
        )
    }
    pub(crate) async fn read_request(socket: &mut (impl tokio::io::AsyncRead + Unpin)) -> String {
        use tokio::io::AsyncReadExt;
        let mut bytes = Vec::new();
        loop {
            let mut buffer = [0u8; 4096];
            let n = socket.read(&mut buffer).await.unwrap();
            if n == 0 {
                break;
            }
            bytes.extend_from_slice(&buffer[..n]);
            if let Some(end) = bytes.array_windows().position(|w| w == b"\r\n\r\n") {
                let headers = String::from_utf8_lossy(&bytes[..end]);
                let length = headers
                    .lines()
                    .find_map(|line| {
                        line.to_ascii_lowercase()
                            .strip_prefix("content-length: ")
                            .and_then(|s| s.parse::<usize>().ok())
                    })
                    .unwrap_or(0);
                if bytes.len() >= end + 4 + length {
                    break;
                }
            }
        }
        String::from_utf8(bytes).unwrap()
    }

    /// One scripted connection. Connections beyond the script never answer.
    pub(crate) struct Plan {
        wire: Option<Vec<u8>>,
        /// Hold the connection open after writing instead of closing it.
        stall_body: bool,
    }

    impl Plan {
        pub(crate) fn reply(wire: impl Into<Vec<u8>>) -> Self {
            Self {
                wire: Some(wire.into()),
                stall_body: false,
            }
        }

        pub(crate) fn stalled_headers() -> Self {
            Self {
                wire: None,
                stall_body: true,
            }
        }
    }

    /// Scripted HTTP fixture.
    pub(crate) struct Server {
        pub(crate) url: String,
        address: std::net::SocketAddr,
        requests: tokio::sync::mpsc::UnboundedReceiver<String>,
        task: tokio::task::JoinHandle<()>,
    }

    impl Server {
        pub(crate) async fn start(plans: Vec<Plan>) -> Self {
            use tokio::io::AsyncWriteExt;
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let address = listener.local_addr().unwrap();
            let url = format!("http://{address}/responses");
            let (tx, requests) = tokio::sync::mpsc::unbounded_channel();
            let task = tokio::spawn(async move {
                let plans = std::sync::Arc::new(std::sync::Mutex::new(plans.into_iter()));
                let mut connections = tokio::task::JoinSet::new();
                loop {
                    let (mut socket, _) = listener.accept().await.unwrap();
                    let (tx, plans) = (tx.clone(), plans.clone());
                    connections.spawn(async move {
                        let request = read_request(&mut socket).await;
                        // A connection without a request (the probe below) uses no plan.
                        let plan = (!request.is_empty()).then(|| plans.lock().unwrap().next());
                        let plan = plan.flatten().unwrap_or_else(Plan::stalled_headers);
                        tx.send(request).unwrap();
                        if let Some(wire) = plan.wire {
                            // Timed-out attempts may close the connection before writing.
                            let _ = socket.write_all(&wire).await;
                        }
                        if plan.stall_body {
                            std::future::pending::<()>().await;
                        }
                    });
                }
            });
            Self {
                url,
                address,
                requests,
                task,
            }
        }

        /// The server's root URL, without the endpoint path.
        pub(crate) fn root(&self) -> String {
            format!("http://{}", self.address)
        }

        pub(crate) async fn request(&mut self) -> String {
            crate::tests::bounded(self.requests.recv()).await.unwrap()
        }

        /// Requests not yet taken, once the client's calls have returned. An empty
        /// probe connection flushes the accept queue.
        pub(crate) async fn finish(mut self) -> Vec<String> {
            drop(tokio::net::TcpStream::connect(self.address).await.unwrap());
            let mut requests = Vec::new();
            loop {
                match self.request().await {
                    probe if probe.is_empty() => break,
                    request => requests.push(request),
                }
            }
            requests
        }
    }

    impl Drop for Server {
        fn drop(&mut self) {
            // Aborting the accept task drops its JoinSet and all held sockets.
            self.task.abort();
        }
    }
}
