# anycon-plugins

[Anycon](https://github.com/anycon-ai/anycon) 的官方平台插件。[English](README.md)

插件把一个 Anycon 节点接到聊天或代码托管平台。它在你自己的机器上作为独立进程运行，规则、待处理和发送队列都由节点保管。

| 插件 | 收什么 | 发什么 |
|---|---|---|
| `github` | 拉取请求、评审、工作流和 `/todo` 评论，用 Webhook | 回复 Issue 或拉取请求 |
| [`gitlab`](docs/gitlab.md) | MR、失败的流水线和 `/anycon` 评论，用轮询，不需要公网入口 | 回复 MR |
| `feishu-app` | 提到机器人的 `/todo` 消息，用 Webhook | 在一个聊天里发消息和回复 |
| `feishu-custom` | 不收 | 发消息到一个群 |
| `telegram` | `/todo` 消息，用 Webhook | 在一个聊天里发消息和回复 |

## 构建和安装

需要 Rust，以及从源码构建的、支持插件的 Anycon 节点（目前还没有版本包含插件功能）。

```sh
cargo build --release
./target/release/anycon-plugins package gitlab target/gitlab-plugin
anycon plugin install target/gitlab-plugin
```

再按[接入指南](https://github.com/anycon-ai/anycon/blob/main/docs/integrations.md)添加凭据和规则。

**插件以你的系统用户身份运行。** 只安装信任的包。

## 自己写一个

插件可以是任何能通过标准输入输出使用[插件接口](https://github.com/anycon-ai/anycon/blob/main/docs/spec/integration-plugins.md)的可执行文件，也可以是一个由 Node.js 22 以上运行的 JavaScript 文件。可以从 [TypeScript 示例](examples/typescript)开始。代码放在你自己的仓库，第三方插件索引还在计划中。

## 许可证

[Apache-2.0](LICENSE)
