//! GitLab 轮询和回复的规则。时间用 tokio 的虚拟时钟，GitLab 用假的响应。

use std::time::Duration;

use anycon_protocol::integration::{IntegrationPluginOpen, IntegrationPluginPoll};
use chrono::{DateTime, FixedOffset};
use http::{HeaderValue, Method};
use tokio::time::{advance, Instant};

use super::*;
use crate::api::{FakeResponse, RecordedRequests};
use crate::plugin::Platform;

/// 2023-11-14T22:13:20Z。
const NOW: i64 = 1_700_000_000;
const TOKEN: &str = "glpat-synthetic-token";

fn map(values: &[(&str, &str)]) -> IntegrationFields {
    values.iter().map(|(key, value)| (key.to_string(), value.to_string())).collect()
}

fn open_with(
    capabilities: &[Capability],
    config: &[(&str, &str)],
    token: &str,
) -> Result<(Connection, String), crate::plugin::InvalidConnection> {
    Connection::open(
        Platform::GitLab,
        IntegrationPluginOpen {
            connection_id: "synthetic".into(),
            capabilities: capabilities.to_vec(),
            config: map(config),
            secrets: map(&[("access_token", token)]),
            cursor: None,
        },
    )
}

const BOTH: [Capability; 2] = [Capability::ReceivePoll, Capability::ReplyText];
const CONFIG: [(&str, &str); 3] =
    [("base_url", "https://gitlab.example.com"), ("project_id", "12"), ("allowed_senders", "45, 67")];

fn mock_with(
    capabilities: &[Capability],
    config: &[(&str, &str)],
    responses: impl IntoIterator<Item = FakeResponse>,
) -> (Connection, RecordedRequests) {
    let (mut connection, _) = open_with(capabilities, config, TOKEN).unwrap();
    let (api, requests) = Api::with_fake(responses);
    connection.api = api;
    (connection, requests)
}

fn mock(responses: impl IntoIterator<Item = FakeResponse>) -> (Connection, RecordedRequests) {
    mock_with(&BOTH, &CONFIG, responses)
}

fn date(time: i64) -> String {
    DateTime::from_timestamp(time, 0).unwrap().format("%a, %d %b %Y %H:%M:%S GMT").to_string()
}

fn utc(time: i64) -> String {
    DateTime::from_timestamp(time, 0).unwrap().format("%Y-%m-%dT%H:%M:%SZ").to_string()
}

fn raw(status: u16, headers: &[(&'static str, &str)], body: impl Into<Vec<u8>>) -> FakeResponse {
    let headers = headers.iter().map(|(k, v)| (k.parse().unwrap(), HeaderValue::from_str(v).unwrap())).collect();
    FakeResponse::Raw {
        status: StatusCode::from_u16(status).unwrap(),
        headers,
        body: body.into(),
        delay: Duration::ZERO,
    }
}

fn ok(body: Value) -> FakeResponse {
    raw(200, &[("date", &date(NOW))], body.to_string())
}

fn more(body: Value, next: u32) -> FakeResponse {
    raw(200, &[("date", &date(NOW)), ("x-next-page", &next.to_string())], body.to_string())
}

fn empty() -> FakeResponse {
    ok(json!([]))
}

fn delayed(response: FakeResponse, seconds: u64) -> FakeResponse {
    match response {
        FakeResponse::Raw { status, headers, body, .. } => {
            FakeResponse::Raw { status, headers, body, delay: Duration::from_secs(seconds) }
        }
        other => other,
    }
}

fn cursor(start: i64, at: i64) -> String {
    json!({"v":1, "start":start, "at":at, "n":1}).to_string()
}

fn position(cursor: &str) -> (i64, i64) {
    let value: Value = serde_json::from_str(cursor).unwrap();
    assert_eq!(value["v"], 1);
    (value["start"].as_i64().unwrap(), value["at"].as_i64().unwrap())
}

/// 一轮正常读取用的游标：起点很早，上次读到一分钟前。
fn recent() -> String {
    cursor(NOW - 10_000, NOW - 60)
}

async fn poll(connection: &mut Connection, cursor: Option<&str>) -> IntegrationPluginPollResult {
    connection.poll(IntegrationPluginPoll { cursor: cursor.map(str::to_owned) }).await.unwrap()
}

/// 取完这一轮的所有批次。
async fn poll_round(connection: &mut Connection, cursor: &str) -> IntegrationPluginPollResult {
    let mut result = poll(connection, Some(cursor)).await;
    while position(result.cursor.as_deref().unwrap()).1 != NOW {
        let next = poll(connection, result.cursor.as_deref()).await;
        result.events.extend(next.events);
        result.cursor = next.cursor;
    }
    result
}

fn paths(requests: &RecordedRequests) -> Vec<String> {
    requests
        .lock()
        .unwrap()
        .iter()
        .map(|r| r.uri.path_and_query().unwrap().as_str().replacen("/api/v4/projects/12", "", 1))
        .collect()
}

fn ids(result: &IntegrationPluginPollResult) -> Vec<&str> {
    result.events.iter().map(|e| e.id.as_str()).collect()
}

fn mr(action: &str, iid: u64, time: i64) -> Value {
    json!({"id":1, "action_name":action, "target_iid":iid, "target_type":"MergeRequest", "created_at":utc(time)})
}

fn note(id: u64, body: &str) -> Value {
    json!({"action_name":"commented on", "created_at":utc(NOW - 30), "target_type":"Note", "note":{
        "id":id, "body":body, "system":false, "noteable_type":"MergeRequest", "noteable_iid":7,
        "author":{"id":45}, "internal":false, "confidential":false
    }})
}

fn with(mut value: Value, pointer: &str, replacement: Value) -> Value {
    *value.pointer_mut(pointer).unwrap() = replacement;
    value
}

#[test]
fn base_url_is_normalized_or_refused() {
    for (input, expected) in [
        ("https://gitlab.example.com", "https://gitlab.example.com"),
        ("https://gitlab.example.com///", "https://gitlab.example.com"),
        ("HTTPS://GitLab.Example.COM/GitLab/", "https://gitlab.example.com/GitLab"),
        ("https://example.com:8443/a/b", "https://example.com:8443/a/b"),
        ("https://[2001:db8::1]/gitlab", "https://[2001:db8::1]/gitlab"),
        ("http://127.0.0.1:8080", "http://127.0.0.1:8080"),
        ("http://[::1]:8080/gitlab", "http://[::1]:8080/gitlab"),
        ("http://LocalHost", "http://localhost"),
        ("https://example.com/a..b", "https://example.com/a..b"),
    ] {
        assert_eq!(base_url(input).as_deref(), Some(expected), "{input}");
    }
    let long = format!("https://example.com/{}", "a".repeat(180));
    assert_eq!(long.len(), 200);
    assert!(base_url(&long).is_some());
    assert!(base_url(&format!("{long}a")).is_none());
    for input in [
        "",
        "gitlab.example.com",
        "ftp://example.com",
        "http://example.com",
        "http://127.0.0.2",
        "http://localhost.example.com",
        "http://127.0.0.1.example.com",
        "https://user@example.com",
        "https://user:pass@example.com",
        "https://example.com?a=1",
        "https://example.com/?",
        "https://example.com#x",
        "https://example.com/gitlab#",
        "https://",
        "https:///gitlab",
        "https://:443",
        "https://example.com:0",
        "https://example.com:70000",
        "https://example.com:",
        "https://example.com/..",
        "https://example.com/a/../b",
        "https://example.com/%2E%2e/b",
        "https://exa mple.com",
        "https://example.com\\@other.example.com",
        " https://example.com",
        "https://例子.example.com",
        "https://[nonsense]",
    ] {
        assert!(base_url(input).is_none(), "{input}");
    }
}

#[tokio::test]
async fn settings_are_checked_without_requests() {
    let account = |base: &str| open_with(&BOTH, &[("base_url", base), ("project_id", "12")], TOKEN).map(|c| c.1);
    let expected = "https://gitlab.example.com#12";
    assert_eq!(account("https://gitlab.example.com").unwrap(), expected);
    assert_eq!(account("HTTPS://GITLAB.example.com/").unwrap(), expected);
    assert!(account("http://gitlab.example.com").is_err());

    let check = |capabilities: &[Capability], key: &str, value: &str| {
        let mut config = map(&CONFIG);
        config.insert(key.into(), value.into());
        let config: Vec<_> = config.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();
        open_with(capabilities, &config, TOKEN).is_ok()
    };
    for value in ["5", "30", "3600"] {
        assert!(check(&BOTH, "poll_interval", value), "{value}");
    }
    for value in ["4", "3601", "0", "-5", "05", "+30", "30s", "1.5"] {
        assert!(!check(&BOTH, "poll_interval", value), "{value}");
        assert!(check(&[Capability::ReplyText], "poll_interval", value), "{value}");
    }
    for value in ["anycon", "fix_it", &"a".repeat(32)] {
        assert!(check(&BOTH, "command", value), "{value}");
    }
    for value in ["todo", "Anycon", "/anycon", "a b", "a1", "a-b", &"a".repeat(33)] {
        assert!(!check(&BOTH, "command", value), "{value}");
        assert!(check(&[Capability::ReplyText], "command", value), "{value}");
    }
    for value in ["0", "012", "-1", "abc", "group/project"] {
        assert!(!check(&BOTH, "project_id", value), "{value}");
    }
    for token in ["", "with space", "line\nbreak", "令牌", &"a".repeat(513)] {
        assert!(open_with(&BOTH, &CONFIG, token).is_err(), "{token:?}");
    }
    assert!(open_with(&BOTH, &CONFIG, &"a".repeat(512)).is_ok());
    assert!(open_with(&[Capability::SendText], &CONFIG, TOKEN).is_err());
    assert!(open_with(&[Capability::ReceiveHttp], &CONFIG, TOKEN).is_err());
}

#[tokio::test(start_paused = true)]
async fn first_poll_only_records_the_server_time() {
    let (mut connection, requests) = mock([ok(json!({"id":12}))]);
    let result = poll(&mut connection, None).await;
    assert!(result.events.is_empty());
    assert_eq!(position(result.cursor.as_deref().unwrap()), (NOW, NOW));
    assert_eq!(paths(&requests), [""]);
    let requests = requests.lock().unwrap();
    assert_eq!(requests[0].method, Method::GET);
    assert_eq!(requests[0].uri.to_string(), "https://gitlab.example.com/api/v4/projects/12");
    assert_eq!(requests[0].headers["private-token"], TOKEN);
    assert!(requests[0].headers["private-token"].is_sensitive());
    assert_eq!(requests[0].headers["user-agent"], "anycon-plugins");
}

#[tokio::test(start_paused = true)]
async fn an_unreadable_cursor_starts_over() {
    for bad in ["", "older-format", r#"{"v":2,"start":1,"at":1,"n":1}"#, r#"{"v":1,"start":-1,"at":1,"n":1}"#] {
        let (mut connection, requests) = mock([ok(json!({"id":12}))]);
        let result = poll(&mut connection, Some(bad)).await;
        assert!(result.events.is_empty());
        assert_eq!(position(result.cursor.as_deref().unwrap()), (NOW, NOW), "{bad}");
        assert_eq!(paths(&requests), [""]);
    }
}

#[tokio::test(start_paused = true)]
async fn a_round_reads_three_lists_with_a_wider_date_hint() {
    let (mut connection, requests) = mock([empty(), empty(), empty()]);
    let result = poll(&mut connection, Some(&recent())).await;
    assert!(result.events.is_empty());
    // 没有事件时游标也前进。
    assert_eq!(position(result.cursor.as_deref().unwrap()), (NOW - 10_000, NOW));
    assert_eq!(
        paths(&requests),
        [
            "/events?target_type=merge_request&after=2023-11-12&per_page=100&page=1",
            "/events?action=commented&after=2023-11-12&per_page=100&page=1",
            "/pipelines?status=failed&order_by=updated_at&sort=desc&updated_after=2023-11-14T22:10:20Z&per_page=100&page=1",
        ]
    );
}

#[tokio::test(start_paused = true)]
async fn merge_request_actions_become_signals_from_oldest_to_newest() {
    let offset = DateTime::from_timestamp(NOW - 40, 0)
        .unwrap()
        .with_timezone(&FixedOffset::east_opt(8 * 3600).unwrap())
        .format("%Y-%m-%dT%H:%M:%S.250%:z")
        .to_string();
    assert!(offset.ends_with("+08:00"));
    let (mut connection, _) = mock([
        ok(json!([
            mr("approved", 4, NOW - 10),
            mr("closed", 3, NOW - 20),
            mr("accepted", 2, NOW - 30),
            with(mr("opened", 1, 0), "/created_at", json!(offset)),
            mr("updated", 5, NOW - 40),
            with(mr("opened", 6, NOW - 40), "/target_iid", json!(null)),
        ])),
        empty(),
        empty(),
    ]);
    let result = poll(&mut connection, Some(&recent())).await;
    let names: Vec<_> = result.events.iter().map(|e| e.name.as_str()).collect();
    assert_eq!(
        names,
        ["merge_request.opened", "merge_request.merged", "merge_request.closed", "merge_request.approved"]
    );
    let first = &result.events[0];
    assert_eq!(first.occurred_at_ms, Some((NOW - 40) as u64 * 1000 + 250));
    assert_eq!(first.id, format!("mr:1:opened:{}", (NOW - 40) * 1000 + 250));
    assert_eq!(first.fields, map(&[("project_id", "12"), ("number", "1")]));
    assert!(first.kind == Kind::Signal);
    assert!(
        first.business_key.is_none() && first.text.is_none() && first.sender.is_none() && first.reply_ref.is_none()
    );
}

async fn read_merge_requests(start: i64, at: i64, times: &[i64]) -> (Vec<u64>, (i64, i64)) {
    let items: Vec<_> = times.iter().enumerate().map(|(i, time)| mr("opened", i as u64 + 1, *time)).collect();
    let (mut connection, _) = mock([ok(json!(items)), empty(), empty()]);
    let result = poll(&mut connection, Some(&cursor(start, at))).await;
    let mut numbers: Vec<u64> = result.events.iter().map(|e| e.fields["number"].parse().unwrap()).collect();
    numbers.sort_unstable();
    (numbers, position(result.cursor.as_deref().unwrap()))
}

#[tokio::test(start_paused = true)]
async fn each_round_overlaps_two_minutes_but_not_past_the_start_or_seven_days() {
    let at = NOW - 1000;
    let (numbers, next) = read_merge_requests(NOW - 10_000, at, &[at - 119, at - 120, at - 121]).await;
    assert_eq!(numbers, [1, 2]);
    assert_eq!(next, (NOW - 10_000, NOW));

    let (numbers, _) = read_merge_requests(at - 10, at, &[at - 10, at - 11]).await;
    assert_eq!(numbers, [1]);

    let week = 7 * DAY;
    let (numbers, _) = read_merge_requests(NOW - 60 * DAY, NOW - 30 * DAY, &[NOW - week, NOW - week - 1]).await;
    assert_eq!(numbers, [1]);
}

#[tokio::test(start_paused = true)]
async fn a_server_clock_set_back_is_reread_with_an_earlier_date() {
    let (mut connection, requests) =
        mock([empty(), ok(json!([mr("opened", 1, NOW - 120), mr("opened", 2, NOW - 121)])), empty(), empty()]);
    let result = poll(&mut connection, Some(&cursor(NOW - 10_000, NOW + 10 * DAY))).await;
    assert_eq!(result.events.len(), 1);
    assert_eq!(position(result.cursor.as_deref().unwrap()), (NOW - 10_000, NOW));
    let paths = paths(&requests);
    assert!(paths[0].contains("target_type=merge_request&after=2023-11-22"), "{paths:?}");
    assert!(paths[1].contains("target_type=merge_request&after=2023-11-12&per_page=100&page=1"), "{paths:?}");
    assert_eq!(paths.len(), 4);

    // 起点也不能在现在之后。
    let (mut connection, _) = mock([empty(), empty(), empty(), empty()]);
    let result = poll(&mut connection, Some(&cursor(NOW + DAY, NOW + 10 * DAY))).await;
    assert_eq!(position(result.cursor.as_deref().unwrap()), (NOW, NOW));
}

#[tokio::test(start_paused = true)]
async fn pages_follow_the_header_and_stop_after_an_old_record() {
    let (mut connection, requests) = mock([
        more(json!([mr("opened", 1, NOW - 10)]), 2),
        more(json!([mr("opened", 2, NOW - 20_000), mr("opened", 3, NOW - 30)]), 3),
        more(json!([note(1, "/anycon one")]), 2),
        raw(200, &[("date", &date(NOW)), ("x-next-page", "")], "[]"),
        more(json!([{"id":9, "updated_at":utc(NOW - 20_000)}]), 2),
    ]);
    let result = poll_round(&mut connection, &recent()).await;
    assert_eq!(result.events.len(), 3);
    let paths = paths(&requests);
    assert_eq!(paths.len(), 5, "{paths:?}");
    assert!(paths[1].contains("target_type=merge_request") && paths[1].ends_with("&page=2"));
    assert!(paths[3].contains("action=commented") && paths[3].ends_with("&page=2"));
    assert!(paths[4].starts_with("/pipelines?"));
}

#[tokio::test(start_paused = true)]
async fn one_list_is_limited_to_50000_records() {
    let responses = (1..=500).map(|page| more(json!([]), page + 1)).chain([empty(), empty()]);
    let (mut connection, requests) = mock(responses);
    assert!(poll(&mut connection, Some(&recent())).await.cursor.is_some());
    assert_eq!(requests.lock().unwrap().len(), 502);
}

#[tokio::test(start_paused = true)]
async fn the_next_page_is_the_one_named_by_the_header() {
    let (mut connection, requests) = mock([more(json!([]), 3), empty(), empty(), empty()]);
    poll(&mut connection, Some(&recent())).await;
    assert!(paths(&requests)[1].ends_with("&per_page=100&page=3"));
}

fn full_page(first: u64) -> Value {
    json!((first..first + 100).map(|iid| mr("opened", iid, NOW - 30)).collect::<Vec<_>>())
}

#[tokio::test(start_paused = true)]
async fn a_full_page_without_a_next_page_header_is_followed() {
    let (mut connection, requests) = mock([ok(full_page(1)), ok(full_page(101)), empty(), empty(), empty()]);
    let result = poll(&mut connection, Some(&recent())).await;
    assert_eq!(result.events.len(), 128);
    let paths = paths(&requests);
    assert!(paths[1].contains("merge_request") && paths[1].ends_with("&page=2"), "{paths:?}");
    assert!(paths[2].contains("merge_request") && paths[2].ends_with("&page=3"), "{paths:?}");
    assert!(paths[3].contains("commented"));

    // 满页里遇到旧记录就不再读。
    let mut old = full_page(1);
    old[99]["created_at"] = json!(utc(NOW - 20_000));
    let (mut connection, requests) = mock([ok(old), empty(), empty()]);
    poll(&mut connection, Some(&recent())).await;
    assert_eq!(requests.lock().unwrap().len(), 3);
}

/// 让时钟走过重试的等待，直到这次调用有结果。
async fn until_done(connection: &mut Connection, cursor: &str) -> Result<IntegrationPluginPollResult, PollFailed> {
    loop {
        advance(Duration::from_secs(8)).await;
        let result = connection.poll(IntegrationPluginPoll { cursor: Some(cursor.to_owned()) }).await?;
        if result.cursor.is_some() {
            return Ok(result);
        }
    }
}

fn sizes(requests: &RecordedRequests) -> Vec<(u32, u32)> {
    paths(requests)
        .iter()
        .filter_map(|path| path.split_once("&per_page=")?.1.split_once("&page="))
        .map(|(size, page)| (size.parse().unwrap(), page.parse().unwrap()))
        .collect()
}

#[tokio::test(start_paused = true)]
async fn an_interrupted_page_is_reread_smaller_and_grows_back() {
    // 第 2 页读不到：缩成 10 条、再缩成 1 条，读到整百处恢复。
    let mut responses = vec![more(json!([]), 2), FakeResponse::Dropped, FakeResponse::Timeout];
    responses.extend((101..=200).map(|page| more(json!([]), page + 1)));
    responses.extend([empty(), empty(), empty()]);
    let (mut connection, requests) = mock(responses);
    until_done(&mut connection, &recent()).await.unwrap();
    let sizes = sizes(&requests);
    assert_eq!(&sizes[..4], [(100, 1), (100, 2), (10, 11), (1, 101)], "{sizes:?}");
    assert_eq!(sizes[4], (1, 102));
    assert_eq!(sizes[102], (1, 200));
    assert_eq!(sizes[103], (100, 3));

    // 按 10 条读时到了整百处也恢复。
    let mut responses = vec![FakeResponse::Dropped];
    responses.extend((1..=10).map(|page| more(json!([]), page + 1)));
    responses.extend([empty(), empty(), empty()]);
    let (mut connection, requests) = mock(responses);
    until_done(&mut connection, &recent()).await.unwrap();
    let sizes = self::sizes(&requests);
    assert_eq!(sizes[1], (10, 1));
    assert_eq!(sizes[10], (10, 10));
    assert_eq!(sizes[11], (100, 2));
    assert_eq!(sizes[12], (100, 1), "the next list starts with full pages");
}

#[tokio::test(start_paused = true)]
async fn a_connection_failure_does_not_shrink_the_page() {
    let (mut connection, requests) = mock([FakeResponse::Refused, empty(), empty(), empty()]);
    until_done(&mut connection, &recent()).await.unwrap();
    assert_eq!(sizes(&requests)[..2], [(100, 1), (100, 1)]);
}

#[tokio::test(start_paused = true)]
async fn only_allowed_new_commands_on_merge_requests_become_messages() {
    let comments = json!([
        note(1, "/anycon fix the export"),
        with(note(2, "  /anycon\r\nsecond line"), "/target_type", json!("DiffNote")),
        with(note(3, "/anycon system"), "/note/system", json!(true)),
        with(note(4, "/anycon issue"), "/note/noteable_type", json!("Issue")),
        with(note(5, "/anycon stranger"), "/note/author/id", json!(46)),
        note(6, "please /anycon later"),
        note(7, "/anycons no"),
        note(8, "/anycon"),
        note(9, "/todo no"),
        with(note(10, "/anycon deleted"), "/note", json!(null)),
        with(note(11, "/anycon internal"), "/note/internal", json!(true)),
        with(note(12, "/anycon confidential"), "/note/confidential", json!(true)),
        with(note(13, "/anycon second sender"), "/note/author/id", json!(67)),
        note(14, &format!("/anycon {}", "a".repeat(8193))),
    ]);
    let (mut connection, _) = mock([empty(), ok(comments.clone()), empty()]);
    let result = poll(&mut connection, Some(&recent())).await;
    assert_eq!(ids(&result), ["note:1", "note:2", "note:11", "note:12", "note:13"]);
    let first = &result.events[0];
    assert_eq!(first.name, "merge_request_comment.created");
    assert!(first.kind == Kind::Message);
    assert_eq!(first.text.as_deref(), Some("fix the export"));
    assert_eq!(first.sender.as_deref(), Some("45"));
    assert_eq!(first.reply_ref.as_deref(), Some("7"));
    assert_eq!(first.fields, map(&[("project_id", "12"), ("number", "7"), ("comment_id", "1")]));
    assert_eq!(first.occurred_at_ms, Some((NOW - 30) as u64 * 1000));
    let replies: Vec<_> = result.events.iter().map(|e| e.reply_ref.is_some()).collect();
    assert_eq!(replies, [true, true, false, false, true]);

    let (mut connection, _) = mock_with(&[Capability::ReceivePoll], &CONFIG, [empty(), ok(comments), empty()]);
    let result = poll(&mut connection, Some(&recent())).await;
    assert_eq!(result.events.len(), 5);
    assert!(result.events.iter().all(|e| e.reply_ref.is_none()));
}

#[tokio::test(start_paused = true)]
async fn comments_are_not_requested_without_allowed_senders() {
    let (mut connection, requests) = mock_with(&BOTH, &CONFIG[..2], [empty(), empty()]);
    poll(&mut connection, Some(&recent())).await;
    let paths = paths(&requests);
    assert_eq!(paths.len(), 2);
    assert!(paths.iter().all(|p| !p.contains("commented")));
}

fn listed(id: u64, updated: i64) -> Value {
    json!({"id":id, "status":"failed", "updated_at":utc(updated)})
}

fn detail(reference: &str, finished: Option<i64>) -> FakeResponse {
    ok(json!({"status":"failed", "ref":reference, "finished_at":finished.map(utc), "created_at":utc(NOW - 90)}))
}

#[tokio::test(start_paused = true)]
async fn failed_pipelines_are_confirmed_by_their_details() {
    let long = "b".repeat(513);
    let pipelines: Vec<_> = (1..=9).map(|id| listed(id, NOW - 10)).collect();
    let (mut connection, requests) = mock([
        empty(),
        empty(),
        ok(json!(pipelines)),
        detail("main", Some(NOW - 50)),
        detail("refs/merge-requests/12/head", None),
        detail("refs/merge-requests/13/merge", Some(NOW - 40)),
        detail("refs/merge-requests/14/train", Some(NOW - 30)),
        ok(json!({"status":"success", "ref":"main", "finished_at":utc(NOW - 20)})),
        detail("main", Some(NOW - 181)),
        raw(404, &[], "{}"),
        detail(&long, Some(NOW - 20)),
        detail("refs/merge-requests/abc/head", Some(NOW - 10)),
    ]);
    let result = poll(&mut connection, Some(&recent())).await;
    let ms = |time: i64| time * 1000;
    assert_eq!(
        ids(&result),
        [
            format!("pipeline:2:{}", ms(NOW - 90)),
            format!("pipeline:1:{}", ms(NOW - 50)),
            format!("pipeline:3:{}", ms(NOW - 40)),
            format!("pipeline:4:{}", ms(NOW - 30)),
            format!("pipeline:8:{}", ms(NOW - 20)),
            format!("pipeline:9:{}", ms(NOW - 10)),
        ]
    );
    let numbers: Vec<_> = result.events.iter().map(|e| e.fields.get("number").map(String::as_str)).collect();
    assert_eq!(numbers, [Some("12"), None, Some("13"), Some("14"), None, None]);
    assert_eq!(result.events[1].fields, map(&[("project_id", "12"), ("pipeline_id", "1"), ("ref", "main")]));
    assert!(!result.events[4].fields.contains_key("ref"));
    assert_eq!(result.events[1].name, "pipeline.failed");
    assert!(result.events[1].kind == Kind::Signal);
    assert_eq!(paths(&requests)[3], "/pipelines/1");
}

#[tokio::test(start_paused = true)]
async fn pipeline_details_are_cached_until_the_pipeline_changes_or_disappears() {
    let (mut connection, requests) = mock([
        // 第一轮读详情。
        empty(),
        empty(),
        ok(json!([listed(1, NOW - 10)])),
        detail("main", Some(NOW - 50)),
        // 第二轮没有变化，不再请求。
        empty(),
        empty(),
        ok(json!([listed(1, NOW - 10)])),
        // 第三轮重跑后再次失败。
        empty(),
        empty(),
        ok(json!([listed(1, NOW - 5)])),
        detail("main", Some(NOW - 6)),
        // 第四轮列表里没有它，缓存丢掉；第五轮再出现时重新读。
        empty(),
        empty(),
        empty(),
        empty(),
        empty(),
        ok(json!([listed(1, NOW - 5)])),
        detail("main", Some(NOW - 6)),
    ]);
    let mut cursor = recent();
    let mut seen = Vec::new();
    for _ in 0..5 {
        advance(Duration::from_secs(30)).await;
        let result = poll(&mut connection, Some(&cursor)).await;
        seen.push(result.events.iter().map(|e| e.id.clone()).collect::<Vec<_>>());
        cursor = result.cursor.unwrap();
    }
    let first = vec![format!("pipeline:1:{}", (NOW - 50) * 1000)];
    let again = vec![format!("pipeline:1:{}", (NOW - 6) * 1000)];
    assert_eq!(seen, [first.clone(), first, again.clone(), Vec::new(), again]);
    assert_eq!(paths(&requests).iter().filter(|p| *p == "/pipelines/1").count(), 3);
}

/// 一页给出全部条目。满页之后插件会再读一页，所以合并请求列表有两个响应。
fn many(count: u64) -> [FakeResponse; 4] {
    let items: Vec<_> = (1..=count).rev().map(|i| mr("opened", i, NOW - 100 + (i / 10) as i64)).collect();
    [ok(json!(items)), empty(), empty(), empty()]
}

#[tokio::test(start_paused = true)]
async fn large_rounds_are_split_and_reread_after_an_old_cursor() {
    let (mut connection, requests) = mock(many(300).into_iter().chain(many(300)));
    let start = recent();
    let first = poll(&mut connection, Some(&start)).await;
    let first_cursor = first.cursor.clone().unwrap();
    assert_eq!(first.events.len(), 128);
    assert_eq!(position(&first_cursor), position(&start));
    let second = poll(&mut connection, Some(&first_cursor)).await;
    let second_cursor = second.cursor.clone().unwrap();
    assert_eq!(second.events.len(), 128);
    assert_eq!(position(&second_cursor), position(&start));
    assert_eq!(requests.lock().unwrap().len(), 4);

    // 第二批没有被节点收下：传回第一批的游标，从那里重新读，不接着发第三批。
    let again = poll(&mut connection, Some(&first_cursor)).await;
    assert_eq!(requests.lock().unwrap().len(), 8);
    assert_eq!(ids(&again), ids(&first));
    let second_again = poll(&mut connection, again.cursor.as_deref()).await;
    assert_eq!(ids(&second_again), ids(&second));
    let last = poll(&mut connection, second_again.cursor.as_deref()).await;
    assert_eq!(last.events.len(), 44);
    assert_eq!(position(last.cursor.as_deref().unwrap()), (NOW - 10_000, NOW));

    let mut cursors = vec![start, first_cursor, second_cursor];
    cursors.extend([again.cursor.unwrap(), second_again.cursor.unwrap(), last.cursor.unwrap()]);
    let count = cursors.len();
    cursors.sort();
    cursors.dedup();
    assert_eq!(cursors.len(), count);
}

#[tokio::test(start_paused = true)]
async fn long_comments_are_split_by_encoded_size() {
    let body = format!("/anycon x{}", "\u{1}".repeat(8000));
    let notes: Vec<_> = (1..=50).map(|id| note(id, &body)).collect();
    let (mut connection, _) = mock([empty(), ok(json!(notes)), empty()]);
    let mut cursor = recent();
    let mut total = 0;
    let mut batches = 0;
    while total < 50 {
        let result = poll(&mut connection, Some(&cursor)).await;
        assert!(!result.events.is_empty() && result.events.len() < 128);
        assert!(serde_json::to_vec(&result).unwrap().len() <= 1024 * 1024);
        total += result.events.len();
        batches += 1;
        cursor = result.cursor.unwrap();
    }
    assert!(batches >= 3);
    assert_eq!(position(&cursor).1, NOW);
}

#[tokio::test(start_paused = true)]
async fn no_request_is_made_before_the_interval_passes() {
    let (mut connection, requests) =
        mock_with(&BOTH, &[CONFIG[0], CONFIG[1], ("poll_interval", "90")], [ok(json!({"id":12})), empty(), empty()]);
    let baseline = poll(&mut connection, None).await.cursor.unwrap();
    let began = Instant::now();
    advance(Duration::from_secs(89)).await;
    let waiting = poll(&mut connection, Some(&baseline)).await;
    assert!(waiting.events.is_empty() && waiting.cursor.is_none());
    // 没到时间直接返回，不在插件里睡眠。
    assert_eq!(began.elapsed(), Duration::from_secs(89));
    assert_eq!(requests.lock().unwrap().len(), 1);
    advance(Duration::from_secs(1)).await;
    assert!(poll(&mut connection, Some(&baseline)).await.cursor.is_some());
    assert_eq!(requests.lock().unwrap().len(), 3);
}

#[tokio::test(start_paused = true)]
async fn rate_limits_pause_and_then_continue_the_same_round() {
    for (header, wait) in [(Some("120"), 120), (None, 60), (Some("0"), 1), (Some("999999"), 3600)] {
        let headers: Vec<_> = header.map(|value| ("retry-after", value)).into_iter().collect();
        let (mut connection, requests) =
            mock([ok(json!([mr("opened", 1, NOW - 10)])), raw(429, &headers, "slow down"), empty(), empty()]);
        let cursor = recent();
        let limited = poll(&mut connection, Some(&cursor)).await;
        assert!(limited.events.is_empty() && limited.cursor.is_none());
        advance(Duration::from_millis(wait * 1000 - 1)).await;
        assert!(poll(&mut connection, Some(&cursor)).await.cursor.is_none());
        assert_eq!(requests.lock().unwrap().len(), 2, "{header:?}");
        advance(Duration::from_millis(1)).await;
        let result = poll(&mut connection, Some(&cursor)).await;
        assert_eq!(result.events.len(), 1);
        let paths = paths(&requests);
        assert_eq!(paths.len(), 4);
        assert!(paths[2].contains("action=commented"), "{paths:?}");
    }
}

#[tokio::test(start_paused = true)]
async fn a_rate_limit_holds_for_the_baseline_and_after_a_cursor_change() {
    let (mut connection, requests) =
        mock([raw(429, &[("retry-after", "30")], ""), ok(json!({"id":12})), raw(429, &[], "")]);
    assert!(poll(&mut connection, None).await.cursor.is_none());
    assert!(poll(&mut connection, None).await.cursor.is_none());
    assert_eq!(requests.lock().unwrap().len(), 1);
    advance(Duration::from_secs(30)).await;
    assert!(poll(&mut connection, None).await.cursor.is_some());

    // 节点没有收下基线游标，马上重来，遇到限流后换别的游标也要等。
    assert!(poll(&mut connection, None).await.cursor.is_none());
    assert_eq!(requests.lock().unwrap().len(), 3);
    assert!(poll(&mut connection, Some(&recent())).await.cursor.is_none());
    assert_eq!(requests.lock().unwrap().len(), 3);
}

#[tokio::test(start_paused = true)]
async fn a_slow_gitlab_is_read_across_several_calls() {
    let (mut connection, requests) = mock([
        delayed(empty(), 10),
        delayed(empty(), 10),
        delayed(ok(json!([listed(1, NOW - 10), listed(2, NOW - 10)])), 14),
        delayed(detail("main", Some(NOW - 50)), 14),
        delayed(detail("main", Some(NOW - 40)), 14),
    ]);
    let cursor = recent();
    let mut counts = Vec::new();
    let result = loop {
        let called = Instant::now();
        let result = poll(&mut connection, Some(&cursor)).await;
        assert!(called.elapsed() < Duration::from_secs(35));
        counts.push(requests.lock().unwrap().len());
        if result.cursor.is_some() {
            break result;
        }
        assert!(result.events.is_empty());
    };
    assert_eq!(counts, [2, 4, 5]);
    assert_eq!(result.events.len(), 2);
}

const SECRET: &str = "platform response with synthetic-secret";

fn assert_fixed(error: PollFailed) {
    assert_eq!(error.to_string(), "GitLab request failed");
    assert_eq!(format!("{error:?}"), "PollFailed");
}

#[tokio::test(start_paused = true)]
async fn a_refused_request_fails_at_once_and_drops_the_round() {
    for status in [301, 302, 400, 401, 403, 404, 410, 422] {
        for baseline in [false, true] {
            let location = [("location", "https://other.example.com")];
            let (mut connection, requests) = mock([raw(status, &location, SECRET)]);
            let cursor = (!baseline).then(recent);
            let Err(error) = connection.poll(IntegrationPluginPoll { cursor }).await else {
                panic!("{status} should fail")
            };
            assert_fixed(error);
            assert_eq!(requests.lock().unwrap().len(), 1);
        }
    }
    let (mut connection, requests) = mock([empty(), raw(401, &[], ""), empty(), empty(), empty()]);
    let cursor = recent();
    assert!(connection.poll(IntegrationPluginPoll { cursor: Some(cursor.clone()) }).await.is_err());
    assert!(poll(&mut connection, Some(&cursor)).await.cursor.is_some());
    assert!(paths(&requests)[2].contains("target_type=merge_request"));
}

fn unreadable() -> Vec<fn() -> FakeResponse> {
    vec![
        || raw(408, &[], SECRET),
        || raw(500, &[], SECRET),
        || raw(503, &[], SECRET),
        || raw(200, &[("date", &date(NOW))], SECRET),
        || raw(200, &[("date", &date(NOW))], r#"{"message":"not a list"}"#),
        || ok(json!(vec![json!({"target_iid":"x"}); 10])),
        || raw(200, &[("date", &date(NOW)), ("x-next-page", "next")], "[]"),
        || more(json!([]), 1),
        || FakeResponse::Refused,
        || FakeResponse::Dropped,
        || FakeResponse::Timeout,
    ]
}

#[tokio::test(start_paused = true)]
async fn an_unreadable_response_is_retried_three_times() {
    for failure in unreadable() {
        let (mut connection, requests) = mock((0..4).map(|_| failure()));
        let cursor = recent();
        for (attempt, wait) in [2, 4, 8].into_iter().enumerate() {
            let result = poll(&mut connection, Some(&cursor)).await;
            assert!(result.events.is_empty() && result.cursor.is_none());
            advance(Duration::from_millis(wait * 1000 - 1)).await;
            assert!(poll(&mut connection, Some(&cursor)).await.cursor.is_none());
            assert_eq!(requests.lock().unwrap().len(), attempt + 1);
            advance(Duration::from_millis(1)).await;
        }
        let Err(error) = connection.poll(IntegrationPluginPoll { cursor: Some(cursor) }).await else {
            panic!("the fourth failure should be reported")
        };
        assert_fixed(error);
        assert_eq!(requests.lock().unwrap().len(), 4);
    }
}

#[tokio::test(start_paused = true)]
async fn the_baseline_is_retried_the_same_way() {
    let (mut connection, requests) = mock([raw(502, &[], ""), FakeResponse::Refused, ok(json!({"id":12}))]);
    assert!(poll(&mut connection, None).await.cursor.is_none());
    advance(Duration::from_secs(2)).await;
    assert!(poll(&mut connection, None).await.cursor.is_none());
    advance(Duration::from_secs(4)).await;
    assert!(poll(&mut connection, None).await.cursor.is_some());
    assert_eq!(requests.lock().unwrap().len(), 3);
}

#[tokio::test(start_paused = true)]
async fn a_usable_response_keeps_the_round_and_resets_the_count() {
    let failed = || raw(500, &[], "");
    let (mut connection, requests) = mock([
        failed(),
        failed(),
        failed(),
        ok(json!([mr("opened", 1, NOW - 10)])),
        failed(),
        failed(),
        failed(),
        empty(),
        empty(),
    ]);
    let result = until_done(&mut connection, &recent()).await.unwrap();
    assert_eq!(result.events.len(), 1);
    let paths = paths(&requests);
    assert_eq!(paths.iter().filter(|p| p.contains("target_type")).count(), 4, "{paths:?}");
}

/// 三个列表，两条要读详情的流水线。
fn with_two_pipelines() -> Vec<FakeResponse> {
    vec![ok(json!([mr("opened", 1, NOW - 10)])), empty(), ok(json!([listed(1, NOW - 10), listed(2, NOW - 10)]))]
}

#[tokio::test(start_paused = true)]
async fn a_detail_that_keeps_failing_is_skipped_only_when_gitlab_answers() {
    let failed = || raw(500, &[], "");
    let mut responses = with_two_pipelines();
    responses.extend([failed(), failed(), failed(), failed()]);
    responses.extend([raw(429, &[("retry-after", "5")], ""), ok(json!({"id":12})), detail("main", Some(NOW - 50))]);
    let (mut connection, requests) = mock(responses);
    let result = until_done(&mut connection, &recent()).await.unwrap();
    let kept: Vec<_> = ids(&result).into_iter().map(|id| id.rsplit_once(':').unwrap().0.to_owned()).collect();
    assert_eq!(kept, ["pipeline:2", "mr:1:opened"]);
    assert_eq!(position(result.cursor.as_deref().unwrap()).1, NOW);
    let paths = paths(&requests);
    assert_eq!(&paths[3..], ["/pipelines/1", "/pipelines/1", "/pipelines/1", "/pipelines/1", "", "", "/pipelines/2"]);
}

#[tokio::test(start_paused = true)]
async fn a_detail_failure_while_gitlab_is_down_skips_nothing() {
    let probes: [fn() -> FakeResponse; 4] =
        [|| raw(500, &[], ""), || raw(401, &[], ""), || FakeResponse::Refused, || FakeResponse::Timeout];
    for probe in probes {
        let mut responses = with_two_pipelines();
        responses.extend((0..4).map(|_| raw(503, &[], "")));
        responses.push(probe());
        let (mut connection, requests) = mock(responses);
        let Err(error) = until_done(&mut connection, &recent()).await else { panic!("the round should fail") };
        assert_fixed(error);
        let paths = paths(&requests);
        assert_eq!(paths.len(), 8);
        assert_eq!(paths[7], "");
    }
}

#[tokio::test(start_paused = true)]
async fn a_refused_or_hidden_detail_is_not_retried() {
    let mut responses = with_two_pipelines();
    responses.push(raw(401, &[], ""));
    let (mut connection, _) = mock(responses);
    assert!(connection.poll(IntegrationPluginPoll { cursor: Some(recent()) }).await.is_err());

    let mut responses = with_two_pipelines();
    responses.extend([raw(403, &[], ""), raw(404, &[], "")]);
    let (mut connection, _) = mock(responses);
    assert_eq!(poll(&mut connection, Some(&recent())).await.events.len(), 1);
}

#[tokio::test]
async fn polling_needs_the_capability() {
    let (mut connection, requests) = mock_with(&[Capability::ReplyText], &CONFIG, []);
    assert!(!connection.polls());
    assert!(connection.poll(IntegrationPluginPoll { cursor: None }).await.is_err());
    assert!(requests.lock().unwrap().is_empty());
}

fn answer(reference: &str, text: &str) -> IntegrationPluginSend {
    IntegrationPluginSend {
        delivery_id: "delivery-1".into(),
        text: text.into(),
        target: None,
        reply_ref: Some(reference.into()),
    }
}

#[tokio::test]
async fn reply_posts_one_note_with_quick_actions_escaped() {
    let (connection, requests) = mock_with(
        &BOTH,
        &[("base_url", "https://example.com/gitlab/"), ("project_id", "12")],
        [raw(201, &[], r#"{"id":99,"body":"ignored"}"#)],
    );
    for reference in ["", "0", "07", "+7", "-7", "7/notes", "7?x=1", " 7"] {
        assert!(matches!(connection.send(answer(reference, "text")).await, Outcome::Failed), "{reference}");
    }
    let targeted = IntegrationPluginSend { target: Some(map(&[])), reply_ref: None, ..answer("7", "text") };
    assert!(matches!(connection.send(targeted).await, Outcome::Failed));
    assert!(requests.lock().unwrap().is_empty());
    let result = connection.send(answer("7", "done\r\n/merge")).await;
    assert!(matches!(result, Outcome::Sent { external_id: Some(id) } if id == "99"));
    let requests = requests.lock().unwrap();
    assert_eq!(requests[0].method, Method::POST);
    assert_eq!(requests[0].uri.to_string(), "https://example.com/gitlab/api/v4/projects/12/merge_requests/7/notes");
    assert_eq!(requests[0].headers["private-token"], TOKEN);
    assert!(requests[0].headers["private-token"].is_sensitive());
    assert_eq!(requests[0].headers["content-type"], "application/json");
    assert_eq!(requests[0].data, json!({"body":"done\n\\/merge"}));
}

#[test]
fn quick_actions_are_escaped_line_by_line() {
    for (input, expected) in [
        ("/merge", "\\/merge"),
        ("/close\n/approve", "\\/close\n\\/approve"),
        ("  /merge now", "  \\/merge now"),
        ("\t/MERGE\t", "\t\\/MERGE\t"),
        ("/target_branch main", "\\/target_branch main"),
        ("text\r\n/merge\r\nmore", "text\n\\/merge\nmore"),
        ("/mer\rge", "\\/merge"),
        ("\r/merge", "\\/merge"),
        ("/loc\u{212a}", "\\/loc\u{212a}"),
        ("/usr/bin/env", "/usr/bin/env"),
        ("/merge.", "/merge."),
        ("/merge2", "/merge2"),
        ("/", "/"),
        ("// comment", "// comment"),
        ("/ merge", "/ merge"),
        ("run /merge", "run /merge"),
        ("\\/merge", "\\/merge"),
        ("plain\n\ntext\n", "plain\n\ntext\n"),
    ] {
        assert_eq!(escape_quick_actions(input), expected, "{input:?}");
    }
}

#[tokio::test(start_paused = true)]
async fn each_reply_status_has_one_outcome() {
    let send = |response| async move {
        let (connection, _) = mock([response]);
        connection.send(answer("7", "text")).await
    };
    let status = |code, body: &str| raw(code, &[], body);
    assert!(matches!(send(status(201, r#"{"id":1}"#)).await, Outcome::Sent { .. }));
    for response in [status(201, "{}"), status(201, r#"{"id":0}"#), status(201, "not json"), status(200, r#"{"id":1}"#)]
    {
        assert!(matches!(send(response).await, Outcome::Uncertain));
    }
    assert!(matches!(send(status(202, "")).await, Outcome::Uncertain));
    assert!(matches!(send(status(401, "")).await, Outcome::Unauthorized));
    assert!(matches!(send(status(403, r#"{"error":"insufficient_scope"}"#)).await, Outcome::Unauthorized));
    let granular = status(403, r#"{"error":"insufficient_granular_scope"}"#);
    assert!(matches!(send(granular).await, Outcome::Unauthorized));
    for code in [301, 302, 400, 403, 404, 409, 422] {
        let response = status(code, r#"{"message":"403 Forbidden"}"#);
        assert!(matches!(send(response).await, Outcome::Failed), "{code}");
    }
    let limited = raw(429, &[("retry-after", "7")], "");
    assert!(matches!(send(limited).await, Outcome::Retry { retry_after_ms: Some(7000) }));
    assert!(matches!(send(status(429, "")).await, Outcome::Retry { retry_after_ms: Some(60_000) }));
    for code in [500, 502, 503] {
        assert!(matches!(send(status(code, "")).await, Outcome::Uncertain), "{code}");
    }
    let began = Instant::now();
    assert!(matches!(send(FakeResponse::Timeout).await, Outcome::Uncertain));
    assert_eq!(began.elapsed(), Duration::from_secs(8));
    assert!(matches!(send(FakeResponse::Refused).await, Outcome::Retry { retry_after_ms: Some(5000) }));
}

#[tokio::test(start_paused = true)]
async fn hidden_pipelines_leave_merge_requests_and_comments_working() {
    for status in [403, 404] {
        let (mut connection, requests) =
            mock([ok(json!([mr("opened", 1, NOW - 10)])), ok(json!([note(1, "/anycon task")])), raw(status, &[], "")]);
        let result = poll_round(&mut connection, &recent()).await;
        assert_eq!(result.events.len(), 2, "{status}");
        assert_eq!(position(result.cursor.as_deref().unwrap()), (NOW - 10_000, NOW));
        assert_eq!(requests.lock().unwrap().len(), 3);

        let (mut connection, _) = mock([
            empty(),
            empty(),
            ok(json!([listed(1, NOW - 10), listed(2, NOW - 10)])),
            raw(status, &[], ""),
            detail("main", Some(NOW - 50)),
        ]);
        let result = poll(&mut connection, Some(&recent())).await;
        assert_eq!(ids(&result), [format!("pipeline:2:{}", (NOW - 50) * 1000)]);
    }
    // 其他列表的 403 仍然是失败。
    for responses in [vec![raw(403, &[], "")], vec![empty(), raw(403, &[], "")]] {
        let (mut connection, _) = mock(responses);
        assert!(connection.poll(IntegrationPluginPoll { cursor: Some(recent()) }).await.is_err());
    }
    let (mut connection, _) = mock([empty(), empty(), raw(401, &[], "")]);
    assert!(connection.poll(IntegrationPluginPoll { cursor: Some(recent()) }).await.is_err());
}

#[tokio::test(start_paused = true)]
async fn a_malformed_record_is_skipped_alone() {
    let (mut connection, _) = mock([
        ok(json!([with(mr("opened", 1, NOW - 10), "/target_iid", json!("one")), "text", mr("opened", 2, NOW - 10)])),
        ok(json!([
            with(note(1, "/anycon a"), "/note/author", json!({})),
            with(note(2, "/anycon b"), "/note/author/id", json!("45")),
            note(3, "/anycon c"),
        ])),
        ok(json!([{"updated_at":utc(NOW - 10)}, null, listed(4, NOW - 10)])),
        detail("main", Some(NOW - 50)),
    ]);
    let result = poll_round(&mut connection, &recent()).await;
    let kept: Vec<_> = ids(&result).into_iter().map(|id| id.rsplit_once(':').unwrap().0.to_owned()).collect();
    assert_eq!(kept, ["pipeline:4", "mr:2:opened", "note"]);
}

#[tokio::test(start_paused = true)]
async fn a_few_malformed_records_alone_on_a_page_do_not_hold_the_cursor() {
    for count in [1, 9] {
        let bad = vec![with(note(1, "/anycon a"), "/note/author", json!({})); count];
        let (mut connection, requests) = mock([empty(), ok(json!(bad)), empty()]);
        let result = poll(&mut connection, Some(&recent())).await;
        assert!(result.events.is_empty());
        assert_eq!(position(result.cursor.as_deref().unwrap()), (NOW - 10_000, NOW), "{count}");
        assert_eq!(requests.lock().unwrap().len(), 3);
    }
}

#[tokio::test(start_paused = true)]
async fn a_next_page_that_does_not_advance_is_not_followed() {
    for next in [2, 1] {
        let responses = std::iter::once(more(json!([]), 2)).chain((0..4).map(|_| more(json!([]), next)));
        let (mut connection, requests) = mock(responses);
        assert!(until_done(&mut connection, &recent()).await.is_err());
        let paths = paths(&requests);
        assert_eq!(paths.len(), 5);
        assert!(paths.iter().skip(1).all(|p| p.ends_with("&page=2")), "{paths:?}");
    }
}

#[tokio::test(start_paused = true)]
async fn signals_go_first_and_a_batch_holds_one_kind() {
    let comments: Vec<_> = [(1, NOW - 50), (2, NOW - 30)]
        .map(|(id, time)| with(note(id, "/anycon task"), "/created_at", json!(utc(time))))
        .into();
    let (mut connection, _) = mock([
        ok(json!([mr("opened", 1, NOW - 10)])),
        ok(json!(comments)),
        ok(json!([listed(3, NOW - 10)])),
        detail("main", Some(NOW - 40)),
    ]);
    let kinds = |result: &IntegrationPluginPollResult| {
        ids(result).into_iter().map(|id| id.rsplit_once(':').unwrap().0.to_owned()).collect::<Vec<_>>()
    };
    let cursor = recent();
    let first = poll(&mut connection, Some(&cursor)).await;
    assert_eq!(ids(&first).len(), 2);
    assert_eq!(kinds(&first), ["pipeline:3", "mr:1:opened"]);
    assert_eq!(position(first.cursor.as_deref().unwrap()), position(&cursor));
    let second = poll(&mut connection, first.cursor.as_deref()).await;
    assert_eq!(ids(&second), ["note:1", "note:2"]);
    assert_eq!(position(second.cursor.as_deref().unwrap()).1, NOW);
}

#[tokio::test]
async fn senders_and_commands_are_checked_only_for_polling() {
    let check = |capabilities: &[Capability], key: &str, value: &str| {
        let config = [CONFIG[0], CONFIG[1], (key, value)];
        open_with(capabilities, &config, TOKEN).is_ok()
    };
    for value in ["45", "45,67", " 45 , 67 "] {
        assert!(check(&BOTH, "allowed_senders", value), "{value}");
    }
    for value in ["45，67", "alice", "@alice", "45,", ",45", "45,,67", "45 67", "0", "045", "-1", "  "] {
        assert!(!check(&BOTH, "allowed_senders", value), "{value}");
        assert!(check(&[Capability::ReplyText], "allowed_senders", value), "{value}");
    }
    for value in QUICK_ACTIONS {
        assert!(!check(&BOTH, "command", value), "{value}");
        assert!(check(&[Capability::ReplyText], "command", value), "{value}");
    }
    for value in ["todo", "cc", "wip", "merge", "lock"] {
        assert!(QUICK_ACTIONS.contains(&value), "{value}");
    }
    assert!(!QUICK_ACTIONS.contains(&"anycon"));
}
