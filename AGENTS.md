# anycon-plugins — 给 coding agent 的工作约定

[anycon](https://github.com/anycon-ai/anycon) 的官方平台插件。每个连接是一个独立进程，用标准输入输出和节点通信，接口见[插件接口](https://github.com/anycon-ai/anycon/blob/main/docs/spec/integration-plugins.md)。规则、去重、存储和重试都由节点负责，插件只管平台的认证、解析和发送。

## 不可违反

- 接口类型以 anycon 仓库的 `anycon-protocol` 为准，这里不重复定义。`examples/typescript` 例外：它自带一份最小的类型，方便第三方作者照抄。
- 标准输出只写协议帧。错误文字和返回给节点的结果里不出现凭据、平台的原始响应和消息正文。
- 发送结果要分清楚：确定没有发出去才返回 `retry`，可能已经发出的返回 `uncertain`。
- 凭据只发给用户配置的地址，不跟随重定向，不用代理环境变量。
- 测试不连外网，不用真实账号。代码、文档和测试里只写示例域名和编造的 ID。

## 命令

- `cargo fmt --all -- --check`
- `cargo clippy --workspace --all-targets -- -D warnings`
- `cargo test -p anycon-plugins`：插件自己的测试，很快。
- `cargo test -p anycon-plugins-host-tests`：和真实节点一起跑，第一次要编译整个 daemon，十分钟以上。
- `examples/typescript`：`npm ci`、`npm run typecheck`、`npm test`、`npm run build`

## 风格

- 依赖用 `cargo add -p <crate> <dep>`。
- 每个模块开头用中文 `//!` 说明职责，注释用中文，标识符用英文。打印给用户的文字用英文。
- 注释直接写事实和理由，不写任务编号或评审过程。
- 提交信息用 conventional commits。
