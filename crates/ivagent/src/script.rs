//! [`SCRIPT`]: an intrinsic that runs JavaScript compiled to Wasm, which
//! calls the tools of a world's profile as imports. Its implementation needs
//! a toolchain, so it lives in `ivscript`, which registers it; specs and
//! configuration only need its arguments.

use ivcore::Schema;
use serde::{Deserialize, Serialize};

/// The intrinsic that runs a script.
pub const SCRIPT: &str = "iv:script";

/// The arguments of [`SCRIPT`]: the script's source, the profile of a world
/// whose tools it imports from `iv:world` (both or neither), and its input
/// and return types. Inside an intercepting patch, it may also import
/// `next` from `iv:middleware` to continue the intercepted call.
///
/// The source is an ES module whose default export takes the input and
/// returns, or resolves to, the result. A result leaves on `success`; a
/// throw, or a result its type rejects, leaves on `error` as `{error}`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ScriptArgs {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub world: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile: Option<String>,
    pub source: String,
    pub input: Schema,
    pub returns: Schema,
}
