//! Times compiling scripts with clang and with wcc, uncached.
//!
//! cargo run --release -p ivscript --example cc_bench -- <script.js>...

use ivscript::Toolchain;

fn main() -> anyhow::Result<()> {
    let toolchain = Toolchain::shared()?;
    let scripts = toolchain.dir().join("cache").join("scripts");
    let mut warm = true;
    for path in std::env::args().skip(1) {
        let source = std::fs::read_to_string(&path)?;
        for cc in ["clang", "wcc"] {
            let wcc = cc == "wcc";
            if warm {
                let _ = std::fs::remove_dir_all(&scripts);
                toolchain.compile_with(&source, &["read_file", "write_file"], wcc)?;
            }
            let _ = std::fs::remove_dir_all(&scripts);
            let start = std::time::Instant::now();
            let wasm = toolchain.compile_with(&source, &["read_file", "write_file"], wcc)?;
            let elapsed = start.elapsed();
            let start = std::time::Instant::now();
            wasmtime::Module::new(toolchain.guests(), &wasm)?;
            println!(
                "{path} {cc:5}: compile {:>7.3}s, {:>7} bytes, wasmtime compile {:.3}s",
                elapsed.as_secs_f64(),
                wasm.len(),
                start.elapsed().as_secs_f64()
            );
        }
        warm = false;
    }
    Ok(())
}
