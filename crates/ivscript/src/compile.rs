//! Compiling a script: its source and its world's profiles, as imports,
//! become a module map, which Porffor's compiler turns into C, which clang turns into Wasm.

use std::path::Path;
use std::sync::OnceLock;

use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::toolchain::Toolchain;

/// Porffor's runtime root: bare specifiers resolve to `node/<name>.js` under
/// it, which is how `iv:host` and `iv:<instance>/<profile>` are found in the
/// module map.
const RUNTIME_ROOT: &str = "/@porffor-runtime";
/// The script itself, linked as a user module, outside the runtime root,
/// whose property names the compiler may prune.
const ENTRY: &str = "/iv/script.js";
/// The script's side of the ABI.
const HOST: &str = include_str!("host.js");
/// Functions wasi-libc lacks that Porffor's runtime calls.
const STUBS: &str = r"#include <stddef.h>
int madvise(void *addr, size_t len, int advice) { (void)addr; (void)len; (void)advice; return 0; }
/* console.error swaps stderr onto stdout with these; without them it writes to stdout. */
int dup(int fd) { return fd; }
int dup2(int from, int to) { (void)from; return to; }
";
/// What changes how a script compiles, beyond its source and imports.
const VERSION: &str = "ivscript 1: porffor 09fd45a, yowasp clang 22.0.0-git20695-13, -O1";

/// clang's flags for Porffor's C: WASI's emulations of what it calls, and
/// setjmp by Wasm exceptions, as Porffor's runtime throws with it.
const CFLAGS: &[&str] = &[
    "--target=wasm32-wasip1",
    "-mexception-handling",
    "-mllvm",
    "-wasm-enable-sjlj",
    "-mllvm",
    "-wasm-use-legacy-eh=false",
    "-D_WASI_EMULATED_MMAN",
    "-D_WASI_EMULATED_SIGNAL",
    "-D_WASI_EMULATED_PROCESS_CLOCKS",
    "-Wno-implicit-function-declaration",
    "-w",
];
const LIBS: &[&str] = &[
    "-lsetjmp",
    "-lwasi-emulated-mman",
    "-lwasi-emulated-signal",
    "-lwasi-emulated-process-clocks",
    "-Wl,--max-memory=4294967296",
    "-Wl,-z,stack-size=8388608",
];

#[derive(Debug, thiserror::Error)]
pub enum CompileError {
    #[error("a script must `export default` the function that runs it")]
    NoDefaultExport,
    #[error("tool `{0}` isn't a JavaScript identifier, so its profile's module can't export it")]
    ToolName(String),
    #[error("{0}")]
    Porffor(String),
    #[error(
        "Porffor's C didn't have the shape ivscript patches ({0}); is the toolchain's Porffor the pinned one?"
    )]
    Shape(&'static str),
    #[error("clang failed: {0}")]
    Clang(String),
}

/// How to build C: how much clang optimizes, and the log2 of the bytes of
/// Porffor's heap, which WASI commits up front. Porffor compiles without its
/// garbage collector, which scans the stack for roots and so can't see those
/// Wasm keeps in locals: memory is only reclaimed when a run ends.
#[derive(Clone, Copy, Debug)]
pub struct Build {
    pub opt: &'static str,
    pub arena: u32,
}

impl Build {
    pub const SCRIPT: Self = Self {
        opt: "-O1",
        arena: 27,
    };
    /// Porffor's compiler, which allocates more.
    pub const PORFC: Self = Self {
        opt: "-O1",
        arena: 30,
    };
}

impl Toolchain {
    /// Compiles a script to Wasm, or returns what it was compiled to before.
    /// `iv:<instance>/<profile>` exports each profile's tools.
    pub fn compile(&self, source: &str, world: &World<'_>) -> anyhow::Result<Vec<u8>> {
        let modules = modules(source, world)?;
        let mut hash = Sha256::new();
        hash.update(VERSION);
        hash.update(porfc_stamp(self));
        hash.update(modules.to_string());
        let key = hex(&hash.finalize());
        let cached = self.scripts_dir().join(format!("{key}.wasm"));
        if let Ok(wasm) = std::fs::read(&cached) {
            return Ok(wasm);
        }
        let output = self.porfc(ascii_json(&modules).into_bytes())?;
        if output.status != 0 {
            return Err(CompileError::Porffor(output.report()).into());
        }
        let c = String::from_utf8(output.stdout)?;
        let wasm = self.build_c(&c, Build::SCRIPT, &key)?;
        std::fs::create_dir_all(self.scripts_dir())?;
        // Written whole, then moved, so a reader never sees part of it.
        let partial =
            cached.with_extension(format!("{}-{}.partial", std::process::id(), next_work()));
        std::fs::write(&partial, &wasm)?;
        std::fs::rename(&partial, &cached)?;
        Ok(wasm)
    }

    /// Builds Porffor's C into a WASI command, in a scratch directory named
    /// for `key`.
    pub fn build_c(&self, c: &str, build: Build, key: &str) -> anyhow::Result<Vec<u8>> {
        let c = patch_c(c, build.arena)?;
        let work = self.dir().join("cache").join("work").join(format!(
            "{key}-{}-{}",
            std::process::id(),
            next_work()
        ));
        std::fs::create_dir_all(&work)?;
        let result = (|| {
            std::fs::write(work.join("main.c"), c)?;
            std::fs::write(work.join("stubs.c"), STUBS)?;
            for (source, object) in [("main.c", "main.o"), ("stubs.c", "stubs.o")] {
                let mut args = CFLAGS.to_vec();
                let (source, object) = (format!("/work/{source}"), format!("/work/{object}"));
                args.extend([build.opt, "-c", &source, "-o", &object]);
                self.clang(&args, &work)?;
            }
            let mut args = vec![
                "--target=wasm32-wasip1",
                "/work/main.o",
                "/work/stubs.o",
                "-o",
                "/work/main.wasm",
            ];
            args.extend_from_slice(LIBS);
            self.clang(&args, &work)?;
            Ok(std::fs::read(work.join("main.wasm"))?)
        })();
        let _ = std::fs::remove_dir_all(&work);
        result
    }

    /// Runs clang's driver: as it can't spawn processes under WASI, asks it
    /// for its jobs with `-###`, then runs each.
    fn clang(&self, args: &[&str], work: &Path) -> anyhow::Result<()> {
        let mut plan = vec!["clang", "-###"];
        plan.extend_from_slice(args);
        let output = self.llvm(&plan, work)?;
        if output.status != 0 {
            return Err(CompileError::Clang(output.report()).into());
        }
        let text = format!(
            "{}{}",
            String::from_utf8_lossy(&output.stderr),
            String::from_utf8_lossy(&output.stdout)
        );
        for line in text.lines().filter(|line| line.starts_with(" \"")) {
            let mut job = unquote(line);
            // A job's first word is the executable's path, which is empty for
            // clang's own jobs, as they run in its process.
            if job.first().is_some_and(String::is_empty) {
                job.remove(0);
            }
            let job: Vec<&str> = job.iter().map(String::as_str).collect();
            let output = self.llvm(&job, work)?;
            if output.status != 0 {
                return Err(CompileError::Clang(output.report()).into());
            }
        }
        Ok(())
    }
}

/// Returns a number no other build in this process has, so concurrent
/// builds of one script work apart.
fn next_work() -> u64 {
    static WORK: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    WORK.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
}

/// `iv:middleware`: `invocation()` returns the call the script's patch
/// intercepted (`{world, profile, interface, tool, arguments}`); `next(args)`
/// continues it, with `args`, or the original arguments if none.
const MIDDLEWARE: &str = concat!(
    "import { call as __iv_call } from \"iv:host\";\n",
    "export const invocation = () => __iv_call(\"iv:invocation\", null);\n",
    "export const next = args => __iv_call(\"iv:next\", args === undefined ? null : args);\n",
);

/// The worlds a script imports from: an instance, by its name, and its
/// profiles' tools; and the incoming world, the image's exports, whose
/// profiles' tools are their patches' hooks.
#[derive(Debug, Default)]
pub struct World<'a> {
    pub name: &'a str,
    pub profiles: Vec<(&'a str, Vec<&'a str>)>,
    pub incoming: Vec<(&'a str, Vec<&'a str>)>,
    /// The runner's factories, for a script in one of its own patches.
    pub factories: Option<Vec<&'a str>>,
}

/// The module whose exports are the runner's factories.
const FACTORIES: &str = "iv:factories";

/// The prefix of the incoming world's modules and calls, in place of an
/// instance's name.
pub const INCOMING: &str = ".";

/// The name a script's call to `tool` of `profile` crosses to the host as.
pub fn call_name(profile: &str, tool: &str) -> String {
    format!("{profile}/{tool}")
}

/// Returns the module map Porffor's compiler reads: the script, with its
/// default export bound to a name the entry runs, `iv:host`,
/// `iv:middleware`, `iv:<instance>/<profile>` for each of `world`'s
/// profiles, `iv:./<profile>` for each of the incoming world's, and
/// `iv:factories` for a runner's script.
fn modules(source: &str, world: &World<'_>) -> Result<Value, CompileError> {
    const DEFAULT: &str = "export default";
    let at = source.find(DEFAULT).ok_or(CompileError::NoDefaultExport)?;
    let entry = format!(
        "{}const __iv_main ={}\n;import {{ run as __iv_run }} from \"iv:host\";\n__iv_run(__iv_main);\n",
        &source[..at],
        &source[at + DEFAULT.len()..]
    );
    let mut modules = serde_json::Map::new();
    modules.insert(ENTRY.to_owned(), entry.into());
    modules.insert(format!("{RUNTIME_ROOT}/node/iv:host.js"), HOST.into());
    modules.insert(
        format!("{RUNTIME_ROOT}/node/iv:middleware.js"),
        MIDDLEWARE.into(),
    );
    for (profile, tools) in &world.profiles {
        let module = profile_module(tools, |tool| call_name(profile, tool))?;
        modules.insert(
            format!("{RUNTIME_ROOT}/node/iv:{}/{profile}.js", world.name),
            module.into(),
        );
    }
    for (profile, hooks) in &world.incoming {
        // An export's hooks are the image's, not the script's to name: one
        // that isn't an identifier is left out rather than failing it.
        let hooks: Vec<&str> = hooks.iter().copied().filter(|h| is_identifier(h)).collect();
        let module = profile_module(&hooks, |hook| {
            call_name(&format!("{INCOMING}/{profile}"), hook)
        })?;
        modules.insert(
            format!("{RUNTIME_ROOT}/node/iv:{INCOMING}/{profile}.js"),
            module.into(),
        );
    }
    // Only where it's used, so another factory doesn't recompile the rest.
    if let Some(factories) = &world.factories
        && source.contains(FACTORIES)
    {
        modules.insert(
            format!("{RUNTIME_ROOT}/node/{FACTORIES}.js"),
            factories_module(factories).into(),
        );
    }
    Ok(json!({"entry": ENTRY, "modules": modules}))
}

/// Returns a profile's module: a function for each of `tools`, calling the
/// host by the name `call` gives it.
fn profile_module(tools: &[&str], call: impl Fn(&str) -> String) -> Result<String, CompileError> {
    // Aliased, so a tool may be named `call`.
    let mut module = String::from("import { call as __iv_call } from \"iv:host\";\n");
    for tool in tools {
        if !is_identifier(tool) {
            return Err(CompileError::ToolName((*tool).to_owned()));
        }
        module.push_str(&format!(
            "export const {tool} = args => __iv_call({}, args);\n",
            Value::from(call(tool))
        ));
    }
    Ok(module)
}

/// Returns the module exporting each of `factories` as its name, which `next`
/// takes. One that isn't an identifier is left out rather than failing the
/// script, as it may still be named by a string.
fn factories_module(factories: &[&str]) -> String {
    factories
        .iter()
        .filter(|name| is_identifier(name))
        .map(|name| format!("export const {name} = {};\n", Value::from(*name)))
        .collect()
}

/// Whether a script can import `name` by it.
fn is_identifier(name: &str) -> bool {
    const RESERVED: &[&str] = &[
        "await",
        "break",
        "case",
        "catch",
        "class",
        "const",
        "continue",
        "debugger",
        "default",
        "delete",
        "do",
        "else",
        "enum",
        "export",
        "extends",
        "false",
        "finally",
        "for",
        "function",
        "if",
        "import",
        "in",
        "instanceof",
        "let",
        "new",
        "null",
        "return",
        "static",
        "super",
        "switch",
        "this",
        "throw",
        "true",
        "try",
        "typeof",
        "var",
        "void",
        "while",
        "with",
        "yield",
    ];
    let mut chars = name.chars();
    chars
        .next()
        .is_some_and(|c| c.is_ascii_alphabetic() || c == '_' || c == '$')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '$')
        && !RESERVED.contains(&name)
}

/// Patches Porffor's C for wasi-libc, whose `mmap` refuses `MAP_NORESERVE`,
/// and sizes its heap.
pub(crate) fn patch_c(c: &str, arena: u32) -> Result<String, CompileError> {
    const WASI: &str = "#ifdef __wasi__\n// wasi's malloc-backed mmap";
    const ARENA: &str = "#define PORF_ARENA_RESERVE (1ull << 26)";
    if !c.contains(WASI) {
        return Err(CompileError::Shape("its wasi section"));
    }
    if !c.contains(ARENA) {
        return Err(CompileError::Shape("its wasi heap size"));
    }
    Ok(c
        .replacen(
            WASI,
            "#ifdef __wasi__\n#undef MAP_NORESERVE\n#define MAP_NORESERVE 0\n// wasi's malloc-backed mmap",
            1,
        )
        .replacen(ARENA, &format!("#define PORF_ARENA_RESERVE (1ull << {arena})"), 1))
}

/// Splits a job clang prints for `-###`: words in double quotes, in which
/// `\` escapes `"`, `\` and `$`.
fn unquote(line: &str) -> Vec<String> {
    let mut words = Vec::new();
    let mut chars = line.chars();
    while let Some(c) = chars.next() {
        match c {
            '"' => {
                let mut word = String::new();
                while let Some(c) = chars.next() {
                    match c {
                        '"' => break,
                        '\\' => word.extend(chars.next()),
                        c => word.push(c),
                    }
                }
                words.push(word);
            }
            ' ' => {}
            c => {
                let mut word = String::from(c);
                for c in chars.by_ref() {
                    if c == ' ' {
                        break;
                    }
                    word.push(c);
                }
                words.push(word);
            }
        }
    }
    words
}

/// Serializes `value` as JSON with every character past ASCII escaped, as
/// scripts copy strings as bytes.
pub(crate) fn ascii_json(value: &Value) -> String {
    let json = value.to_string();
    if json.is_ascii() {
        return json;
    }
    let mut out = String::with_capacity(json.len() + 16);
    for c in json.chars() {
        if c.is_ascii() {
            out.push(c);
        } else {
            let mut units = [0u16; 2];
            for unit in c.encode_utf16(&mut units) {
                out.push_str(&format!("\\u{unit:04x}"));
            }
        }
    }
    out
}

/// Identifies the toolchain's Porffor compiler by its size and modification
/// time, so rebuilding it recompiles scripts.
fn porfc_stamp(toolchain: &Toolchain) -> String {
    static STAMP: OnceLock<String> = OnceLock::new();
    STAMP
        .get_or_init(|| {
            std::fs::metadata(toolchain.dir().join("porfc.wasm"))
                .map(|meta| format!("{} {:?}", meta.len(), meta.modified().ok()))
                .unwrap_or_default()
        })
        .clone()
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_unquote_splits_jobs() {
        assert_eq!(
            unquote(r#" "" "clang" "-cc1" "-D" "A=\"b\"" "/work/main.c""#),
            ["", "clang", "-cc1", "-D", r#"A="b""#, "/work/main.c"]
        );
    }

    #[test]
    fn test_ascii_json_escapes_past_ascii() {
        assert_eq!(
            ascii_json(&json!({"s": "\u{e9}\u{2713}\u{1f600}"})),
            "{\"s\":\"\\u00e9\\u2713\\ud83d\\ude00\"}"
        );
    }

    #[test]
    fn test_modules_bind_the_default_export() {
        let world = World {
            name: "w",
            profiles: vec![("files", vec!["read_file"])],
            incoming: vec![("chat", vec!["start", "not-a-name"])],
            ..World::default()
        };
        let modules = modules("export default async () => 1;", &world).unwrap();
        let entry = modules["modules"][ENTRY].as_str().unwrap();
        assert!(
            entry.starts_with("const __iv_main = async () => 1;"),
            "{entry}"
        );
        let world = modules["modules"]["/@porffor-runtime/node/iv:w/files.js"]
            .as_str()
            .unwrap();
        assert!(
            world.contains(
                r#"export const read_file = args => __iv_call("files/read_file", args);"#
            )
        );
        // The incoming world's hooks, under `./`; a hook that isn't an
        // identifier is left out.
        let chat = modules["modules"]["/@porffor-runtime/node/iv:./chat.js"]
            .as_str()
            .unwrap();
        assert!(
            chat.contains(r#"export const start = args => __iv_call("./chat/start", args);"#),
            "{chat}"
        );
        assert!(!chat.contains("not-a-name"), "{chat}");
    }

    #[test]
    fn test_modules_export_the_runners_factories() {
        let world = World {
            factories: Some(vec!["vms", "my-vms"]),
            ..World::default()
        };
        let source = "import { vms } from \"iv:factories\";\nexport default () => vms;";
        let path = "/@porffor-runtime/node/iv:factories.js";
        let module = &modules(source, &world).unwrap()["modules"][path];
        assert_eq!(module, "export const vms = \"vms\";\n");
        // Not for a script that doesn't import it, nor for the image's.
        let unused = modules("export default 1;", &world).unwrap();
        assert!(unused["modules"].get(path).is_none());
        let image = modules(source, &World::default()).unwrap();
        assert!(image["modules"].get(path).is_none());
    }

    #[test]
    fn test_modules_need_a_default_export() {
        assert!(matches!(
            modules("export const f = 1;", &World::default()),
            Err(CompileError::NoDefaultExport)
        ));
    }

    #[test]
    fn test_modules_reject_tools_that_arent_identifiers() {
        assert!(matches!(
            modules(
                "export default 1;",
                &World {
                    name: "w",
                    profiles: vec![("p", vec!["read-file"])],
                    ..World::default()
                }
            ),
            Err(CompileError::ToolName(_))
        ));
        assert!(matches!(
            modules(
                "export default 1;",
                &World {
                    name: "w",
                    profiles: vec![("p", vec!["delete"])],
                    ..World::default()
                }
            ),
            Err(CompileError::ToolName(_))
        ));
    }
}
