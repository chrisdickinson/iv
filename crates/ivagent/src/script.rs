//! [`SCRIPT`]: an intrinsic that runs JavaScript compiled to Wasm, which
//! calls the tools of a world's profile as imports. Its implementation needs
//! a toolchain, so it lives in `ivscript`, which registers it; specs and
//! configuration only need its arguments.

use ivcore::Schema;
use serde::{Deserialize, Serialize};

/// The intrinsic that runs a script.
pub const SCRIPT: &str = "iv:script";

/// The arguments of [`SCRIPT`]: the script's source, the profile of a world
/// whose tools it imports from `iv:world`, and its input and return types.
///
/// The source is an ES module whose default export takes the input and
/// returns, or resolves to, the result. A result leaves on `success`; a
/// throw, or a result its type rejects, leaves on `error` as `{error}`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ScriptArgs {
    pub world: String,
    pub profile: String,
    pub source: String,
    pub input: Schema,
    pub returns: Schema,
}
