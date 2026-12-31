# TypeScript 插件示例

[English](README.md)

一个给第三方作者照抄的 [Anycon](https://github.com/anycon-ai/anycon) 平台插件。它对接一个虚构的聊天服务：

- 从 HTTP 回调接收 `message.received`，用 `x-example-token` 请求头认证；
- 向配置好的一个地址 `POST` 文本，并说明能不能安全重试。

实现在 [`src/plugin.ts`](src/plugin.ts)，清单是 [`plugin.toml`](plugin.toml)。接口见[插件协议](https://github.com/anycon-ai/anycon/blob/main/docs/spec/integration-plugins.md)。

## 构建

需要 Node.js 22 以上（跑测试要 22.18 以上）。目前要用从源码构建的 anycon 才支持插件。

```sh
npm ci
npm run typecheck
npm test
npm run build
```

`dist/` 就是可安装的插件包。

## 检查、安装和配置

示例的聊天服务是虚构的。先在另一个终端起一个本机接收器，它打印收到的正文并返回 200：

```sh
node -e 'require("http").createServer((q,s)=>{q.pipe(process.stdout);q.on("end",()=>s.end())}).listen(8080,"127.0.0.1")'
```

以下命令在节点本机执行。

```sh
anycon plugin inspect dist
anycon plugin install dist
anycon integration configure example.hello --label "示例聊天" \
  --capability receive.http --capability send.text \
  --field workspace_id=demo --field allowed_senders=alice \
  --field send_url=http://127.0.0.1:8080/
anycon integration status
```

`configure` 会提示输入 `receive_token` 和 `send_token`，也可以用 `--secret-file 名称=文件路径` 或 `--secrets-stdin`。不要把密钥放进 `--field` 或命令行的其他位置。`send_url` 必须用 HTTPS，只有 `127.0.0.1`、`[::1]`、`localhost` 例外。

用 `status` 给出的连接 ID 加规则，再发一条测试消息：

```sh
ID='连接 ID'
anycon integration rule message.received inbox --source "$ID"
anycon integration rule notice.follow_up send --target-connection "$ID" --source-label "开发机"
anycon integration send "$ID" --text "构建通过"
```

排错：

- 设置被插件拒绝时，CLI 只会说 `platform plugin could not complete the request`。请对照 `src/plugin.ts` 里 `open` 的检查。
- 同名插件不会被自动覆盖。改完代码重装前，先撤销它的连接、卸载旧的：

```sh
anycon integration revoke "$ID"
anycon plugin uninstall example.hello
npm run build
anycon plugin install dist
```

## 在本机试一次收件

按[接入指南第 5 节「配置节点和公网入口」里的「只用自己的反向代理」](https://github.com/anycon-ai/anycon/blob/main/docs/integrations.md#5-配置节点和公网入口)配置本机监听，重启 daemon，从 `status` 里抄下回调路径。

`anycon service restart` 用于装成服务的 daemon；在前台运行的，改为停掉后重新执行 `anycon daemon`。

```sh
anycon config set integration_listen 127.0.0.1:8959
anycon service restart
anycon integration status
```

`read` 那一行会等你输入收件令牌。

```sh
CALLBACK_PATH='/hooks/v1/...'
read -rs RECEIVE_TOKEN
printf 'x-example-token: %s\n' "$RECEIVE_TOKEN" | curl -i -H @- \
  -H 'content-type: application/json' \
  -d '{"workspace_id":"demo","id":"42","sender":"alice","text":"Check the build"}' \
  "http://127.0.0.1:8959$CALLBACK_PATH"
anycon integration inbox
```

节点会丢掉重复的 `id`，要再发一条就换一个。事件的 `id` 在同一账号的所有事件类型之间都不能重复。

## 改成自己的插件

把这个目录复制到你的仓库，然后改：

- `plugin.toml`：ID、版本、能力、密钥、字段、事件和 HTTP 请求头。ID 用「GitHub 用户名或组织名 + 点 + 名字」，一律小写，例如 `alice.jira`。
- `src/plugin.ts`：`open` 里的检查，`webhook` 里的认证和解析，`send` 里的请求和结果映射。

要守住的几条：

- 节点只复制 `plugin.mjs` 一个文件，依赖要全部打包进去。没有 `node_modules`，也不带别的文件。
- 标准输出只写协议帧。`import './stdout.ts'` 保持在第一行。
- 环境变量是空的，工作目录是临时的。设置由 `connection.open` 传入。
- 确定没发出去才返回 `retry`；分不清是否已发出就返回 `uncertain`。
- 有些平台返回 200 而在正文里报错，这时要先读正文确认成功，再返回 `sent`。
- 有些平台的 Webhook 地址本身带令牌，要声明在 `[secrets]`，不要放进 `[[fields]]`。
- 错误里不放凭据和消息正文。
