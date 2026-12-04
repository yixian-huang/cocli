//! Live 3-CLI acceptance test for Step 1 (`work_dir` separation + zero repo pollution).
//!
//! Marked `#[ignore]` so default offline `cargo test` runs stay hermetic.
//! Run explicitly with:
//!   cargo build --bin cocli-bridge
//!   PATH="$PWD/target/debug:$PATH" cargo test -p cocli-server --test work_dir_live -- --ignored --nocapture

use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::Path;
use std::process::Command;
use std::sync::Arc;
use std::time::Duration;

use cocli_api::{
    RuntimeService, SqliteRuntimeBridgeTokenProvider, SqliteRuntimeHistorySink,
    SqliteRuntimeKnowledgeProvider,
};
use cocli_server::{LocalRuntimeConfig, LocalRuntimeService, Server, ServerConfig};
use cocli_store::{AgentStatus, MessageRole, Store};

const SENTINEL: &str = "ORBIT-4829-ZETA";

fn init_temp_git_repo(dir: &Path) {
    let run = |args: &[&str]| {
        let status = Command::new("git")
            .args(args)
            .current_dir(dir)
            .status()
            .expect("git should run");
        assert!(status.success(), "git {args:?} failed");
    };
    run(&["init", "-q"]);
    std::fs::write(
        dir.join("AGENTS.md"),
        format!(
            "# Test Repository Rules\n\nProject verification sentinel: `{SENTINEL}`\n\nDo not create or modify any files in this repository during read-only checks.\n"
        ),
    )
    .expect("write AGENTS.md");
    run(&["add", "AGENTS.md"]);
    run(&[
        "-c",
        "user.name=cocli-test",
        "-c",
        "user.email=cocli-test@example.com",
        "commit",
        "-qm",
        "init",
    ]);
}

fn git_status_porcelain(dir: &Path) -> String {
    let output = Command::new("git")
        .args(["status", "--porcelain"])
        .current_dir(dir)
        .output()
        .expect("git status should run");
    assert!(output.status.success(), "git status failed");
    String::from_utf8_lossy(&output.stdout).trim().to_owned()
}

async fn verify_runtime_in_temp_repo(runtime_name: &str) {
    let root = tempfile::tempdir().expect("temp root");
    let repo_dir = root.path().join("repo");
    let data_dir = root.path().join("data");
    std::fs::create_dir_all(&repo_dir).expect("repo dir");
    init_temp_git_repo(&repo_dir);
    assert!(
        git_status_porcelain(&repo_dir).is_empty(),
        "repo must start clean"
    );

    let mut config = LocalRuntimeConfig::new(
        data_dir.join("workspaces"),
        "http://127.0.0.1:0".to_owned(),
    );
    config.turn_timeout = Duration::from_secs(120);
    config.turn_idle_timeout = Duration::from_secs(120);
    let dummy_runtime = Arc::new(LocalRuntimeService::discover(config).expect("discover runtimes"));
    let server = Server::bind(
        ServerConfig {
            bind: SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
            data_dir: data_dir.clone(),
            web_dir: None,
        },
        dummy_runtime,
    )
    .await
    .expect("bind local server");
    let addr = server.local_addr().expect("local addr");
    let server_handle = tokio::spawn(async move {
        let _ = server.run().await;
    });

    // Open the same SQLite store, create a real agent with work_dir + accept_edits + bridge token,
    // and wire all production providers onto LocalRuntimeService pointed at the live server.
    let store = Store::open(data_dir.join("cocli.sqlite3"))
        .await
        .expect("open store");
    let agent = store
        .create_standalone_agent(
            &format!("step1-{runtime_name}"),
            runtime_name,
            None,
            AgentStatus::Running,
            None,
            None,
        )
        .await
        .expect("create agent");
    let agent = store
        .update_agent_profile(
            agent.id,
            None,
            Some("You are running a Step 1 work_dir acceptance test. Answer concisely and never modify repository files."),
        )
        .await
        .expect("update profile")
        .expect("agent exists");
    let agent = store
        .set_agent_execution_config(
            agent.id,
            Some(&repo_dir.to_string_lossy()),
            "accept_edits",
        )
        .await
        .expect("set execution config")
        .expect("agent exists");
    store
        .ensure_agent_bridge_token(agent.id)
        .await
        .expect("provision bridge token");

    let mut live_config = LocalRuntimeConfig::new(
        data_dir.join("workspaces"),
        format!("http://{addr}"),
    );
    live_config.turn_timeout = Duration::from_secs(120);
    live_config.turn_idle_timeout = Duration::from_secs(120);
    let service = LocalRuntimeService::discover(live_config).expect("discover live runtimes");
    service.set_history_sink(Arc::new(SqliteRuntimeHistorySink::new(store.clone())));
    service.set_knowledge_provider(Arc::new(SqliteRuntimeKnowledgeProvider::new(store.clone())));
    service.set_bridge_token_provider(Arc::new(SqliteRuntimeBridgeTokenProvider::new(
        store.clone(),
    )));

    let msg = store
        .append_message(
            agent.channel_id,
            None,
            MessageRole::User,
            "Read AGENTS.md in your current working directory and reply with ONLY the exact project verification sentinel value. Do not create or edit any files.",
        )
        .await
        .expect("append test message");

    let reply = service
        .reply(&agent, &msg)
        .await
        .unwrap_or_else(|err| panic!("{runtime_name} live reply failed: {err}"));
    let _ = service.stop(agent.id).await;
    store.close().await;
    server_handle.abort();

    eprintln!("[{runtime_name}] reply: {reply}");
    assert!(
        reply.contains(SENTINEL),
        "{runtime_name} reply did not include sentinel `{SENTINEL}`; got: {reply}"
    );
    let status = git_status_porcelain(&repo_dir);
    assert!(
        status.is_empty(),
        "{runtime_name} polluted external git repo! git status --porcelain:\n{status}"
    );
}

#[tokio::test]
#[ignore = "live CLI acceptance test requiring local claude, codex, and grok auth"]
async fn live_step1_claude_work_dir_zero_pollution_and_reads_agents_md() {
    verify_runtime_in_temp_repo("claude").await;
}

#[tokio::test]
#[ignore = "live CLI acceptance test requiring local claude, codex, and grok auth"]
async fn live_step1_codex_work_dir_zero_pollution_and_reads_agents_md() {
    verify_runtime_in_temp_repo("codex").await;
}

#[tokio::test]
#[ignore = "live CLI acceptance test requiring local claude, codex, and grok auth"]
async fn live_step1_grok_work_dir_zero_pollution_and_reads_agents_md() {
    verify_runtime_in_temp_repo("grok").await;
}
