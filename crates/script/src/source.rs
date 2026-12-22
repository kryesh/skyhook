//! The submitted async body, compiled as its own module. Compiling a module
//! runs nothing, so a syntax error is known before anything runs.

use serde::{Deserialize, Serialize};

pub const MAX_SOURCE_BYTES: usize = 16 * 1024 * 1024;

/// The module name that marks the submitted body's frames.
pub const FILENAME: &str = "skyhook-script";
// The wrapper opens and closes on lines of its own, and the body compiles one
// line up, so positions everywhere are the body's own. The comma keeps the
// function anonymous rather than named `default`.
const PREFIX: &str = "export default (0, async () => {\n";
const SUFFIX: &str = "\n})";

#[derive(Debug, Deserialize, Serialize)]
pub struct SubmittedSource(pub String);

impl SubmittedSource {
    pub fn new(source: &str) -> Self {
        Self(source.to_owned())
    }

    /// The compiled module; a syntax error is the pending exception, its stack
    /// set to the frame of its position, as the failure renderer reads stacks.
    /// An error past the body means the body is incomplete, or closes the wrapper's
    /// function early with a `}` of its own: only then does it parse when that
    /// function's call closes straight after it.
    pub(super) fn compile<'s>(
        &self,
        scope: &mut v8::PinnedRef<'s, v8::TryCatch<v8::HandleScope>>,
    ) -> Option<v8::Local<'s, v8::Module>> {
        let wrapper = format!("{PREFIX}{}{SUFFIX}", self.0);
        let module = super::engine::compile(scope, FILENAME, &wrapper, -1);
        if module.is_none()
            && let (Some(message), Some(error)) = (scope.message(), scope.exception())
            && let (Some(line), Ok(error)) = (
                message.get_line_number(scope),
                error.try_cast::<v8::Object>(),
            )
        {
            // V8 counts positions in UTF-16 units.
            let end = PREFIX.len() + self.0.encode_utf16().count();
            let ended = usize::try_from(message.get_start_position()).is_ok_and(|at| at > end);
            let frame = if ended {
                let text = if self.closes_early(scope) {
                    "Unmatched '}': the body closes before its end"
                } else {
                    "Unexpected end of input"
                };
                if let (Some(key), Some(text)) = (
                    v8::String::new(scope, "message"),
                    v8::String::new(scope, text),
                ) {
                    error.set(scope, key.into(), text.into());
                }
                "    at end of source".to_owned()
            } else {
                format!("    at line {line}:{}", message.get_start_column() + 1)
            };
            if let (Some(key), Some(frame)) = (
                v8::String::new(scope, "stack"),
                v8::String::new(scope, &frame),
            ) {
                error.set(scope, key.into(), frame.into());
            }
        }
        module
    }

    fn closes_early(&self, scope: &mut v8::PinScope<'_, '_>) -> bool {
        v8::tc_scope!(let scope, scope);
        super::engine::compile(scope, FILENAME, &format!("{PREFIX}{}\n)", self.0), -1).is_some()
    }
}
