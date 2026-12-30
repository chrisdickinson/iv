//! Every example in `examples/` builds, and links against each of its
//! runners, as the repo's own harness does. So does each `tui.kdl`, alone.
//! Linking compiles scripts, so it needs the script toolchain (`just
//! script-toolchain`), and is skipped without it.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use ivagent::{Image, MemoryStore, Registry, Services};
use ivconfig::{Config, RunnerConfig, assemble, build};
use ivscript::Toolchain;
use tokio::sync::broadcast;

/// Returns each example's directory, with the paths of its `runner*.kdl`s.
fn examples() -> Vec<(PathBuf, Vec<PathBuf>)> {
    let examples = Path::new(env!("CARGO_MANIFEST_DIR")).join("../examples");
    let entries = |dir: &Path| {
        let mut paths: Vec<_> = std::fs::read_dir(dir)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .collect();
        paths.sort();
        paths
    };
    entries(&examples)
        .into_iter()
        .filter(|path| path.is_dir())
        .map(|dir| {
            let runners = entries(&dir)
                .into_iter()
                .filter(|path| {
                    let name = path.file_name().unwrap().to_string_lossy();
                    name.starts_with("runner") && name.ends_with(".kdl")
                })
                .collect();
            (dir, runners)
        })
        .collect()
}

#[tokio::test]
async fn test_examples_build_and_link() {
    let toolchain = Toolchain::shared().is_ok();
    if !toolchain {
        eprintln!("not linking: no script toolchain");
    }
    let mut examples = examples();
    assert!(!examples.is_empty());
    let repo = Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
    examples.push((repo.clone(), vec![repo.join("runner.kdl")]));
    for (dir, runners) in examples {
        let config = Config::load_for(&dir.join("iv.kdl"), ivtui::INTERFACES).unwrap();
        build(&config).unwrap_or_else(|error| panic!("{}: {error}", dir.display()));
        assert!(!runners.is_empty(), "{} has no runner", dir.display());
        let own = Some(dir.join("tui.kdl")).filter(|path| path.exists());
        for path in runners.into_iter().chain(own) {
            let runner = RunnerConfig::load_for(&path, ivtui::INTERFACES).unwrap();
            if !toolchain {
                continue;
            }
            let services = Services {
                store: Arc::new(MemoryStore::default()),
                events: broadcast::channel(1).0,
                middleware: runner.middleware.clone().into(),
            };
            let mut registry = Registry::builtin();
            ivscript::register(&mut registry);
            ivtui::register(&mut registry);
            let linked = if path.ends_with("tui.kdl") {
                let factories = runner.factories();
                runner.link(&Image::default(), &services, &registry, &factories)
            } else {
                assemble(&config, &runner, &services, &registry)
            };
            let runtime = linked.unwrap_or_else(|error| panic!("{}: {error}", path.display()));
            runner
                .triggers(&runtime)
                .unwrap_or_else(|error| panic!("{}: {error}", path.display()));
        }
    }
}
