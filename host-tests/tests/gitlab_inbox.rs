//! 用真实节点、真实插件进程和回环上的假 GitLab 验证评论任务的收件和回复。

use std::sync::{Arc, Mutex};
use std::time::Duration;

use anycon_daemon::{rpc::local_methods, testutil::TestDaemon};
use anycon_protocol::{
    integration::{
        IntegrationConnection, IntegrationDelivery, IntegrationDeliveryState, IntegrationInbox,
        IntegrationPluginManifest, IntegrationStatus,
    },
    methods, Todo,
};
use chrono::{DateTime, Utc};
use serde_json::{json, Value};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::{TcpListener, TcpStream},
    process::Command,
    time::{sleep, timeout},
};

const TOKEN: &str = "glpat-synthetic-test-token";
const TEST_TIMEOUT: Duration = Duration::from_secs(60);

#[derive(Default)]
struct GitLab {
    baselines: u32,
    comments: Value,
    notes: Vec<Value>,
    refused: u32,
}

type Shared = Arc<Mutex<GitLab>>;

#[tokio::test]
async fn polled_gitlab_comment_is_accepted_and_replied() {
    timeout(TEST_TIMEOUT, exercise()).await.expect("platform integration test timed out");
}

async fn exercise() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base_url = format!("http://{}", listener.local_addr().unwrap());
    let gitlab = Shared::default();
    let server = tokio::spawn(serve(listener, gitlab.clone()));

    let mut daemon = TestDaemon::start_with(&[], false).await;
    let package = tempfile::tempdir().unwrap();
    let package = package.path().join("gitlab");
    let result = Command::new(env!("CARGO_BIN_EXE_platform-plugin-under-test"))
        .args(["package", "gitlab"])
        .arg(&package)
        .kill_on_drop(true)
        .output()
        .await
        .unwrap();
    assert!(result.status.success());
    let mut node = daemon.local_cli_client();
    let manifest: IntegrationPluginManifest =
        node.call(&daemon, local_methods::INTEGRATION_INSTALL, json!({ "path": package })).await.unwrap();
    assert_eq!(manifest.id, "gitlab");
    let connection: IntegrationConnection = node
        .call(
            &daemon,
            local_methods::INTEGRATION_CONNECTION_PUT,
            json!({
                "plugin_id": "gitlab",
                "label": "Demo",
                "enabled": true,
                "capabilities": ["receive.poll", "reply.text"],
                "config": {"base_url": base_url, "project_id": "12", "allowed_senders": "45", "poll_interval": "5"},
                "secrets": {"access_token": TOKEN},
            }),
        )
        .await
        .unwrap();
    let _: Value = node
        .call(
            &daemon,
            local_methods::INTEGRATION_RULE_PUT,
            json!({
                "source_connection_id": connection.id,
                "event": "merge_request_comment.created",
                "action": "inbox",
                "filters": {},
            }),
        )
        .await
        .unwrap();

    wait_until(|| gitlab.lock().unwrap().baselines > 0).await;
    let now = Utc::now().format("%Y-%m-%dT%H:%M:%SZ").to_string();
    let comment = |id: u64, author: u64, body: &str| {
        json!({"action_name":"commented on", "created_at":now, "note":{
            "id":id, "body":body, "system":false, "noteable_type":"MergeRequest", "noteable_iid":7,
            "author":{"id":author}, "internal":false
        }})
    };
    gitlab.lock().unwrap().comments =
        json!([comment(2, 46, "/anycon Stranger task"), comment(1, 45, "/anycon Review synthetic output")]);

    let mut browser = daemon.hub_client("paired-test-browser", "Test browser");
    let item = loop {
        let mut inbox: IntegrationInbox = browser.call(&daemon, methods::INTEGRATION_INBOX, json!({})).await.unwrap();
        if !inbox.items.is_empty() {
            assert_eq!(inbox.items.len(), 1);
            break inbox.items.remove(0);
        }
        sleep(Duration::from_millis(100)).await;
    };
    assert_eq!(item.text.as_deref(), Some("Review synthetic output"));
    assert_eq!(item.sender.as_deref(), Some("45"));
    assert_eq!(item.source["project_id"], "12");
    assert_eq!(item.source["number"], "7");
    assert!(item.can_reply);

    let accept = json!({"id":item.id, "title":"Review synthetic output", "description":"Confirmed by test"});
    let _: Todo = browser.call(&daemon, methods::INTEGRATION_ACCEPT, &accept).await.unwrap();
    let delivery: IntegrationDelivery = browser
        .call(
            &daemon,
            methods::INTEGRATION_REPLY,
            json!({"id":item.id, "request_id":"reply-1", "text":"Done.\n/merge"}),
        )
        .await
        .unwrap();
    loop {
        let status: IntegrationStatus = node.call(&daemon, methods::INTEGRATION_STATUS, json!({})).await.unwrap();
        let state = status.deliveries.iter().find(|d| d.id == delivery.id).unwrap().state;
        if state == IntegrationDeliveryState::Sent {
            break;
        }
        assert!(matches!(state, IntegrationDeliveryState::Queued | IntegrationDeliveryState::Sending), "{state:?}");
        sleep(Duration::from_millis(100)).await;
    }
    {
        let gitlab = gitlab.lock().unwrap();
        assert_eq!(gitlab.notes, [json!({"body":"Done.\n\\/merge"})]);
        assert_eq!(gitlab.refused, 0);
    }
    daemon.stop().await;
    server.abort();
}

async fn wait_until(mut ready: impl FnMut() -> bool) {
    timeout(Duration::from_secs(20), async {
        while !ready() {
            sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("the fake GitLab did not see the expected request");
}

async fn serve(listener: TcpListener, gitlab: Shared) {
    loop {
        let (socket, _) = listener.accept().await.unwrap();
        tokio::spawn(answer(socket, gitlab.clone()));
    }
}

async fn answer(socket: TcpStream, gitlab: Shared) {
    let mut reader = BufReader::new(socket);
    let mut line = String::new();
    reader.read_line(&mut line).await.unwrap();
    let mut words = line.split_whitespace();
    let (Some(method), Some(target)) = (words.next(), words.next()) else { return };
    let (method, target) = (method.to_owned(), target.to_owned());
    let mut authorized = false;
    let mut length = 0;
    loop {
        let mut header = String::new();
        reader.read_line(&mut header).await.unwrap();
        let Some((name, value)) = header.trim_end().split_once(':') else { break };
        if name.eq_ignore_ascii_case("private-token") {
            authorized = value.trim() == TOKEN;
        } else if name.eq_ignore_ascii_case("content-length") {
            length = value.trim().parse().unwrap();
        }
    }
    let mut body = vec![0; length];
    reader.read_exact(&mut body).await.unwrap();

    let (status, data) = {
        let mut gitlab = gitlab.lock().unwrap();
        let path = target.strip_prefix("/api/v4/projects/12").unwrap_or("unknown");
        if !authorized {
            gitlab.refused += 1;
            ("401 Unauthorized", json!({}))
        } else if method == "POST" && path == "/merge_requests/7/notes" {
            gitlab.notes.push(serde_json::from_slice(&body).unwrap());
            ("201 Created", json!({"id":500}))
        } else if method == "GET" && path.is_empty() {
            gitlab.baselines += 1;
            ("200 OK", json!({"id":12}))
        } else if method == "GET" && path.starts_with("/events?action=commented&") {
            ("200 OK", if gitlab.comments.is_null() { json!([]) } else { gitlab.comments.clone() })
        } else if method == "GET" && (path.starts_with("/events?") || path.starts_with("/pipelines?")) {
            ("200 OK", json!([]))
        } else {
            ("404 Not Found", json!({}))
        }
    };
    let data = data.to_string();
    let date: DateTime<Utc> = Utc::now();
    let response = format!(
        "HTTP/1.1 {status}\r\nDate: {}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{data}",
        date.format("%a, %d %b %Y %H:%M:%S GMT"),
        data.len(),
    );
    let mut socket = reader.into_inner();
    // 节点停止时插件可能已经断开。
    let _ = socket.write_all(response.as_bytes()).await;
}
