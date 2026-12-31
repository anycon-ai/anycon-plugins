# anycon-plugins

Official integration plugins for [Anycon](https://github.com/anycon-ai/anycon). [中文](README.zh-CN.md)

A plugin connects one Anycon node to a chat or code hosting platform. It runs on your own machine as a separate process. The node keeps the rules, the inbox and the send queue.

| Plugin | Receives | Sends |
|---|---|---|
| `github` | Pull requests, reviews, workflow runs and `/todo` comments, by webhook | Replies to an issue or pull request |
| [`gitlab`](docs/gitlab.md) | Merge requests, failed pipelines and `/anycon` comments, by polling. No public endpoint needed | Replies to a merge request |
| `feishu-app` | `/todo` messages that mention the bot, by webhook | Messages and replies in one chat |
| `feishu-custom` | Nothing | Messages to one group |
| `telegram` | `/todo` messages, by webhook | Messages and replies in one chat |

## Build and install

You need Rust and an Anycon node built from source that supports plugins (no release includes them yet).

```sh
cargo build --release
./target/release/anycon-plugins package gitlab target/gitlab-plugin
anycon plugin install target/gitlab-plugin
```

Then follow the [setup guide](https://github.com/anycon-ai/anycon/blob/main/docs/integrations.md) (Chinese) to add credentials and rules.

**A plugin runs with your user's permissions.** Install only packages you trust.

## Write your own

A plugin is any executable that speaks the [plugin protocol](https://github.com/anycon-ai/anycon/blob/main/docs/spec/integration-plugins.md) (Chinese) over standard input and output. It can also be a single JavaScript file that runs on Node.js 22 or later. Start from the [TypeScript example](examples/typescript). Keep the code in your own repository; an index for third-party plugins is planned.

## License

[Apache-2.0](LICENSE)
