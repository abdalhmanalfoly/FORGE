//! The tool abstraction.
//!
//! Two traits, for two audiences:
//!
//! * [`Tool`]: **object-safe**, JSON in / JSON out. The registry stores
//!   `Arc<dyn Tool>`, so the engine can run any tool without knowing its type.
//! * [`TypedTool`]: what tool *authors* implement. It has a typed `Input`, a
//!   typed `Output` and a plain `async fn run`. A blanket implementation turns
//!   every `TypedTool` into a [`Tool`] by deserializing the input and
//!   serializing the output.
//!
//! ## Rust notes
//!
//! * **Traits & trait objects**: `dyn Tool` needs object safety, which rules
//!   out `async fn` and generic methods in [`Tool`]. Instead `execute` returns
//!   a boxed future ([`ToolFuture`]). The cost is one heap allocation per call,
//!   which is negligible next to real I/O.
//! * **Generics**: `impl<T: TypedTool> Tool for T` is a *blanket impl*. Tool
//!   authors write the typed version once and get the dynamic version for free.
//! * **Associated types and consts**: `Input`, `Output`, `NAME`,
//!   `DESCRIPTION` and `PERMISSIONS` are fixed per tool type, so they are
//!   associated items rather than runtime values.
//! * **Lifetimes**: `ToolFuture<'a>` borrows `&'a self`. A tool can therefore
//!   use its own fields (e.g. the workspace) without cloning them per call.
//! * **`Send + Sync`**: required so futures can run on Tokio's multi-threaded
//!   scheduler and tools can be shared across tasks behind an `Arc`.
//! * **Errors**: every failure is a [`ToolError`]; `?` converts `serde_json`
//!   errors into `ToolError::InvalidInput` via `map_err`.

use std::future::Future;
use std::pin::Pin;

use schemars::JsonSchema;
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};

use crate::error::ToolError;
use crate::permissions::Permission;

/// A boxed, sendable future returned by [`Tool::execute`].
pub type ToolFuture<'a> = Pin<Box<dyn Future<Output = Result<Value, ToolError>> + Send + 'a>>;

/// A runnable capability, as seen by the runtime.
///
/// Prefer implementing [`TypedTool`]; implement this trait directly only if
/// you need full control over JSON handling.
pub trait Tool: Send + Sync {
    /// Unique, stable tool name (used in task files).
    fn name(&self) -> &str;

    /// One-line description shown by `forge tools`.
    fn description(&self) -> &str;

    /// Permissions that must be granted before this tool may run.
    fn required_permissions(&self) -> &[Permission];

    /// Checks `input` without executing anything. Used by `forge inspect`
    /// and by the engine's pre-flight validation.
    ///
    /// # Errors
    /// [`ToolError::InvalidInput`] (or a more specific error) if the input
    /// would be rejected.
    fn validate_input(&self, _input: &Value) -> Result<(), ToolError> {
        Ok(())
    }

    /// JSON Schema describing this tool's accepted input.
    ///
    /// The default is deliberately permissive for hand-written [`Tool`]
    /// implementations; [`TypedTool`] derives it from its `Input` type.
    fn input_schema(&self) -> Value {
        json!({ "type": "object" })
    }

    /// Runs the tool.
    fn execute(&self, input: Value) -> ToolFuture<'_>;
}

/// A tool with typed input and output. See the [module docs](self).
pub trait TypedTool: Send + Sync {
    /// Unique tool name.
    const NAME: &'static str;
    /// One-line description.
    const DESCRIPTION: &'static str;
    /// Permissions the tool requires.
    const PERMISSIONS: &'static [Permission];

    /// Deserialized from the operation's JSON input. The same type drives both
    /// runtime validation and the published JSON Schema, so they cannot drift.
    type Input: DeserializeOwned + JsonSchema + Send + 'static;
    /// Serialized into the result's `output`.
    type Output: Serialize + Send + 'static;

    /// Extra validation on parsed input (no side effects). Defaults to "valid".
    ///
    /// # Errors
    /// Any [`ToolError`] describing why the input is unacceptable.
    fn check(&self, _input: &Self::Input) -> Result<(), ToolError> {
        Ok(())
    }

    /// Does the work.
    fn run(
        &self,
        input: Self::Input,
    ) -> impl Future<Output = Result<Self::Output, ToolError>> + Send;
}

/// Parses tool input. A missing/`null` input is treated as an empty object so
/// tools whose fields are all optional can be called with no input.
fn parse_input<I: DeserializeOwned>(input: Value) -> Result<I, ToolError> {
    let input = if input.is_null() {
        Value::Object(serde_json::Map::new())
    } else {
        input
    };
    serde_json::from_value(input).map_err(|e| ToolError::InvalidInput(e.to_string()))
}

impl<T: TypedTool> Tool for T {
    fn name(&self) -> &str {
        T::NAME
    }

    fn description(&self) -> &str {
        T::DESCRIPTION
    }

    fn required_permissions(&self) -> &[Permission] {
        T::PERMISSIONS
    }

    fn validate_input(&self, input: &Value) -> Result<(), ToolError> {
        // Cloning the small JSON value keeps `validate_input` object-safe and
        // simple; validation runs once per operation, not in a hot loop.
        let typed: T::Input = parse_input(input.clone())?;
        self.check(&typed)
    }

    fn input_schema(&self) -> Value {
        serde_json::to_value(schemars::schema_for!(T::Input))
            .expect("schemars output is always serializable")
    }

    fn execute(&self, input: Value) -> ToolFuture<'_> {
        Box::pin(async move {
            let typed: T::Input = parse_input(input)?;
            self.check(&typed)?;
            let output = self.run(typed).await?;
            serde_json::to_value(output).map_err(|e| ToolError::OutputSerialization(e.to_string()))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde::Deserialize;
    use serde_json::json;

    #[derive(Deserialize, JsonSchema)]
    #[serde(deny_unknown_fields)]
    struct EchoInput {
        text: String,
    }

    struct Echo;

    impl TypedTool for Echo {
        const NAME: &'static str = "echo";
        const DESCRIPTION: &'static str = "Echoes text";
        const PERMISSIONS: &'static [Permission] = &[];
        type Input = EchoInput;
        type Output = String;

        fn check(&self, input: &EchoInput) -> Result<(), ToolError> {
            if input.text.is_empty() {
                Err(ToolError::InvalidInput("text must not be empty".into()))
            } else {
                Ok(())
            }
        }

        async fn run(&self, input: EchoInput) -> Result<String, ToolError> {
            Ok(input.text)
        }
    }

    /// A tool implemented directly against the object-safe trait.
    struct Manual;

    impl Tool for Manual {
        fn name(&self) -> &str {
            "manual"
        }
        fn description(&self) -> &str {
            "Hand-written tool"
        }
        fn required_permissions(&self) -> &[Permission] {
            &[Permission::FilesystemWrite]
        }
        fn execute(&self, _input: Value) -> ToolFuture<'_> {
            Box::pin(async { Ok(json!("manual")) })
        }
    }

    fn block_on<F: Future>(future: F) -> F::Output {
        // `forge-core` has no async runtime dependency, so poll once by hand.
        // Both test futures complete without ever returning `Pending`.
        use std::task::{Context, Poll, Waker};
        let mut future = Box::pin(future);
        let mut cx = Context::from_waker(Waker::noop());
        match future.as_mut().poll(&mut cx) {
            Poll::Ready(value) => value,
            Poll::Pending => panic!("test future unexpectedly pending"),
        }
    }

    #[test]
    fn typed_tool_becomes_a_dyn_tool() {
        let tool: Box<dyn Tool> = Box::new(Echo);
        assert_eq!(tool.name(), "echo");
        assert_eq!(tool.description(), "Echoes text");
        assert!(tool.required_permissions().is_empty());
        let out = block_on(tool.execute(json!({"text": "hi"}))).unwrap();
        assert_eq!(out, json!("hi"));
    }

    #[test]
    fn bad_input_is_a_typed_error() {
        let tool: Box<dyn Tool> = Box::new(Echo);
        let err = block_on(tool.execute(json!({"wrong": 1}))).unwrap_err();
        assert!(matches!(err, ToolError::InvalidInput(_)), "{err}");
        assert!(tool.validate_input(&json!({"text": ""})).is_err());
        assert!(tool.validate_input(&json!({"text": "x"})).is_ok());
    }

    #[test]
    fn typed_tool_schema_matches_its_validation_shape() {
        let tool: Box<dyn Tool> = Box::new(Echo);
        let schema = tool.input_schema();
        assert_eq!(schema["$schema"], "http://json-schema.org/draft-07/schema#");
        assert_eq!(schema["type"], "object");
        assert_eq!(schema["additionalProperties"], false);
        assert_eq!(schema["required"], json!(["text"]));
        assert_eq!(schema["properties"]["text"]["type"], "string");
    }

    #[test]
    fn handwritten_tools_still_work() {
        let tool: Box<dyn Tool> = Box::new(Manual);
        assert_eq!(tool.required_permissions(), &[Permission::FilesystemWrite]);
        assert_eq!(
            block_on(tool.execute(Value::Null)).unwrap(),
            json!("manual")
        );
    }
}
