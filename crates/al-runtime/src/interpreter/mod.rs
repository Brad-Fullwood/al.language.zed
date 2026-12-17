//! Tree-walking AL interpreter with no .NET runtime dependency.

mod chain;
pub mod coverage;
pub mod dispatch;
pub mod enums;
pub mod eval_expr;
pub mod eval_stmt;
mod indexing;
pub mod json;
pub mod records;
pub mod scope;
pub mod value;

#[cfg(test)]
mod builtin_replay_tests;
#[cfg(test)]
mod coverage_tests;
#[cfg(test)]
mod gap_tests;
#[cfg(test)]
mod implicit_call_tests;
#[cfg(test)]
mod interface_tests;
#[cfg(test)]
mod optional_result_tests;
#[cfg(test)]
mod records_tests;
#[cfg(test)]
mod regression_tests;
#[cfg(test)]
mod try_function_tests;

pub use coverage::{Coverage, DynamicCoverageReport};
pub use dispatch::{DispatchCtx, DispatchMode};
pub use records::RecordStore;
pub use scope::{CallFrame, Eval, ScopeStack};
pub use value::{ErrorInfo, RecordValue, Value};

/// A runtime error with no AL error type and no originating library.
///
/// The stub libraries build their own `ErrorInfo` because each sets `source`
/// to its own library name.
pub(crate) fn error_info(message: impl Into<String>) -> ErrorInfo {
    ErrorInfo {
        message: message.into(),
        error_type: None,
        source: None,
        code: None,
    }
}

/// An error for AL the local runtime does not implement. `construct` names it.
/// The error type lets it pass through `asserterror`, and the message starts with
/// [`value::UNSUPPORTED_PREFIX`].
pub(crate) fn unsupported_info(construct: impl AsRef<str>) -> ErrorInfo {
    ErrorInfo {
        message: format!("{}{}", value::UNSUPPORTED_PREFIX, construct.as_ref()),
        error_type: Some(value::ERROR_TYPE_UNSUPPORTED.to_string()),
        source: None,
        code: None,
    }
}

/// [`unsupported_info`] wrapped as an `Eval`.
pub(crate) fn unsupported_error(construct: impl AsRef<str>) -> Eval {
    Eval::Error(unsupported_info(construct))
}

/// A runtime error whose text and code follow a recorded server result:
/// `code` is what `GetLastErrorCode` gives on the server.
pub(crate) fn coded_error(message: impl Into<String>, code: &str) -> Eval {
    Eval::Error(ErrorInfo {
        code: Some(code.to_string()),
        ..error_info(message)
    })
}

/// [`error_info`] wrapped as the `Eval` an evaluation step returns.
pub(crate) fn eval_error(message: impl Into<String>) -> Eval {
    Eval::Error(error_info(message))
}
