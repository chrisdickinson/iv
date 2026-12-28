//! Patch nodes written in JavaScript: [`SCRIPT`] compiles a node's source to
//! Wasm when it links, with the tools of a world's profiles as imports, and
//! runs it under Wasmtime.
//!
//! The toolchain is hermetic: Porffor's compiler, which turns JavaScript into
//! C, and LLVM, which turns C into Wasm, are themselves WASI commands, so
//! compiling a script needs only Wasmtime. `just script-toolchain` builds
//! the toolchain's directory; see [`Toolchain`].
//!
//! A script is an ES module. Its default export takes the node's input and
//! returns, or resolves to, its result. A script node names a world, whose
//! profiles' tools, each a function from arguments to result, it may import
//! from `iv:<instance>/<profile>`:
//!
//! ```js
//! import { read_file } from "iv:code/workspace";
//! export default async ({ path }) => {
//!     const text = await read_file({ path });
//!     return { lines: text.split("\n").length };
//! };
//! ```
//!
//! A script in a patch that intercepts tools (see `ivagent::middleware`) may
//! continue the intercepted call with `next` from `iv:middleware`: `next(args)`
//! calls it with `args`, `next()` with its original arguments; `invocation()`
//! returns the call, `{world, profile, interface, tool, arguments}`, as the
//! patch's `start` hook got it. Such a script needn't name a world.
//!
//! In a runner's patch that intercepts a factory's `request`, `next({ factory:
//! vms })`, with `vms` from `iv:factories`, has that factory of the runner's
//! make the instance: the call's other arguments are iv's, filled in.
//!
//! ```js
//! import { next } from "iv:middleware";
//! export default async ({ arguments: args }) => {
//!     const text = await next({ ...args, path: args.path.trim() });
//!     return text.length > 16000 ? text.slice(0, 16000) : text;
//! };
//! ```
//!
//! Scripts have no Node APIs: Porffor compiles them without its Node
//! runtime.

mod compile;
mod runtime;
mod tool;
mod toolchain;

pub use compile::{Build, CompileError, World};
pub use ivagent::{SCRIPT, ScriptArgs};
pub use runtime::script;
pub use tool::JS_INTERFACE;
pub use toolchain::{TOOLCHAIN_ENV, Toolchain, ToolchainError};

/// Registers [`SCRIPT`], and the `JavaScript` interface's `run_js`, in `registry`.
pub fn register(registry: &mut ivagent::Registry) -> &mut ivagent::Registry {
    registry
        .register_intrinsic(SCRIPT, script)
        .register_world(JS_INTERFACE, tool::provide)
}
