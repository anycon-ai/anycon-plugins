# GitLab 插件

节点定时读取 GitLab 的接口，收 MR 动态、失败的流水线和 MR 评论里的 `/anycon` 任务。不需要公网入口，也不用在 GitLab 上建 Webhook。自建和内网的 GitLab 也能用，前提是节点能访问它，而且证书由公网受信任的机构签发。

## 设置

1. 准备一个访问令牌。推荐项目访问令牌（项目的 Settings → Access tokens），群组和个人访问令牌也可以。
   - 角色选 Reporter 就够。
   - 只收消息：权限选 `read_api`。
   - 还要回复 MR：权限选 `api`。回复以令牌所属的用户发出，项目访问令牌对应一个机器人用户，不会和你本人混在一起。
2. 找到项目的数字 ID，在项目主页右上角的菜单里可以复制。
3. 构建、安装并配置，按提示输入 `access_token`。只收消息时去掉 `reply.text`。

```sh
anycon-plugins package gitlab target/gitlab-plugin
anycon plugin install target/gitlab-plugin
anycon integration configure gitlab --label "前端仓库" \
  --capability receive.poll --capability reply.text \
  --field base_url=https://gitlab.example.com --field project_id=123 \
  --field allowed_senders=45,67
anycon integration status
```

4. 加规则。新连接没有规则，什么都不会发生。

```sh
GL_ID='GitLab 连接 ID'
CHAT_ID='飞书或 Telegram 连接 ID'
# MR 评论里的任务进入待处理
anycon integration rule merge_request_comment.created inbox --source "$GL_ID"
# main 上的流水线失败时提醒
anycon integration rule pipeline.failed send --source "$GL_ID" \
  --filter ref=main --target-connection "$CHAT_ID" --source-label "前端主干流水线失败"
```

5. 在 MR 里评论 `/anycon 修复导出时的乱码`，约半分钟后出现在「待处理」。

| 设置 | 必填 | 说明 |
|---|---|---|
| `base_url` | 是 | GitLab 的地址，可以带子路径，例如 `https://example.com/gitlab`，最长 200 个字符。必须是 `https://`，只有本机回环地址可以用 `http://` |
| `project_id` | 是 | 项目的数字 ID。一个连接对应一个项目 |
| `allowed_senders` | 要收评论时填 | 允许发任务的 GitLab 用户数字 ID，用英文逗号分隔，不能填用户名。不填就不收评论 |
| `command` | 否 | 评论指令，缺省 `anycon`。只能用小写字母和下划线。不能用 GitLab 自己的[快捷命令](https://docs.gitlab.com/user/project/quick_actions/)，例如 `todo`、`merge` |
| `poll_interval` | 否 | 每隔多少秒读一次，5 到 3600，缺省 30 |

**为什么不是 `/todo`：** GitLab 自己有 `/todo` 命令，会把这一行当成「给我加一条待办」执行掉。只有命令的评论不会保存，插件读不到。

## 事件

| 事件 | 什么时候 | 可以筛选的字段 |
|---|---|---|
| `merge_request.opened` | MR 打开。重新打开也算，GitLab 的接口不区分这两种 | `project_id`、`number` |
| `merge_request.merged` | MR 合并 | `project_id`、`number` |
| `merge_request.closed` | MR 没有合并就关闭 | `project_id`、`number` |
| `merge_request.approved` | 有人批准 MR | `project_id`、`number` |
| `pipeline.failed` | 流水线失败。重跑后又失败会再提醒一次 | `project_id`、`pipeline_id`、`ref`、`number` |
| `merge_request_comment.created` | 允许的用户新发了 `/anycon …` 评论，代码行上的评论也算 | `project_id`、`number`、`comment_id` |

项目关掉了 CI/CD，或令牌看不到流水线时，只收 MR 和评论。这期间失败的流水线，之后能看到了也不补。

- `number` 是 MR 的编号，也就是 `!12` 里的 12。MR 流水线也带 `number`，分支流水线没有。
- `ref` 是流水线所在的分支或标签。MR 流水线的 `ref` 形如 `refs/merge-requests/12/head`。
- 字段只用来筛选和在 Anycon 里核对来源。自动发出的提醒只有你写的别名和事件名，不含 MR 标题、分支名或评论。

## 会怎样工作

- **只收配置之后的事。** 第一次只记下当前时间，不补以前的事件。
- **关机、暂停、断网或令牌失效之后会补上。** 恢复后从上次的位置接着取，最多补最近 7 天。换令牌重新配置后也是这样。
- **这几种情况收不到：** 子流水线（GitLab 的列表里没有）；失败后没等到下一次读取就重跑的流水线；超过 8,192 字节的 `/anycon` 评论。
- **一个连接最多积压 250 条任务。** 待处理满了之后，新的评论任务进不来，连接显示失败，处理掉一些会自动补上。MR 和流水线提醒不受影响。
- **项目的维护者能修改别人的评论。** 所以允许名单里的人之外，你也在信任这个项目的维护者。
- **回复是一条普通评论。** 发在原 MR 下，能看到 MR 的人都能看到。像 `/merge` 这样会被 GitLab 执行的行，前面会加一个反斜杠，显示出来不变（写在代码块里的这类行会看到这个反斜杠）。
- **内部评论可以变成任务，但不能回复**，因为回复会公开。
- **令牌失效，或连续几次连不上时，连接显示失败。** 节点会自动重试，间隔逐渐拉长到约一分钟。换令牌用 `anycon integration configure gitlab --id <连接 ID> …` 重新配置。重新配置之前收到的任务，之后不能再从 Anycon 回复。
- **证书要由公网受信任的机构签发。** 暂不支持自签名证书和公司内部的 CA。

### 连接显示失败怎么查

Anycon 不显示具体原因。把令牌存进一个只有自己能读的文件，在节点上直接问一次 GitLab：

```sh
curl -i -H "PRIVATE-TOKEN: $(cat token.txt)" https://gitlab.example.com/api/v4/projects/123
```

| 结果 | 原因 |
|---|---|
| 200 和项目信息 | 地址、令牌和项目 ID 都对，等下一次重试 |
| 401 | 令牌写错、过期或被撤销 |
| 403 | 令牌缺少 `read_api` 或 `api` 权限 |
| 404 | 项目 ID 不对，或令牌看不到这个项目 |
| 跳转（301、302） | 地址不对，换成跳转后的地址 |
| 证书错误或连不上 | 证书不受信任，或节点访问不到这个地址 |

## 给维护者的细节

- 每一轮最多三个列表请求：`/projects/:id/events?target_type=merge_request`、`/projects/:id/events?action=commented`、`/projects/:id/pipelines?status=failed`。每条失败的流水线再读一次详情取 `finished_at`，列表里没有这个字段。
- 用 `action=commented` 取评论，不用 `target_type=note`：代码行上的评论类型是 `DiffNote`，后者会漏掉它。
- 一次调用读满 15 秒就先返回，下次接着读；遇到限流按 `Retry-After` 等待。
- 暂时读不到（连不上、超时、5xx）时保留这一轮的进度，隔 2、4、8 秒重试，连续 4 次才报失败。令牌被拒、项目不存在这类错误马上报失败。
- 某一条流水线的详情连续 4 次读不到，而 GitLab 本身正常时，跳过这一条，免得它堵住其他事件。
- 每页 100 条。一页太大或太慢读不下来时，依次缩小到 10 条、1 条，读过这一段再恢复。
- 一个列表一轮最多读 5 万条，超出的更早记录不再读。
- 列表都从新到旧读，遇到比起点旧的就停。这样翻页期间新增的记录只会造成重复。翻页期间有记录被删除时可能漏掉一条，只会发生在一轮超过 100 条的时候。
- 一页的条数可能少于 `per_page`，后面仍有下一页。翻页看响应头 `x-next-page`。GitLab 的事件列表超过约 1 万条后，这个头会提前变空，所以一页是满的时候再多读一页。
- 不依赖事件的 `id`。评论按评论 ID 去重，MR 动态按编号、动作和时间去重，流水线按流水线 ID 和完成时间去重。
- 时间以 GitLab 服务器为准，取响应头 `Date`。接口返回的时间可能带时区偏移，例如 `+08:00`，要解析后再比较。
- 每一轮往回多看 2 分钟，防止漏掉提交得晚的记录。重复的由节点去重。
- 旧流水线的 `updated_at` 可能在完成之后变化。只有 `finished_at` 落在这一轮的范围内才算新的失败。
- 提醒排在评论任务前面交，一批里不混装：待处理满了会拒绝整批，这样提醒仍能收下。
- 游标是节点确认收下的唯一依据。插件每次返回事件都给出新游标，下次传进来的不是它，就丢掉内存里的进度，从传进来的游标重新读。
