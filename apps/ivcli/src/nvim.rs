//! Opening the TUI in Neovim: started outside one, `iv` replaces itself
//! with `nvim`, which runs `iv` again in a terminal, so the `nvim` tools
//! have an editor to drive.

use std::io::{ErrorKind, IsTerminal};
use std::os::unix::process::CommandExt;
use std::process::Command;

/// Runs in Neovim: opens a terminal running `$IV_ARGV`, a JSON argv, in
/// the first window, and quits Neovim when it exits cleanly. A failure
/// stays on screen.
const LUA: &str = r#"lua
local argv = vim.json.decode(vim.env.IV_ARGV)
vim.env.IV_ARGV = nil
vim.api.nvim_win_set_buf(0, vim.api.nvim_create_buf(true, false))
vim.fn.jobstart(argv, {
  term = true,
  on_exit = function(_, code)
    if code == 0 then vim.schedule(function() vim.cmd('confirm qall') end) end
  end,
})
vim.cmd.startinsert()
"#;

/// Replaces this process with `nvim` running this `iv`, with the same
/// arguments, in a terminal; unless it's already in Neovim (`$NVIM` is
/// set, as in Neovim's terminals), isn't on a terminal, or there's no
/// `nvim`. Returns only if it doesn't.
pub fn exec() {
    if std::env::var_os("NVIM").is_some()
        || !std::io::stdin().is_terminal()
        || !std::io::stdout().is_terminal()
    {
        return;
    }
    let Ok(exe) = std::env::current_exe() else {
        return;
    };
    // JSON carries only UTF-8; an argv that isn't stays out of Neovim.
    let Some(argv) = std::iter::once(exe.into_os_string())
        .chain(std::env::args_os().skip(1))
        .map(|arg| arg.into_string().ok())
        .collect::<Option<Vec<_>>>()
    else {
        return;
    };
    let argv = serde_json::to_string(&argv).expect("strings serialize");
    tracing::info!("opening in nvim");
    let error = Command::new("nvim")
        .args(["-c", LUA])
        .env("IV_ARGV", argv)
        .exec();
    if error.kind() != ErrorKind::NotFound {
        tracing::warn!(%error, "couldn't start nvim; opening here");
    }
}
