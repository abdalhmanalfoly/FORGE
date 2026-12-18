//! The `calculator` tool: add, subtract, multiply, divide.
//!
//! ## Rust notes
//!
//! * **Concepts**: enum with `serde` renames/aliases, pattern matching with
//!   `match`, `Result` for domain errors, associated consts of a trait.
//! * **Ownership**: the tool is a zero-sized unit struct; `run` takes the
//!   input by value because it is `Copy`-sized data and nothing is borrowed.
//! * **Errors**: division by zero and non-finite results are *values*
//!   ([`ToolError`] variants), not panics. `f64` division by zero would
//!   silently yield `inf`, which JSON cannot represent, so it is rejected
//!   explicitly.
//! * **Performance**: pure CPU work that finishes in nanoseconds; there is no
//!   reason for it to be anything but trivially `async`.

use forge_core::{Permission, ToolError, TypedTool};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

/// The arithmetic operation to perform.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Operator {
    /// `a + b`
    #[serde(alias = "addition")]
    Add,
    /// `a - b`
    #[serde(alias = "subtraction")]
    Subtract,
    /// `a * b`
    #[serde(alias = "multiplication")]
    Multiply,
    /// `a / b`
    #[serde(alias = "division")]
    Divide,
}

/// Input for [`CalculatorTool`]: `{"operation": "multiply", "a": 10, "b": 5}`.
#[derive(Debug, Clone, Copy, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CalculatorInput {
    /// Operation to perform.
    pub operation: Operator,
    /// Left operand.
    pub a: f64,
    /// Right operand.
    pub b: f64,
}

/// Output of [`CalculatorTool`].
#[derive(Debug, Clone, Copy, Serialize)]
pub struct CalculatorOutput {
    /// Operation that was performed.
    pub operation: Operator,
    /// Left operand.
    pub a: f64,
    /// Right operand.
    pub b: f64,
    /// The computed value.
    pub result: f64,
}

/// Performs basic arithmetic. Needs no permissions.
#[derive(Debug, Default, Clone, Copy)]
pub struct CalculatorTool;

impl CalculatorTool {
    fn compute(input: CalculatorInput) -> Result<f64, ToolError> {
        let CalculatorInput { operation, a, b } = input;
        let result = match operation {
            Operator::Add => a + b,
            Operator::Subtract => a - b,
            Operator::Multiply => a * b,
            Operator::Divide if b == 0.0 => return Err(ToolError::DivisionByZero),
            Operator::Divide => a / b,
        };
        if result.is_finite() {
            Ok(result)
        } else {
            Err(ToolError::NonFiniteResult)
        }
    }
}

impl TypedTool for CalculatorTool {
    const NAME: &'static str = "calculator";
    const DESCRIPTION: &'static str = "Adds, subtracts, multiplies or divides two numbers";
    const PERMISSIONS: &'static [Permission] = &[];

    type Input = CalculatorInput;
    type Output = CalculatorOutput;

    async fn run(&self, input: CalculatorInput) -> Result<CalculatorOutput, ToolError> {
        let result = Self::compute(input)?;
        Ok(CalculatorOutput {
            operation: input.operation,
            a: input.a,
            b: input.b,
            result,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use forge_core::Tool;
    use serde_json::{Value, json};

    async fn calc(operation: &str, a: f64, b: f64) -> Result<Value, ToolError> {
        CalculatorTool
            .execute(json!({"operation": operation, "a": a, "b": b}))
            .await
    }

    #[tokio::test]
    async fn adds_subtracts_multiplies_divides() {
        assert_eq!(calc("add", 2.0, 3.0).await.unwrap()["result"], json!(5.0));
        assert_eq!(
            calc("subtract", 2.0, 3.0).await.unwrap()["result"],
            json!(-1.0)
        );
        assert_eq!(
            calc("multiply", 10.0, 5.0).await.unwrap()["result"],
            json!(50.0)
        );
        assert_eq!(
            calc("divide", 9.0, 3.0).await.unwrap()["result"],
            json!(3.0)
        );
    }

    #[tokio::test]
    async fn output_echoes_the_request() {
        let out = calc("multiply", 10.0, 5.0).await.unwrap();
        assert_eq!(
            out,
            json!({"operation": "multiply", "a": 10.0, "b": 5.0, "result": 50.0})
        );
    }

    #[tokio::test]
    async fn accepts_integer_json_and_long_names() {
        let out = CalculatorTool
            .execute(json!({"operation": "addition", "a": 1, "b": 2}))
            .await
            .unwrap();
        assert_eq!(out["result"], json!(3.0));
    }

    #[tokio::test]
    async fn division_by_zero_is_a_typed_error() {
        let err = calc("divide", 1.0, 0.0).await.unwrap_err();
        assert!(matches!(err, ToolError::DivisionByZero), "{err}");
        // Negative zero is zero too.
        let err = calc("divide", 1.0, -0.0).await.unwrap_err();
        assert!(matches!(err, ToolError::DivisionByZero), "{err}");
    }

    #[tokio::test]
    async fn overflow_is_rejected_instead_of_producing_infinity() {
        let err = calc("multiply", 1e308, 10.0).await.unwrap_err();
        assert!(matches!(err, ToolError::NonFiniteResult), "{err}");
    }

    #[tokio::test]
    async fn malformed_input_is_rejected() {
        for bad in [
            json!({"operation": "power", "a": 1, "b": 2}),
            json!({"operation": "add", "a": "x", "b": 2}),
            json!({"operation": "add", "a": 1}),
            json!({"operation": "add", "a": 1, "b": 2, "c": 3}),
            Value::Null,
        ] {
            let err = CalculatorTool.execute(bad.clone()).await.unwrap_err();
            assert!(matches!(err, ToolError::InvalidInput(_)), "{bad}: {err}");
        }
    }

    #[test]
    fn metadata_is_declared() {
        assert_eq!(CalculatorTool.name(), "calculator");
        assert!(CalculatorTool.required_permissions().is_empty());
    }
}
