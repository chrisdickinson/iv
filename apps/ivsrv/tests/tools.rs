//! `ivsrv tools`, started as a runner's factory starts it.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use indexmap::IndexMap;
use ivagent::mcp::{McpServer, Transport};
use ivagent::{Connection, InstanceFactory, Remote, RemoteFactory, Route, Scope};
use ivcore::InstanceId;
use serde_json::{Value, json};

fn scratch(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("ivsrv-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// Runs `ivsrv tools <args>` in `dir`, keeping its state there.
fn tools(dir: &Path, args: &[&str]) -> McpServer {
    let state = dir.join("state").to_string_lossy().into_owned();
    McpServer::new(Transport::Stdio {
        command: env!("CARGO_BIN_EXE_ivsrv").to_owned(),
        args: ["tools"]
            .iter()
            .chain(args)
            .map(|&arg| arg.to_owned())
            .collect(),
        env: IndexMap::from([("IV_STATE_DIR".to_owned(), state)]),
        dir: dir.to_owned(),
    })
}

/// Returns `connection` for profile `interface` of `instance`.
fn routed(
    connection: &Arc<dyn Connection>,
    instance: InstanceId,
    interface: &str,
    config: Value,
) -> Arc<dyn Connection> {
    connection.routed(Route {
        instance,
        handle: Value::Null,
        profile: interface.to_lowercase(),
        interface: interface.to_owned(),
        binding: json!({}),
        config,
    })
}

#[tokio::test]
async fn test_copies_are_per_instance_and_go_when_disposed() {
    let dir = scratch("copies");
    std::fs::create_dir_all(dir.join("seed/sub")).unwrap();
    std::fs::write(dir.join("seed/sub/a.txt"), "seed").unwrap();
    let server = tools(&dir, &["--copy", "seed"]);
    let factory = RemoteFactory::new(Arc::new(server.clone()));
    factory.check().await.unwrap();
    let (one, two) = (InstanceId::generate(), InstanceId::generate());
    let mut handle = Value::Null;
    for instance in [one, two] {
        handle = factory.request(instance, "box", "Box").await.unwrap();
        factory.ready(instance, &handle).await.unwrap();
    }
    let connection = server.connect(&Scope::Runner).await.unwrap();
    // The runner's `root` is within the copy.
    let write = routed(&connection, one, "WriteFs", json!({"root": "sub"}));
    write
        .call("write_file", json!({"path": "a.txt", "content": "one"}))
        .await
        .unwrap();
    for (instance, content) in [(one, "one"), (two, "seed")] {
        let read = routed(&connection, instance, "ReadFs", json!({}));
        let read = read.call("read_file", json!({"path": "sub/a.txt"})).await;
        assert!(read.unwrap().to_string().contains(content));
    }
    let copies = dir.join("state/instances");
    assert_eq!(std::fs::read_dir(&copies).unwrap().count(), 2);
    for instance in [one, two, two] {
        factory.dispose(instance, &handle).await.unwrap();
    }
    assert_eq!(std::fs::read_dir(&copies).unwrap().count(), 0);
    assert_eq!(
        std::fs::read_to_string(dir.join("seed/sub/a.txt")).unwrap(),
        "seed"
    );
    // An id is only ever a name under there.
    let escape = json!({"instance": "../../seed", "handle": null});
    let error = connection.call("dispose", escape).await.unwrap_err();
    assert!(error.to_string().contains("isn't an instance's id"));
    std::fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn test_ending_the_server_ends_what_its_tools_run() {
    let dir = scratch("ending");
    let connection = tools(&dir, &[]).connect(&Scope::Runner).await.unwrap();
    let shell = routed(&connection, InstanceId::generate(), "Shell", json!({}));
    let command = "sleep 300 & echo $! > pid.new; mv pid.new pid; wait";
    let running = tokio::spawn(async move {
        let _ = shell.call("bash", json!({ "command": command })).await;
    });
    let within = Duration::from_secs(10);
    let pid = tokio::time::timeout(within, async {
        loop {
            match std::fs::read_to_string(dir.join("pid")) {
                Ok(pid) => return pid.trim().to_owned(),
                Err(_) => tokio::time::sleep(Duration::from_millis(10)).await,
            }
        }
    });
    let pid = pid.await.expect("the script starts");
    // As when the harness exits: nothing waits for the cancellation to be
    // sent.
    running.abort();
    drop(connection);
    let ended = async {
        // `kill -0` succeeds while it's running.
        let alive = format!("kill -0 {pid} 2>/dev/null");
        while std::process::Command::new("sh")
            .args(["-c", &alive])
            .status()
            .unwrap()
            .success()
        {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    };
    tokio::time::timeout(within, ended)
        .await
        .expect("`sleep` ends with the server");
    std::fs::remove_dir_all(dir).unwrap();
}
