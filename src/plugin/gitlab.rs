//! GitLab 的轮询收件和 MR 评论回复。
//!
//! 节点只认游标：返回过事件不代表已经收下。传进来的游标和上次返回的不一样时，丢掉内存里的进度重新读，
//! 重复的事件由节点去重。回复和轮询共用一个进程，所以这里不睡眠，一次调用读不完就下次接着读。

#[cfg(test)]
mod tests;

use std::collections::{HashMap, HashSet, VecDeque};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anycon_protocol::integration::{
    IntegrationEvent, IntegrationEventKind as Kind, IntegrationFields, IntegrationPluginPollResult,
    IntegrationPluginSend, IntegrationPluginSendResult as Outcome,
};
use chrono::DateTime;
use http::{header, HeaderMap, StatusCode, Uri};
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use serde_json::{json, Value};
use tokio::time::Instant;

use super::{command_text, positive_number, Capability, Connection};
use crate::api::{is_loopback, retry_after, sent, Api, RawResponse, TransportError};

const DAY: i64 = 24 * 60 * 60;
/// 每一轮往回多看这么多秒，防止漏掉提交得晚的记录。
const OVERLAP: i64 = 120;
/// 最多补这么久以前的事件。
const WINDOW: i64 = 7 * DAY;
const PAGE_SIZE: u32 = 100;
/// 一个列表一轮最多读这么多条，和页大小无关。
const LIST_LIMIT: u64 = 50_000;
/// 暂时读不到时重试这么多次，分别等 2、4、8 秒。
const RETRIES: u32 = 3;
/// 一次调用超过这么久就不再发新请求。加上一次读取的时限仍在宿主的 35 秒以内。
const SLICE: Duration = Duration::from_secs(15);
const BATCH_EVENTS: usize = 128;
/// 一批事件编码后的上限。宿主单帧 2 MiB。
const BATCH_BYTES: usize = 1024 * 1024 - 4096;
/// 宿主对一个字段值的上限。
const FIELD_LIMIT: usize = 512;

/// GitLab 自己的快捷命令，取自它的源码 `lib/gitlab/quick_actions`，另加 `cc` 和旧版本的 `wip`。
/// 只有命令的评论会被 GitLab 执行掉，不会保存，所以不能用作评论指令。
const QUICK_ACTIONS: [&str; 100] = [
    "add_child",
    "add_contacts",
    "add_email",
    "approve",
    "assign",
    "assign_reviewer",
    "award",
    "blocked_by",
    "blocks",
    "board_move",
    "cc",
    "checkin_reminder",
    "child_epic",
    "clear_health_status",
    "clear_weight",
    "clone",
    "close",
    "confidential",
    "convert_to_ticket",
    "copy_metadata",
    "create_merge_request",
    "decision",
    "done",
    "draft",
    "due",
    "duplicate",
    "epic",
    "estimate",
    "estimate_time",
    "health_status",
    "internal_note",
    "iteration",
    "label",
    "labels",
    "link",
    "lock",
    "merge",
    "milestone",
    "move",
    "page",
    "parent_epic",
    "promote",
    "promote_to",
    "promote_to_incident",
    "publish",
    "q",
    "react",
    "ready",
    "reassign",
    "reassign_reviewer",
    "rebase",
    "relabel",
    "relate",
    "remove_child",
    "remove_child_epic",
    "remove_contacts",
    "remove_due_date",
    "remove_email",
    "remove_epic",
    "remove_estimate",
    "remove_iteration",
    "remove_label",
    "remove_milestone",
    "remove_parent",
    "remove_parent_epic",
    "remove_reviewer",
    "remove_time_estimate",
    "remove_time_spent",
    "remove_zoom",
    "reopen",
    "request_changes",
    "request_review",
    "reviewer",
    "run_pipeline",
    "set_parent",
    "severity",
    "shrug",
    "spend",
    "spend_time",
    "spent",
    "status",
    "submit_review",
    "subscribe",
    "tableflip",
    "tag",
    "target_branch",
    "timeline",
    "title",
    "todo",
    "type",
    "unapprove",
    "unassign",
    "unassign_reviewer",
    "unlabel",
    "unlink",
    "unlock",
    "unsubscribe",
    "weight",
    "wip",
    "zoom",
];

/// 轮询失败的固定说明，不含令牌、地址和响应内容。
#[derive(Debug, thiserror::Error)]
#[error("GitLab request failed")]
pub struct PollFailed;

/// 规范化地址：协议和主机转小写，去掉结尾的 `/`。
fn base_url(value: &str) -> Option<String> {
    if !value.bytes().all(|b| b.is_ascii_graphic()) || value.contains(['?', '#', '\\']) {
        return None;
    }
    let (scheme, rest) = value.split_once("://")?;
    let scheme = scheme.to_ascii_lowercase();
    let rest = rest.trim_end_matches('/');
    let (authority, path) = rest.split_at(rest.find('/').unwrap_or(rest.len()));
    if authority.contains('@') {
        return None;
    }
    let authority = authority.to_ascii_lowercase();
    let (host, port) = if authority.starts_with('[') {
        let (host, port) = authority.split_at(authority.find(']')? + 1);
        host[1..host.len() - 1].parse::<std::net::Ipv6Addr>().ok()?;
        (host, if port.is_empty() { None } else { Some(port.strip_prefix(':')?) })
    } else {
        let (host, port) = match authority.split_once(':') {
            Some((host, port)) => (host, Some(port)),
            None => (authority.as_str(), None),
        };
        if host.is_empty() || !host.bytes().all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b)) {
            return None;
        }
        (host, port)
    };
    if port.is_some_and(|port| !port.bytes().all(|b| b.is_ascii_digit()) || !port.parse::<u16>().is_ok_and(|p| p > 0)) {
        return None;
    }
    if path.split('/').any(|segment| segment.to_ascii_lowercase().replace("%2e", ".") == "..") {
        return None;
    }
    if !(scheme == "https" || scheme == "http" && is_loopback(host)) {
        return None;
    }
    let url = format!("{scheme}://{authority}{path}");
    (url.len() <= 200 && url.parse::<Uri>().is_ok()).then_some(url)
}

fn access_token(connection: &Connection) -> Option<&str> {
    connection.secret("access_token").filter(|t| t.len() <= 512 && t.bytes().all(|b| b.is_ascii_graphic()))
}

fn poll_interval(connection: &Connection) -> Option<Duration> {
    let seconds = match connection.config("poll_interval") {
        Some(value) => positive_number(value)?,
        None => 30,
    };
    (5..=3600).contains(&seconds).then(|| Duration::from_secs(seconds))
}

fn comment_command(connection: &Connection) -> Option<&str> {
    connection.command_or("anycon").filter(|command| !QUICK_ACTIONS.contains(command))
}

/// 规范化的地址和项目 ID。
fn project(connection: &Connection) -> Option<(String, u64)> {
    let base = base_url(connection.config("base_url")?)?;
    let project = connection.config("project_id").and_then(positive_number)?;
    Some((base, project))
}

fn api_url(base: &str, project: u64) -> String {
    format!("{base}/api/v4/projects/{project}")
}

/// 逗号分隔的用户数字 ID。写错一项就会有人的评论一直收不到，所以整个设置都拒绝。
fn sender_ids(value: &str) -> bool {
    value.split(',').all(|id| positive_number(id.trim()).is_some())
}

pub(super) fn account(connection: &Connection) -> Option<String> {
    let (base, project) = project(connection)?;
    access_token(connection)?;
    if connection.allows(Capability::ReceivePoll) {
        poll_interval(connection)?;
        comment_command(connection)?;
        if !connection.config("allowed_senders").is_none_or(sender_ids) {
            return None;
        }
    }
    Some(format!("{base}#{project}"))
}

/// 轮询用到的连接设置。
pub(super) struct Source {
    api_url: String,
    project: u64,
    token: String,
    interval: Duration,
    command: String,
    allowed_senders: Option<String>,
    reply: bool,
}

impl Source {
    pub(super) fn new(connection: &Connection) -> Option<Self> {
        let (base, project) = project(connection)?;
        Some(Self {
            api_url: api_url(&base, project),
            project,
            token: access_token(connection)?.to_owned(),
            interval: poll_interval(connection)?,
            command: format!("/{}", comment_command(connection)?),
            allowed_senders: connection.config("allowed_senders").map(str::to_owned),
            reply: connection.allows(Capability::ReplyText),
        })
    }

    fn sender_allowed(&self, sender: &str) -> bool {
        self.allowed_senders.as_deref().is_some_and(|ids| ids.split(',').any(|id| id.trim() == sender))
    }
}

#[derive(Clone, Copy, Serialize, Deserialize)]
struct Cursor {
    v: u8,
    /// 第一次轮询时的服务器时间，秒。
    start: i64,
    /// 已经读完到什么时间，秒。
    at: i64,
    /// 每返回一个新游标加 1，保证游标各不相同。
    n: u64,
}

impl Cursor {
    fn parse(text: &str) -> Option<Self> {
        serde_json::from_str::<Self>(text).ok().filter(|c| c.v == 1 && c.start >= 0 && c.at >= 0)
    }
}

/// 一轮读取的时间范围，由第一个响应的时间确定。
#[derive(Clone, Copy)]
struct Window {
    now: i64,
    start: i64,
    at: i64,
    from: i64,
}

impl Window {
    fn new(cursor: Cursor, now: i64) -> Self {
        let start = cursor.start.min(now);
        let at = cursor.at.min(now);
        Self { now, start, at, from: at.saturating_sub(OVERLAP).max(start).max(now.saturating_sub(WINDOW)) }
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Step {
    MergeRequests,
    Comments,
    Pipelines,
    Details,
}

/// 一轮没读完时保留的进度。
struct Round {
    cursor: Cursor,
    window: Option<Window>,
    /// 事件列表的 `after` 参数。同一个列表翻页时保持不变。
    after: String,
    step: Step,
    page: u32,
    per_page: u32,
    /// 下一次调用先确认 GitLab 是否正常，再决定要不要跳过当前这条详情。
    probe: bool,
    events: Vec<(i64, IntegrationEvent)>,
    /// 要看详情的流水线：ID 和 `updated_at`。
    pipelines: Vec<(u64, String)>,
    detail: usize,
}

impl Round {
    fn new(cursor: Cursor) -> Self {
        Self {
            cursor,
            window: None,
            after: after_date(cursor.at.saturating_sub(OVERLAP).max(cursor.start)),
            step: Step::MergeRequests,
            page: 1,
            per_page: PAGE_SIZE,
            probe: false,
            events: Vec::new(),
            pipelines: Vec::new(),
            detail: 0,
        }
    }

    fn next_step(&mut self, step: Step) {
        self.step = step;
        self.page = 1;
        self.per_page = PAGE_SIZE;
    }
}

/// 读完一轮、还没交给节点的事件。
struct Ready {
    start: i64,
    /// 还有下一批时游标停在这里。
    at: i64,
    /// 最后一批的游标前进到这里。
    now: i64,
    events: VecDeque<IntegrationEvent>,
}

#[derive(Default)]
pub(super) struct State {
    /// 本进程是否已经被调用过。
    started: bool,
    /// 节点下次应当传来的游标。
    expected: Option<String>,
    n: u64,
    ready: Option<Ready>,
    round: Option<Round>,
    next_read: Option<Instant>,
    /// 限流或重试要等到的时间，换游标也要遵守。
    paused_until: Option<Instant>,
    /// 连续读不到的次数。
    failures: u32,
    /// 流水线详情，`None` 表示已经不存在。
    details: HashMap<(u64, String), Option<Detail>>,
}

enum Stop {
    /// 本次调用的时间用完，下次接着读。
    Later,
    Limited(Duration),
    /// GitLab 拒绝了请求，重试结果不变。
    Refused,
    /// 暂时读不到。
    Transient,
    /// 请求超时、正文超限或连接中断，列表换小页可能读得到。
    Interrupted,
}

#[derive(Deserialize)]
struct Record {
    action_name: Option<String>,
    target_iid: Option<u64>,
    created_at: Option<String>,
    note: Option<Note>,
}

#[derive(Deserialize)]
struct Note {
    id: Option<u64>,
    body: Option<String>,
    system: Option<bool>,
    noteable_type: Option<String>,
    noteable_iid: Option<u64>,
    author: Option<Author>,
    internal: Option<bool>,
    confidential: Option<bool>,
}

#[derive(Deserialize)]
struct Author {
    id: u64,
}

#[derive(Deserialize)]
struct Pipeline {
    id: u64,
    updated_at: Option<String>,
}

#[derive(Deserialize)]
struct Detail {
    status: Option<String>,
    #[serde(rename = "ref")]
    reference: Option<String>,
    finished_at: Option<String>,
    created_at: Option<String>,
}

fn millis(time: Option<&str>) -> Option<i64> {
    DateTime::parse_from_rfc3339(time?).ok().map(|t| t.timestamp_millis()).filter(|ms| *ms >= 0)
}

/// `after` 只有日期精度，含义是晚于这一天，时区也不确定，往前两天只为减轻服务器负担。
fn after_date(from: i64) -> String {
    DateTime::from_timestamp(from.saturating_sub(2 * DAY), 0)
        .map_or_else(|| "1970-01-01".into(), |t| t.format("%Y-%m-%d").to_string())
}

fn server_time(headers: &HeaderMap) -> i64 {
    headers
        .get(header::DATE)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| DateTime::parse_from_rfc2822(value).ok())
        .map(|time| time.timestamp())
        .filter(|time| *time >= 0)
        .unwrap_or_else(|| {
            SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| i64::try_from(d.as_secs()).unwrap_or(0))
        })
}

fn retry_seconds(headers: &HeaderMap) -> u64 {
    headers
        .get(header::RETRY_AFTER)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.trim().parse::<u64>().ok())
        .unwrap_or(60)
        .clamp(1, 3600)
}

/// 读一次。状态码除 429 外由调用方判断。
async fn get(api: &Api, source: &Source, path: &str) -> Result<RawResponse, Stop> {
    let url = format!("{}{path}", source.api_url);
    let response = api.gitlab(&url, &source.token, None).await.map_err(|error| match error {
        TransportError::Connect => Stop::Transient,
        TransportError::Other => Stop::Interrupted,
    })?;
    if response.status == StatusCode::TOO_MANY_REQUESTS {
        return Err(Stop::Limited(Duration::from_secs(retry_seconds(&response.headers))));
    }
    Ok(response)
}

/// 基线和列表的响应能不能用。
fn check(status: StatusCode) -> Result<(), Stop> {
    match status {
        StatusCode::OK => Ok(()),
        StatusCode::REQUEST_TIMEOUT => Err(Stop::Transient),
        status if status.is_redirection() || status.is_client_error() => Err(Stop::Refused),
        _ => Err(Stop::Transient),
    }
}

fn decode<T: DeserializeOwned>(response: &RawResponse) -> Result<T, Stop> {
    serde_json::from_slice(&response.body).map_err(|_| Stop::Transient)
}

/// 整页都转换不了、且至少有这么多条时，才认为是 GitLab 的格式变了。条数少时可能只是那几条异常，
/// 按读不到处理会让游标停住，下次仍读到它们，连接从此卡住。缩到每页 1 条时也是如此。
const BROKEN_PAGE: usize = 10;

/// 逐条转换列表里的记录。一条格式异常只跳过它自己。
fn records<T: DeserializeOwned>(items: Vec<Value>) -> Result<Vec<T>, Stop> {
    let count = items.len();
    let records: Vec<T> = items.into_iter().filter_map(|item| serde_json::from_value(item).ok()).collect();
    if count >= BROKEN_PAGE && records.is_empty() {
        return Err(Stop::Transient);
    }
    Ok(records)
}

/// 项目关掉了 CI/CD，或令牌的角色看不到流水线。
fn hidden(status: StatusCode) -> bool {
    matches!(status, StatusCode::FORBIDDEN | StatusCode::NOT_FOUND)
}

/// 响应头里的下一页页码。
fn next_page(headers: &HeaderMap, current: u32) -> Result<Option<u32>, Stop> {
    let Some(value) = headers.get("x-next-page").filter(|value| !value.is_empty()) else {
        return Ok(None);
    };
    // 页码不往前走会原地循环。
    let next = value.to_str().ok().and_then(|v| v.parse::<u32>().ok()).filter(|next| *next > current);
    next.map(Some).ok_or(Stop::Transient)
}

fn event(id: String, name: &str, at_ms: i64, fields: IntegrationFields) -> IntegrationEvent {
    IntegrationEvent {
        id,
        name: name.into(),
        kind: Kind::Signal,
        occurred_at_ms: u64::try_from(at_ms).ok(),
        fields,
        business_key: None,
        sender: None,
        text: None,
        reply_ref: None,
    }
}

fn fields(source: &Source, values: &[(&str, u64)]) -> IntegrationFields {
    let mut fields = IntegrationFields::from([("project_id".into(), source.project.to_string())]);
    fields.extend(values.iter().map(|(key, value)| (key.to_string(), value.to_string())));
    fields
}

fn merge_request(source: &Source, record: &Record, at_ms: i64) -> Option<IntegrationEvent> {
    let action = record.action_name.as_deref()?;
    let name = match action {
        "opened" => "merge_request.opened",
        "accepted" => "merge_request.merged",
        "closed" => "merge_request.closed",
        "approved" => "merge_request.approved",
        _ => return None,
    };
    let iid = record.target_iid.filter(|iid| *iid > 0)?;
    Some(event(format!("mr:{iid}:{action}:{at_ms}"), name, at_ms, fields(source, &[("number", iid)])))
}

fn comment(source: &Source, record: Record, at_ms: i64) -> Option<IntegrationEvent> {
    let note = record.note?;
    if note.noteable_type.as_deref() != Some("MergeRequest") || note.system == Some(true) {
        return None;
    }
    let sender = note.author?.id.to_string();
    if !source.sender_allowed(&sender) {
        return None;
    }
    let id = note.id.filter(|id| *id > 0)?;
    let iid = note.noteable_iid.filter(|iid| *iid > 0)?;
    let text = command_text(note.body.as_deref()?, &source.command)?.to_owned();
    // 回复是公开评论，内部评论不能回。
    let public = note.internal != Some(true) && note.confidential != Some(true);
    let fields = fields(source, &[("number", iid), ("comment_id", id)]);
    Some(IntegrationEvent {
        kind: Kind::Message,
        sender: Some(sender),
        text: Some(text),
        reply_ref: (source.reply && public).then(|| iid.to_string()),
        ..event(format!("note:{id}"), "merge_request_comment.created", at_ms, fields)
    })
}

/// `refs/merge-requests/12/head` 这类分支名里的 MR 编号。
fn merge_request_number(reference: &str) -> Option<u64> {
    let (number, kind) = reference.strip_prefix("refs/merge-requests/")?.split_once('/')?;
    matches!(kind, "head" | "merge" | "train").then(|| positive_number(number))?
}

fn pipeline(source: &Source, id: u64, detail: &Detail, from: i64) -> Option<(i64, IntegrationEvent)> {
    if detail.status.as_deref() != Some("failed") {
        return None;
    }
    let at_ms = millis(detail.finished_at.as_deref().or(detail.created_at.as_deref()))?;
    if at_ms < from.saturating_mul(1000) {
        return None;
    }
    let mut fields = fields(source, &[("pipeline_id", id)]);
    if let Some(reference) = detail.reference.as_deref() {
        if let Some(number) = merge_request_number(reference) {
            fields.insert("number".into(), number.to_string());
        }
        // 超过宿主上限的字段会让整批被拒，连接从此卡住。
        if reference.len() <= FIELD_LIMIT && !reference.contains('\0') {
            fields.insert("ref".into(), reference.to_owned());
        }
    }
    Some((at_ms, event(format!("pipeline:{id}:{at_ms}"), "pipeline.failed", at_ms, fields)))
}

impl State {
    pub(super) async fn poll(
        &mut self,
        api: &Api,
        source: &Source,
        cursor: Option<String>,
    ) -> Result<IntegrationPluginPollResult, PollFailed> {
        let called = Instant::now();
        if !self.started {
            self.started = true;
            self.expected = cursor.clone();
        } else if cursor != self.expected {
            // 上一批没有被节点收下，或者换了起点。
            self.ready = None;
            self.round = None;
            self.next_read = None;
            self.failures = 0;
            self.expected = cursor.clone();
        }
        let position = cursor.as_deref().and_then(Cursor::parse);
        if let Some(position) = position {
            self.n = self.n.max(position.n);
        }
        if self.ready.is_some() {
            return Ok(self.batch());
        }
        let waiting = |until: Option<Instant>| until.is_some_and(|until| called < until);
        if waiting(self.next_read) || waiting(self.paused_until) {
            return Ok(nothing());
        }
        let result = match position {
            Some(position) => self.read(api, source, position, called).await,
            None => self.baseline(api, source).await,
        };
        match result {
            Ok(result) => Ok(result),
            Err(Stop::Later) => Ok(nothing()),
            Err(Stop::Limited(wait)) => {
                self.paused_until = Some(Instant::now() + wait);
                Ok(nothing())
            }
            Err(Stop::Refused) => Err(self.give_up()),
            Err(Stop::Transient | Stop::Interrupted) => {
                self.failures += 1;
                if self.failures <= RETRIES {
                    self.paused_until = Some(Instant::now() + Duration::from_secs(1 << self.failures));
                    return Ok(nothing());
                }
                // GitLab 整个不可用时每条详情都会失败，不能直接跳过。
                match self.round.as_mut().filter(|round| round.step == Step::Details) {
                    Some(round) => {
                        round.probe = true;
                        Ok(nothing())
                    }
                    None => Err(self.give_up()),
                }
            }
        }
    }

    fn give_up(&mut self) -> PollFailed {
        self.round = None;
        self.failures = 0;
        PollFailed
    }

    /// 第一次轮询只记下服务器时间，不补以前的事件。
    async fn baseline(&mut self, api: &Api, source: &Source) -> Result<IntegrationPluginPollResult, Stop> {
        let response = get(api, source, "").await?;
        check(response.status)?;
        self.failures = 0;
        let now = server_time(&response.headers);
        self.next_read = Some(Instant::now() + source.interval);
        Ok(IntegrationPluginPollResult { events: Vec::new(), cursor: Some(self.new_cursor(now, now)) })
    }

    fn new_cursor(&mut self, start: i64, at: i64) -> String {
        self.n = self.n.saturating_add(1);
        let cursor = json!(Cursor { v: 1, start, at, n: self.n }).to_string();
        self.expected = Some(cursor.clone());
        cursor
    }

    /// 取出下一批，条数和编码大小都不超过上限，一批里只有一种事件。
    fn batch(&mut self) -> IntegrationPluginPollResult {
        let Some(mut ready) = self.ready.take() else {
            return nothing();
        };
        let mut events: Vec<IntegrationEvent> = Vec::new();
        let mut bytes = 0;
        while events.len() < BATCH_EVENTS {
            let Some(next) = ready.events.front() else { break };
            let size = serde_json::to_vec(next).map_or(0, |v| v.len() + 1);
            if events.first().is_some_and(|first| first.kind != next.kind || bytes + size > BATCH_BYTES) {
                break;
            }
            bytes += size;
            events.extend(ready.events.pop_front());
        }
        let done = ready.events.is_empty();
        let cursor = self.new_cursor(ready.start, if done { ready.now } else { ready.at });
        if !done {
            self.ready = Some(ready);
        }
        IntegrationPluginPollResult { events, cursor: Some(cursor) }
    }

    /// 开始或继续读一轮。进度在每个成功的响应之后才前进。
    async fn read(
        &mut self,
        api: &Api,
        source: &Source,
        cursor: Cursor,
        called: Instant,
    ) -> Result<IntegrationPluginPollResult, Stop> {
        let mut round = self.round.take().unwrap_or_else(|| Round::new(cursor));
        let result = self.advance(api, source, &mut round, called).await;
        if let Err(stop) = result {
            self.round = Some(round);
            return Err(stop);
        }
        let Some(window) = round.window else {
            return Err(Stop::Transient);
        };
        let seen: HashSet<_> = round.pipelines.into_iter().collect();
        self.details.retain(|key, _| seen.contains(key));
        // 提醒排在评论任务前面：节点的待处理满了会整批拒绝，不能连提醒一起挡住。
        round.events.sort_by_key(|(at, event)| (event.kind == Kind::Message, *at));
        self.ready = Some(Ready {
            start: window.start,
            at: window.at,
            now: window.now,
            events: round.events.into_iter().map(|(_, event)| event).collect(),
        });
        self.next_read = Some(Instant::now() + source.interval);
        Ok(self.batch())
    }

    async fn advance(&mut self, api: &Api, source: &Source, round: &mut Round, called: Instant) -> Result<(), Stop> {
        loop {
            if round.step == Step::Comments && source.allowed_senders.is_none() {
                round.next_step(Step::Pipelines);
            }
            if round.step == Step::Details {
                let Some((id, updated_at)) = round.pipelines.get(round.detail).cloned() else {
                    return Ok(());
                };
                let key = (id, updated_at);
                if round.probe {
                    self.probe(api, source).await?;
                    round.probe = false;
                    self.details.insert(key.clone(), None);
                }
                if !self.details.contains_key(&key) {
                    if called.elapsed() >= SLICE {
                        return Err(Stop::Later);
                    }
                    let response = get(api, source, &format!("/pipelines/{id}")).await?;
                    let detail = match response.status {
                        status if hidden(status) => None,
                        StatusCode::UNAUTHORIZED => return Err(Stop::Refused),
                        StatusCode::OK => Some(decode::<Detail>(&response)?),
                        _ => return Err(Stop::Transient),
                    };
                    self.failures = 0;
                    self.details.insert(key.clone(), detail);
                }
                let from = round.window.map_or(0, |w| w.from);
                if let Some(Some(detail)) = self.details.get(&key) {
                    round.events.extend(pipeline(source, id, detail, from));
                }
                round.detail += 1;
                continue;
            }
            if called.elapsed() >= SLICE {
                return Err(Stop::Later);
            }
            self.page(api, source, round).await?;
            self.failures = 0;
        }
    }

    /// 详情一直读不到时先看项目接口：正常说明只是那一条坏了。
    async fn probe(&mut self, api: &Api, source: &Source) -> Result<(), Stop> {
        match get(api, source, "").await {
            Ok(response) if response.status == StatusCode::OK => {
                self.failures = 0;
                Ok(())
            }
            Err(Stop::Limited(wait)) => Err(Stop::Limited(wait)),
            _ => Err(Stop::Refused),
        }
    }

    /// 读一页列表。列表从新到旧，处理完整页后再决定是否翻页。
    async fn page(&mut self, api: &Api, source: &Source, round: &mut Round) -> Result<(), Stop> {
        let (page, per_page) = (round.page, round.per_page);
        let path = match round.step {
            Step::MergeRequests => format!("/events?target_type=merge_request&after={}", round.after),
            Step::Comments => {
                let from = round.window.map_or(0, |w| w.from);
                format!("/events?action=commented&after={}", after_date(from))
            }
            Step::Pipelines | Step::Details => {
                let from = round.window.map_or(0, |w| w.from);
                let since = DateTime::from_timestamp(from, 0).ok_or(Stop::Refused)?.format("%Y-%m-%dT%H:%M:%SZ");
                format!("/pipelines?status=failed&order_by=updated_at&sort=desc&updated_after={since}")
            }
        };
        let response = match get(api, source, &format!("{path}&per_page={per_page}&page={page}")).await {
            Err(Stop::Interrupted) if per_page > 1 => {
                // 缩小页，读取位置不变。
                round.per_page = per_page / 10;
                round.page = (page - 1) * 10 + 1;
                return Err(Stop::Interrupted);
            }
            response => response?,
        };
        // 看不到流水线时只收 MR 和评论，这一轮照常结束。
        if round.step == Step::Pipelines && hidden(response.status) {
            round.pipelines.clear();
            round.next_step(Step::Details);
            return Ok(());
        }
        check(response.status)?;
        let items: Vec<Value> = decode(&response)?;
        let count = items.len();
        let next = next_page(&response.headers, page)?;
        let (mut records_read, mut pipelines_read) = (Vec::new(), Vec::new());
        if round.step == Step::Pipelines {
            pipelines_read = records::<Pipeline>(items)?;
        } else {
            records_read = records::<Record>(items)?;
        }
        let window = match round.window {
            Some(window) => window,
            None => {
                let window = Window::new(round.cursor, server_time(&response.headers));
                round.window = Some(window);
                // 服务器时间被调回去时，已经发出的 `after` 会太晚，用正确的日期重读第一页。
                let after = after_date(window.from);
                if round.after > after {
                    round.after = after;
                    return Ok(());
                }
                window
            }
        };
        let from_ms = window.from.saturating_mul(1000);
        let mut older = false;
        for item in pipelines_read {
            let Some(updated) = millis(item.updated_at.as_deref()) else { continue };
            if updated < from_ms {
                older = true;
            } else {
                round.pipelines.push((item.id, item.updated_at.unwrap_or_default()));
            }
        }
        for record in records_read {
            let Some(at) = millis(record.created_at.as_deref()) else { continue };
            if at < from_ms {
                older = true;
                continue;
            }
            let event = if round.step == Step::MergeRequests {
                merge_request(source, &record, at)
            } else {
                comment(source, record, at)
            };
            round.events.extend(event.map(|event| (at, event)));
        }
        // GitLab 的事件列表到一定深度后不再给下一页，整页是满的就再读一页。
        let next = next.or_else(|| (count >= per_page as usize).then(|| page + 1)).filter(|_| !older);
        let position = next.map(|next| (u64::from(next - 1) * u64::from(per_page), next));
        match position.filter(|(position, _)| *position < LIST_LIMIT) {
            Some((position, _)) if per_page < PAGE_SIZE && position % u64::from(PAGE_SIZE) == 0 => {
                round.per_page = PAGE_SIZE;
                round.page = (position / u64::from(PAGE_SIZE)) as u32 + 1;
            }
            Some((_, next)) => round.page = next,
            None => round.next_step(match round.step {
                Step::MergeRequests => Step::Comments,
                Step::Comments => Step::Pipelines,
                Step::Pipelines | Step::Details => Step::Details,
            }),
        }
        Ok(())
    }
}

fn nothing() -> IntegrationPluginPollResult {
    IntegrationPluginPollResult { events: Vec::new(), cursor: None }
}

/// 让 GitLab 不把评论里的行当快捷命令执行。GitLab 先删掉所有 `\r` 再匹配行首，这里照做。
fn escape_quick_actions(text: &str) -> String {
    // GitLab 匹配命令时忽略大小写，`K`（U+212A）这样的字母也算。
    let text = text.replace('\r', "");
    let lines: Vec<_> = text
        .split('\n')
        .map(|line| {
            let command = line.trim_start();
            let Some(name) = command.strip_prefix('/') else {
                return line.to_owned();
            };
            let end = name.find(|c: char| !(c.is_alphabetic() || c == '_')).unwrap_or(name.len());
            if end == 0 || name[end..].chars().next().is_some_and(|c| !c.is_whitespace()) {
                return line.to_owned();
            }
            format!("{}\\{command}", &line[..line.len() - command.len()])
        })
        .collect();
    lines.join("\n")
}

pub(super) async fn reply(connection: &Connection, request: IntegrationPluginSend) -> Result<Outcome, Outcome> {
    let (base, project) = project(connection).ok_or(Outcome::Failed)?;
    let number = request.reply_ref.as_deref().and_then(positive_number).ok_or(Outcome::Failed)?;
    let token = access_token(connection).ok_or(Outcome::Failed)?;
    let body =
        serde_json::to_vec(&json!({"body": escape_quick_actions(&request.text)})).map_err(|_| Outcome::Failed)?;
    let url = format!("{}/merge_requests/{number}/notes", api_url(&base, project));
    let response = connection.api.gitlab(&url, token, Some(body)).await.map_err(|error| match error {
        TransportError::Connect => retry_after(None),
        TransportError::Other => Outcome::Uncertain,
    })?;
    let data: Value = serde_json::from_slice(&response.body).unwrap_or(Value::Null);
    let status = response.status;
    Err(match status {
        StatusCode::CREATED => {
            return data["id"].as_u64().filter(|id| *id > 0).map(|id| sent(id.to_string())).ok_or(Outcome::Uncertain)
        }
        StatusCode::UNAUTHORIZED => Outcome::Unauthorized,
        StatusCode::FORBIDDEN
            if matches!(data["error"].as_str(), Some("insufficient_scope" | "insufficient_granular_scope")) =>
        {
            Outcome::Unauthorized
        }
        StatusCode::TOO_MANY_REQUESTS => retry_after(Some(retry_seconds(&response.headers))),
        status if status.is_redirection() || status.is_client_error() => Outcome::Failed,
        _ => Outcome::Uncertain,
    })
}
