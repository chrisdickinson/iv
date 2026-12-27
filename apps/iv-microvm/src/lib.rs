//! Backs iv instances with AWS Lambda MicroVMs.
//!
//! [`MicrovmFactory`] is an MCP server implementing iv's `Factory`: a VM per
//! instance, all from one image. It also serves the instances' own tools, by
//! passing each request on to the MCP server inside the VM it's for, so the
//! harness holds one connection, and only this process holds credentials for
//! the VMs.
//!
//! It keeps no state a restart would lose: an instance's handle names its
//! VM, and the harness sends it with every request.

mod aws;
mod factory;

use async_trait::async_trait;

pub use aws::{Aws, Image};
pub use factory::MicrovmFactory;

/// What runs VMs.
#[async_trait]
pub trait Backend: Send + Sync + 'static {
    /// Checks that VMs can be run from the image.
    async fn check(&self) -> anyhow::Result<()>;

    /// Starts a VM, returning its id without waiting for it to boot.
    async fn run(&self) -> anyhow::Result<String>;

    /// Returns VM `id`, or `None` if there's no such VM, or no longer.
    async fn get(&self, id: &str) -> anyhow::Result<Option<Vm>>;

    /// Returns headers that authorize requests to VM `id` for at least
    /// [`TOKEN_USE`].
    ///
    /// [`TOKEN_USE`]: factory::TOKEN_USE
    async fn authorize(&self, id: &str) -> anyhow::Result<Vec<(String, String)>>;

    /// Ends VM `id`. One that's already gone is fine.
    async fn terminate(&self, id: &str) -> anyhow::Result<()>;
}

/// A VM's state.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Vm {
    Starting,
    /// Running, with its MCP server under `url`'s `/mcp`.
    Running {
        url: String,
    },
    /// Not running, and why.
    Stopped(String),
}
