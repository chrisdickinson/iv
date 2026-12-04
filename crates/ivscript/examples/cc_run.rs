//! Runs a script compiled with clang and with wcc, timing each run.
//!
//! cargo run --release -p ivscript --example cc_run -- <script.js> <input json> [runs]

use ivscript::Toolchain;
use wasmtime::{Caller, Linker, Module, Store};
use wasmtime_wasi::p1::{self, WasiP1Ctx};
use wasmtime_wasi::{I32Exit, WasiCtxBuilder};

struct Guest {
    wasi: WasiP1Ctx,
    input: Vec<u8>,
    outcome: Option<(bool, Vec<u8>)>,
}

fn mem(caller: &mut Caller<'_, Guest>) -> wasmtime::Memory {
    caller.get_export("memory").unwrap().into_memory().unwrap()
}

fn main() -> anyhow::Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let source = std::fs::read_to_string(&args[0])?;
    let input = args[1].clone().into_bytes();
    let runs: usize = args.get(2).map_or(5, |n| n.parse().unwrap());
    let toolchain = Toolchain::shared()?;
    let engine = toolchain.guests();
    let mut linker: Linker<Guest> = Linker::new(engine);
    p1::add_to_linker_sync(&mut linker, |g| &mut g.wasi)?;
    linker.func_wrap("iv", "input_len", |c: Caller<'_, Guest>| {
        c.data().input.len() as u32
    })?;
    linker.func_wrap("iv", "input", |mut c: Caller<'_, Guest>, out: u32| {
        let input = std::mem::take(&mut c.data_mut().input);
        mem(&mut c).write(&mut c, out as usize, &input).unwrap();
    })?;
    linker.func_wrap(
        "iv",
        "call",
        |_: Caller<'_, Guest>, _: u32, _: u32| -> u32 { panic!("no tools here") },
    )?;
    linker.func_wrap("iv", "result", |_: Caller<'_, Guest>, _: u32| {})?;
    linker.func_wrap(
        "iv",
        "finish",
        |mut c: Caller<'_, Guest>, ok: u32, at: u32, len: u32| {
            let mut json = vec![0; len as usize];
            mem(&mut c).read(&c, at as usize, &mut json).unwrap();
            c.data_mut().outcome = Some((ok != 0, json));
        },
    )?;
    for wcc in [false, true] {
        let wasm = toolchain.compile_with(&source, &[], wcc)?;
        let module = Module::new(engine, &wasm)?;
        let mut times = Vec::new();
        let mut out = String::new();
        for _ in 0..runs {
            let start = std::time::Instant::now();
            let wasi = WasiCtxBuilder::new().inherit_stderr().build_p1();
            let mut store = Store::new(
                engine,
                Guest {
                    wasi,
                    input: input.clone(),
                    outcome: None,
                },
            );
            store.set_epoch_deadline(u64::MAX / 2);
            let instance = linker.instantiate(&mut store, &module)?;
            let start_fn = instance.get_typed_func::<(), ()>(&mut store, "_start")?;
            if let Err(e) = start_fn.call(&mut store, ())
                && e.downcast_ref::<I32Exit>().is_none()
            {
                return Err(e.into());
            }
            times.push(start.elapsed().as_secs_f64());
            let (ok, json) = store
                .data()
                .outcome
                .clone()
                .unwrap_or((false, b"<none>".to_vec()));
            out = format!("{ok} {}", String::from_utf8_lossy(&json));
        }
        times.sort_by(f64::total_cmp);
        println!(
            "{:5}: median run {:.4}s  -> {out}",
            if wcc { "wcc" } else { "clang" },
            times[times.len() / 2]
        );
    }
    Ok(())
}
