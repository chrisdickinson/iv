//! Lending a harness the files where its client is, which `ivsrv tools` reads
//! there.

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use ivagent::server::protocol::{
    CreateInstance, InstanceRef, LendInstance, Lifetime, Notice, StartCall,
};
use ivagent::server::{Client, Host, Identity, Notices};
use ivagent::{MemoryStore, Side};
use ivconfig::{Config, RunnerConfig};
use ivcore::CallOutcome;
use ivsrv::{Harness, LIMIT};
use serde_json::{Value, json};

const IMAGE: &str = r#"
world Desk {
    profile files "ReadFs"
    profile nvim "Neovim" optional=#true
}
input desk "Desk" optional=#true
export {
    profile read "patch:read" { passing desk "desk" }
}
patch read {
    input desk "Desk" optional=#true
    hook start {
        param path "string"
        out "read"
    }
    call read "desk/files/read_file" {
        success "success"
        error "error"
    }
    terminal success { returns "any" }
    terminal error { param error "string" }
}
"#;

/// A `tui.kdl` that lends the files beside it, but for `secret.txt`.
const TUI: &str = r#"
world Desk {
    profile files "ReadFs"
    profile nvim "Neovim"
}
instance desk "Desk"
factory here {
    command "IVSRV" "tools"
    makes "*"
}
lend desk

middleware {
    intercept "runner/desk/files/read_file" caller="loan" invoke="patch:guard"
}
patch guard {
    hook start {
        param arguments "any"
        out "check"
    }
    script check {
        param arguments "any"
        returns "object" {
            param arguments "any"
        }
        source "export default ({ arguments: given }) => { if (given.path === 'secret.txt') throw new Error('not that one'); return { arguments: given }; }"
        success "next"
        error "error"
    }
    next next {
        success "success"
        error "error"
    }
    terminal success { returns "any" }
    terminal error { param error "string" }
}
"#;

/// Calls the image's `read` in `instance`, returning which terminal it left by
/// and what with.
async fn read(
    (client, notices): &mut (Client, Notices),
    instance: &InstanceRef,
    path: &str,
) -> (String, Value) {
    let start = StartCall {
        instance: instance.clone(),
        side: Side::Image,
        profile: "read".to_owned(),
        hook: "start".into(),
        input: json!({"path": path}),
        session: None,
        caller: None,
    };
    let root = client.request(start).await.unwrap();
    let ended = async {
        loop {
            if let Notice::Ended {
                root: ended,
                outcome,
                ..
            } = notices.recv().await.unwrap()
                && ended == root
            {
                return outcome;
            }
        }
    };
    match tokio::time::timeout(Duration::from_secs(20), ended).await {
        Ok(CallOutcome::Returned { terminal, data }) => (terminal.to_string(), data),
        other => panic!("{other:?}"),
    }
}

async fn host(harness: anyhow::Result<Harness>) -> Arc<Host> {
    harness.unwrap().host(LIMIT).await.unwrap()
}

#[tokio::test]
async fn test_an_image_reads_the_files_its_client_lends() {
    let dir = std::env::temp_dir().join(format!("ivsrv-lending-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("a.txt"), "on my laptop").unwrap();
    std::fs::write(dir.join("secret.txt"), "hunter2").unwrap();

    let image = Config::parse_for(IMAGE, Path::new("iv.kdl"), ivtui::INTERFACES).unwrap();
    let image = ivconfig::build(&image).unwrap();
    // It has neither files of its own nor a factory.
    let runner = RunnerConfig::parse("", Path::new("runner.kdl")).unwrap();
    let store = Arc::new(MemoryStore::default());
    let server = host(Harness::link(&image, runner, store, None)).await;

    let tui = TUI.replace("IVSRV", env!("CARGO_BIN_EXE_ivsrv"));
    let tui = RunnerConfig::parse_for(&tui, &dir.join("tui.kdl"), ivtui::INTERFACES).unwrap();
    assert_eq!((&*tui.lends[0].instance, &tui.lends[0].to), ("desk", &None));
    let own = host(Harness::own(tui, true)).await;
    let (own_client, _notices) = own.connect(Identity::local(), "test").await.unwrap();
    let lifetime = Lifetime::Connection;
    let create = CreateInstance { lifetime };
    let desk = own_client.request(create).await.unwrap();

    let mut connected = server.connect(Identity::local(), "test").await.unwrap();
    let inputs = connected.0.welcome().inputs.clone();
    let instance = &desk.info.instance;
    let (lender, _news) = ivtui::lender(&own, instance, ["desk"], &inputs).await;
    let lends = lender.offers(&inputs);
    let lend = LendInstance { lifetime, lends };
    let (attached, secrets) = connected.0.request(lend).await.unwrap();
    let lent = attached.info.instance;
    let lending = lender.lend(connected.0.clone(), &lent, &secrets);

    let (terminal, data) = read(&mut connected, &lent, "a.txt").await;
    assert_eq!(terminal, "success", "{data}");
    assert!(data.to_string().contains("on my laptop"), "{data}");
    let (terminal, data) = read(&mut connected, &lent, "secret.txt").await;
    assert_eq!(terminal, "error");
    assert!(data["error"].as_str().unwrap().contains("not that one"));
    lending.stop().await;

    // Lent nothing, it goes without.
    let alone = connected.0.request(CreateInstance { lifetime }).await;
    let alone = alone.unwrap().info.instance;
    let (terminal, _) = read(&mut connected, &alone, "a.txt").await;
    assert_eq!(terminal, "error");

    assert!(server.shutdown(Duration::from_secs(10)).await);
    assert!(own.shutdown(Duration::from_secs(10)).await);
    std::fs::remove_dir_all(&dir).unwrap();
}
