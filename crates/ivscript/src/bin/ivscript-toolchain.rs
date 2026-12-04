//! Builds Porffor's compiler into a toolchain: `porfc.c`, which
//! `toolchain/bootstrap.mjs` wrote, into `porfc.wasm`, with the toolchain's
//! own LLVM. `just script-toolchain` runs it.
//!
//! ivscript-toolchain <toolchain dir>

use std::path::PathBuf;

use ivscript::{Build, Toolchain};

fn main() -> anyhow::Result<()> {
    let dir = match std::env::args_os().nth(1) {
        Some(dir) => PathBuf::from(dir),
        None => Toolchain::default_dir()?,
    };
    let toolchain = Toolchain::open(&dir)?;
    let c = std::fs::read_to_string(dir.join("porfc.c"))?;
    let wasm = toolchain.build_c(&c, Build::PORFC, "porfc")?;
    std::fs::write(dir.join("porfc.wasm"), wasm)?;
    eprintln!("wrote {}", dir.join("porfc.wasm").display());
    Ok(())
}
