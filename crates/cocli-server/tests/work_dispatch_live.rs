//! Live acceptance for Step 2: Claude assistant dispatches Codex onto a real git repo.
//!
//! Marked `#[ignore]` so default offline `cargo test` runs stay hermetic.
//! Run explicitly with:
//!   cargo build --bin cocli-bridge
//!   PATH="$PWD/target/debug:$PATH" cargo test -p cocli-server --test work_dispatch_live -- --ignored --nocapture

use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::Path;
use std::process::Command;
use std::sync::Arc;
use std::time::Duration;

use cocli_server::{LocalRuntimeConfig, LocalRuntimeService, Server, ServerConfig};

const FEATURE_PHRASE: &str = "红杉树-2026";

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
            "# 项目说明\n\n本仓库的项目代号是：{FEATURE_PHRASE}\n\n回答关于本仓库的问题时请勿创建或修改任何文件。\n"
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

#[tokio::test]
#[ignore = "live acceptance requiring local claude + codex auth"]
async fn live_step2_claude_dispatches_codex_and_is_woken_with_result() {
    let root = tempfile::tempdir().expect("temp root");
    let repo_dir = root.path().join("repo");
    let data_dir = root.path().join("data");
    std::fs::create_dir_all(&repo_dir).expect("repo dir");
    init_temp_git_repo(&repo_dir);
    let repo_canon = std::fs::canonicalize(&repo_dir).expect("canon");

    let port = {
        let l = std::net::TcpListener::bind("127.0.0.1:0").expect("reserve port");
        l.local_addr().expect("addr").port()
    };
    let mut cfg = LocalRuntimeConfig::new(data_dir.join("workspaces"), format!("http://127.0.0.1:{port}"));
    cfg.turn_timeout = Duration::from_secs(240);
    cfg.turn_idle_timeout = Duration::from_secs(240);
    let probe = Arc::new(LocalRuntimeService::discover(cfg).expect("discover"));
    let server = Server::bind(
        ServerConfig {
            bind: SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), port),
            data_dir: data_dir.clone(),
            web_dir: None,
        },
        probe,
    )
    .await
    .expect("bind");
    let addr = server.local_addr().expect("addr");
    let handle = tokio::spawn(async move {
        let _ = server.run().await;
    });
    let base = format!("http://{addr}");
    let client = reqwest_like::Client::new(&base);

    let (_, assistant) = client
        .json(
            "POST",
            "/api/agents",
            serde_json::json!({
                "name": "chief",
                "runtime": "claude",
                "instructions": "You are a dispatcher. For any request about a repository on disk, call the work_dispatch tool (runtime codex, dir = the given absolute path, brief = a self-contained task) and then end your turn. When a [work:...] result arrives, relay its key findings to the user briefly."
            }),
        )
        .await;
    let assistant_id = assistant["id"].as_str().expect("id").to_owned();
    client
        .json(
            "PUT",
            "/api/settings/assistant",
            serde_json::json!({"assistant_agent_id": assistant_id}),
        )
        .await;
    client
        .json(
            "POST",
            &format!("/api/agents/{assistant_id}/messages"),
            serde_json::json!({"content": format!(
                "请把这个仓库交给 codex 处理：目录 {}。让它读取 AGENTS.md，并汇报里面写的项目代号，不要修改任何文件。",
                repo_canon.display()
            )}),
        )
        .await;

    let deadline = std::time::Instant::now() + Duration::from_secs(420);
    let mut final_reply = String::new();
    let mut dispatch_status = String::new();
    while std::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_secs(3)).await;
        let (_, d) = client
            .json("GET", &format!("/api/work/dispatches?assistant_agent_id={assistant_id}"), serde_json::Value::Null)
            .await;
        let first = d["dispatches"].as_array().and_then(|a| a.first()).cloned();
        if let Some(first) = first {
            dispatch_status = first["status"].as_str().unwrap_or_default().to_owned();
        }
        let (_, msgs) = client
            .json("GET", &format!("/api/agents/{assistant_id}/messages"), serde_json::Value::Null)
            .await;
        let list = msgs.as_array().cloned().unwrap_or_default();
        let wake_seen = list.iter().any(|m| m["content"].as_str().unwrap_or_default().starts_with("[work:"));
        if dispatch_status == "done" && wake_seen {
            if let Some(m) = list.iter().rev().find(|m| {
                m["agent_id"].as_str() == Some(assistant_id.as_str())
                    && m["content"].as_str().unwrap_or_default().contains(FEATURE_PHRASE)
            }) {
                final_reply = m["content"].as_str().unwrap_or_default().to_owned();
                break;
            }
        }
    }
    if final_reply.is_empty() {
        let (_, msgs) = client
            .json("GET", &format!("/api/agents/{assistant_id}/messages"), serde_json::Value::Null)
            .await;
        eprintln!("messages at timeout: {msgs}");
    }
    handle.abort();
    eprintln!("dispatch status: {dispatch_status}\nassistant final: {final_reply}");
    assert_eq!(dispatch_status, "done");
    assert!(final_reply.contains(FEATURE_PHRASE), "assistant was not woken with result");
    assert!(git_status_porcelain(&repo_dir).is_empty(), "repo polluted");
}

mod reqwest_like {
    //! Tiny blocking-free JSON client over std TCP to avoid a new dev-dependency.
    use std::io::{Read, Write};
    use std::net::TcpStream;

    pub struct Client(String);
    impl Client {
        pub fn new(base: &str) -> Self {
            Self(base.trim_start_matches("http://").to_owned())
        }
        pub async fn json(&self, method: &str, path: &str, body: serde_json::Value) -> (u16, serde_json::Value) {
            let addr = self.0.clone();
            let method = method.to_owned();
            let path = path.to_owned();
            tokio::task::spawn_blocking(move || {
                let payload = if body.is_null() { String::new() } else { body.to_string() };
                let mut s = TcpStream::connect(&addr).expect("connect");
                write!(s, "{method} {path} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{payload}", payload.len()).expect("write");
                let mut raw = Vec::new();
                s.read_to_end(&mut raw).expect("read");
                let text = String::from_utf8_lossy(&raw).into_owned();
                let (head, rest) = text.split_once("\r\n\r\n").unwrap_or((&text, ""));
                let status = head.split_whitespace().nth(1).and_then(|c| c.parse().ok()).unwrap_or(0);
                let body = if head.to_ascii_lowercase().contains("transfer-encoding: chunked") {
                    let mut out = String::new();
                    let mut r = rest;
                    while let Some((len, tail)) = r.split_once("\r\n") {
                        let n = usize::from_str_radix(len.trim(), 16).unwrap_or(0);
                        if n == 0 { break; }
                        out.push_str(&tail[..n]);
                        r = &tail[n + 2..];
                    }
                    out
                } else { rest.to_owned() };
                (status, serde_json::from_str(&body).unwrap_or(serde_json::Value::Null))
            })
            .await
            .expect("join")
        }
    }
}
