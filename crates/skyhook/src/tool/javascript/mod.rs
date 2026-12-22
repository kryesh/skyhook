//! Sandboxed JavaScript orchestration over the shared tool registry.

mod bridge;
mod errors;
mod result;
mod runtime;

pub(crate) use result::ScriptResult;
pub(crate) use runtime::evaluate_captured;
pub(crate) use skyhook_script::MemoryLimits;

/// The fixtures the runtime's modules test with.
#[cfg(test)]
mod tests {
    use schemars::JsonSchema;
    use serde::Deserialize;

    use super::{MemoryLimits, evaluate_captured};
    use crate::tests::TestRuntime;
    use crate::tool::catalog::ToolOptions;
    use crate::tool::{
        ToolContext, ToolError, ToolOutput, ToolRegistryBuilder, executor::ToolExecutor,
    };

    /// Small enough that the memory tests fill little; a script needs far less.
    pub(super) const LIMITS: MemoryLimits = MemoryLimits {
        heap: 32 * 1024 * 1024,
        buffers: 32 * 1024 * 1024,
    };

    #[derive(Deserialize, JsonSchema)]
    #[serde(deny_unknown_fields)]
    pub(super) struct Echo {
        pub(super) value: String,
    }

    /// One running script job. Each evaluation runs in a fresh isolate.
    pub(super) struct TestScope {
        pub(super) executor: ToolExecutor,
        pub(super) context: ToolContext,
        _worker: crate::job::tests::JobWorker,
        _root: tempfile::TempDir,
    }

    impl TestScope {
        pub(super) async fn new(builder: ToolRegistryBuilder) -> Self {
            let runtime = TestRuntime::new().await;
            let spec = crate::tests::job_spec("script");
            let lease = runtime.jobs.test_running(&runtime.agent, spec).await;
            let (context, worker) = runtime.tool_context(lease);
            Self {
                executor: runtime.executor(builder),
                context,
                _worker: worker,
                _root: runtime.root,
            }
        }

        pub(super) async fn plain() -> Self {
            Self::new(ToolRegistryBuilder::default()).await
        }

        pub(super) async fn echo() -> Self {
            let mut builder = ToolRegistryBuilder::default();
            let echo = |_, input: Echo| async move { Ok(input.value) };
            builder
                .register::<Echo>(
                    "echo",
                    "echo",
                    ToolOptions::default().result::<String>(),
                    crate::tests::serving(echo),
                )
                .unwrap();
            Self::new(builder).await
        }

        pub(super) async fn evaluate(&self, source: &str) -> Result<ToolOutput, ToolError> {
            evaluate_captured(
                source.into(),
                self.executor.clone(),
                self.context.clone(),
                LIMITS,
            )
            .await
        }
    }
}
