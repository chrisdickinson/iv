//! The toolchain that compiles scripts, and the engines that run it and them.
//!
//! Its directory holds:
//!
//! - `porfc.wasm`: Porffor's compiler, built by `just script-toolchain` from a
//!   pinned commit, which reads a module map and writes C.
//! - `llvm.wasm`: YoWASP's LLVM, a WASI command of clang and wasm-ld.
//! - `usr/`: LLVM's resources and a WASI sysroot, which clang finds at `/usr`.
//! - `cache/`: compiled modules, Wasmtime's and ours.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use wasmtime::{Cache, CacheConfig, Config, Engine, Linker, Module, Store};
use wasmtime_wasi::p2::pipe::{MemoryInputPipe, MemoryOutputPipe};
use wasmtime_wasi::{FsPerms, I32Exit, WasiCtxBuilder, p1};

/// The variable that names the toolchain's directory, in place of
/// `$XDG_CACHE_HOME/iv/script-toolchain` or `~/.cache/iv/script-toolchain`.
pub const TOOLCHAIN_ENV: &str = "IV_SCRIPT_TOOLCHAIN";

/// How often a guest's epoch advances; a script's time limit counts these.
pub(crate) const EPOCH: Duration = Duration::from_millis(100);

/// The most a toolchain command may write to stdout or stderr.
const OUTPUT_CAPACITY: usize = 256 << 20;

#[derive(Debug, thiserror::Error)]
pub enum ToolchainError {
    #[error(
        "no script toolchain at `{dir}` (it needs {missing}); build one with `just \
         script-toolchain`, or name one with ${TOOLCHAIN_ENV}"
    )]
    Missing { dir: PathBuf, missing: &'static str },
    #[error("no directory for the script toolchain: set ${TOOLCHAIN_ENV} or $HOME")]
    NoHome,
}

/// The toolchain: its directory, and an engine for its commands and one for
/// the scripts it compiles. Modules are compiled once a process, and cached on
/// disk between processes.
pub struct Toolchain {
    dir: PathBuf,
    tools: Engine,
    guests: Engine,
    porfc: Mutex<Option<Module>>,
    llvm: Mutex<Option<Module>>,
    wcc: Mutex<Option<Module>>,
}

/// What a toolchain command did.
pub(crate) struct Output {
    pub status: i32,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
}

impl Output {
    /// Returns stderr, then stdout, as text, for reporting a failure.
    pub fn report(&self) -> String {
        let mut text = String::from_utf8_lossy(&self.stderr).into_owned();
        text.push_str(&String::from_utf8_lossy(&self.stdout));
        text.trim().to_owned()
    }
}

impl Toolchain {
    /// Returns the process's toolchain, opened from [`Toolchain::default_dir`]
    /// the first time it's asked for.
    pub fn shared() -> anyhow::Result<Arc<Self>> {
        static SHARED: OnceLock<Result<Arc<Toolchain>, String>> = OnceLock::new();
        SHARED
            .get_or_init(|| {
                Self::default_dir()
                    .and_then(|dir| Self::open(&dir))
                    .map(Arc::new)
                    .map_err(|error| format!("{error:#}"))
            })
            .clone()
            .map_err(anyhow::Error::msg)
    }

    /// Returns the directory named by [`TOOLCHAIN_ENV`], or else the user's
    /// cache directory's `iv/script-toolchain`.
    pub fn default_dir() -> anyhow::Result<PathBuf> {
        if let Some(dir) = std::env::var_os(TOOLCHAIN_ENV) {
            return Ok(dir.into());
        }
        let cache = std::env::var_os("XDG_CACHE_HOME")
            .map(PathBuf::from)
            .or_else(|| std::env::var_os("HOME").map(|home| Path::new(&home).join(".cache")))
            .ok_or(ToolchainError::NoHome)?;
        Ok(cache.join("iv").join("script-toolchain"))
    }

    /// Opens the toolchain in `dir`, which needs LLVM and its resources;
    /// Porffor's compiler is needed only to compile scripts, so the bootstrap
    /// can open a toolchain without it.
    pub fn open(dir: &Path) -> anyhow::Result<Self> {
        for (path, missing) in [("llvm.wasm", "llvm.wasm"), ("usr", "usr/")] {
            if !dir.join(path).exists() {
                return Err(ToolchainError::Missing {
                    dir: dir.to_owned(),
                    missing,
                }
                .into());
            }
        }
        let cache_dir = dir.join("cache");
        std::fs::create_dir_all(&cache_dir)?;
        let cache = Cache::new(
            CacheConfig::new()
                .with_directory(cache_dir.join("wasmtime"))
                .clone(),
        )?;
        // Porffor's runtime throws with setjmp, which wasi-libc implements
        // with Wasm exceptions.
        let mut config = Config::new();
        config.wasm_exceptions(true).cache(Some(cache));
        let tools = Engine::new(&config)?;
        config.epoch_interruption(true);
        let guests = Engine::new(&config)?;
        let ticker = guests.weak();
        std::thread::Builder::new()
            .name("ivscript-epoch".into())
            .spawn(move || {
                while let Some(engine) = ticker.upgrade() {
                    engine.increment_epoch();
                    drop(engine);
                    std::thread::sleep(EPOCH);
                }
            })?;
        Ok(Self {
            dir: dir.to_owned(),
            tools,
            guests,
            porfc: Mutex::default(),
            llvm: Mutex::default(),
            wcc: Mutex::default(),
        })
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// The engine scripts run on: with exceptions, and epochs for their time
    /// limits.
    pub fn guests(&self) -> &Engine {
        &self.guests
    }

    /// The directory compiled scripts are kept in, by the hash of what they
    /// were compiled from.
    pub(crate) fn scripts_dir(&self) -> PathBuf {
        self.dir.join("cache").join("scripts")
    }

    /// Runs Porffor's compiler on `stdin`.
    pub(crate) fn porfc(&self, stdin: Vec<u8>) -> anyhow::Result<Output> {
        let module = self.module(&self.porfc, "porfc.wasm")?;
        self.run(&module, &["porfc"], stdin, &[])
    }

    /// Runs LLVM with `args`, after its own name, with the toolchain's `usr`
    /// at `/usr` and `work` at `/work`.
    pub(crate) fn llvm(&self, args: &[&str], work: &Path) -> anyhow::Result<Output> {
        let module = self.module(&self.llvm, "llvm.wasm")?;
        let mut argv = vec!["yowasp-llvm"];
        argv.extend_from_slice(args);
        let usr = self.dir.join("usr");
        self.run(
            &module,
            &argv,
            Vec::new(),
            &[
                (&usr, "/usr", FsPerms::ReadOnly),
                (work, "/work", FsPerms::ReadWrite),
            ],
        )
    }

    /// Runs xcc's wcc, an experimental C compiler that emits Wasm directly,
    /// with its headers and libraries at `/usr`, our shims for what its libc
    /// lacks at `/compat`, and `work` at `/work`, whose `tmp` is `/tmp`.
    pub(crate) fn wcc(&self, args: &[&str], work: &Path) -> anyhow::Result<Output> {
        let module = self.module(&self.wcc, "wcc/wcc.wasm")?;
        let mut argv = vec!["wcc"];
        argv.extend_from_slice(args);
        let wcc = self.dir.join("wcc");
        let tmp = work.join("tmp");
        std::fs::create_dir_all(&tmp)?;
        self.run(
            &module,
            &argv,
            Vec::new(),
            &[
                (&wcc.join("include"), "/usr/include", FsPerms::ReadOnly),
                (&wcc.join("lib"), "/usr/lib", FsPerms::ReadOnly),
                (&wcc.join("compat"), "/compat", FsPerms::ReadOnly),
                (work, "/work", FsPerms::ReadWrite),
                (&tmp, "/tmp", FsPerms::ReadWrite),
            ],
        )
    }

    fn module(&self, slot: &Mutex<Option<Module>>, file: &'static str) -> anyhow::Result<Module> {
        let mut slot = slot.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(module) = &*slot {
            return Ok(module.clone());
        }
        let path = self.dir.join(file);
        if !path.exists() {
            return Err(ToolchainError::Missing {
                dir: self.dir.clone(),
                missing: file,
            }
            .into());
        }
        let module = Module::from_file(&self.tools, &path)?;
        *slot = Some(module.clone());
        Ok(module)
    }

    /// Runs a WASI command to completion on a thread of its own, out of any
    /// async runtime, which WASI's synchronous bindings start one of their
    /// own in.
    fn run(
        &self,
        module: &Module,
        args: &[&str],
        stdin: Vec<u8>,
        dirs: &[(&Path, &str, FsPerms)],
    ) -> anyhow::Result<Output> {
        std::thread::scope(|scope| {
            scope
                .spawn(|| {
                    let stdout = MemoryOutputPipe::new(OUTPUT_CAPACITY);
                    let stderr = MemoryOutputPipe::new(OUTPUT_CAPACITY);
                    let mut wasi = WasiCtxBuilder::new();
                    wasi.args(args)
                        .stdin(MemoryInputPipe::new(stdin))
                        .stdout(stdout.clone())
                        .stderr(stderr.clone());
                    for (host, guest, perms) in dirs {
                        wasi.preopened_dir(host, guest, *perms)?;
                    }
                    let mut linker = Linker::new(&self.tools);
                    p1::add_to_linker_sync(&mut linker, |wasi| wasi)?;
                    let mut store = Store::new(&self.tools, wasi.build_p1());
                    let instance = linker.instantiate(&mut store, module)?;
                    let start = instance.get_typed_func::<(), ()>(&mut store, "_start")?;
                    let status = match start.call(&mut store, ()) {
                        Ok(()) => 0,
                        Err(error) => match error.downcast_ref::<I32Exit>() {
                            Some(exit) => exit.0,
                            None => return Err(error.into()),
                        },
                    };
                    Ok(Output {
                        status,
                        stdout: stdout.contents().to_vec(),
                        stderr: stderr.contents().to_vec(),
                    })
                })
                .join()
                .unwrap_or_else(|panic| std::panic::resume_unwind(panic))
        })
    }
}
