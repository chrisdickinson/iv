//! Patch nodes written in JavaScript: [`SCRIPT`] compiles a node's source to
//! Wasm when it links, with the tools of a world's profile as imports, and
//! runs it under Wasmtime.
//!
//! The toolchain is hermetic: Porffor's compiler, which turns JavaScript into
//! C, and LLVM, which turns C into Wasm, are themselves WASI commands, so
//! compiling a script needs only Wasmtime. `just script-toolchain` builds
//! the toolchain's directory; see [`Toolchain`].
//!
//! A script is an ES module. Its default export takes the node's input and
//! returns, or resolves to, its result; it imports the profile's tools,
//! each a function from arguments to result, from `iv:world`:
//!
//! ```js
//! import { read_file } from "iv:world";
//! export default async ({ path }) => {
//!     const text = await read_file({ path });
//!     return { lines: text.split("\n").length };
//! };
//! ```
//!
//! Scripts have no Node APIs: Porffor compiles them without its Node
//! runtime.

mod compile;
mod runtime;
mod toolchain;

pub use compile::{Build, CompileError};
pub use ivagent::{SCRIPT, ScriptArgs};
pub use runtime::script;
pub use toolchain::{TOOLCHAIN_ENV, Toolchain, ToolchainError};

/// Registers [`SCRIPT`] in `registry`.
pub fn register(registry: &mut ivagent::Registry) -> &mut ivagent::Registry {
    registry.register_intrinsic(SCRIPT, script)
}
