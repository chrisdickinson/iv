//! Ending what a tool's process started along with it.

use rustix::process::{Pid, Signal, kill_process_group};
use tokio::process::{Child, Command};

/// A tool's process, in a process group of its own. Dropping this kills the
/// group: cancelling a shell alone would leave what it was running.
pub(super) struct Group(Option<Pid>);

impl Group {
    pub fn spawn(command: &mut Command) -> std::io::Result<(Child, Self)> {
        let child = command.process_group(0).kill_on_drop(true).spawn()?;
        let leader = child.id().and_then(|id| Pid::from_raw(id.cast_signed()));
        Ok((child, Self(leader)))
    }

    /// Lets the group be, once its leader has exited: a script may leave a
    /// server running on purpose, and the id may be another's by now.
    pub fn exited(&mut self) {
        self.0 = None;
    }
}

impl Drop for Group {
    fn drop(&mut self) {
        if let Some(leader) = self.0 {
            // It fails if they've all exited.
            let _ = kill_process_group(leader, Signal::KILL);
        }
    }
}
