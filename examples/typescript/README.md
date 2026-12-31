# TypeScript plugin example

[中文](README.zh-CN.md)

A small [Anycon](https://github.com/anycon-ai/anycon) platform plugin to copy. It connects to a made-up chat service:

- receives `message.received` from an HTTP callback, authenticated by the `x-example-token` header;
- sends text with a `POST` to one configured address, and reports whether it is safe to retry.

The plugin is [`src/plugin.ts`](src/plugin.ts); the manifest is [`plugin.toml`](plugin.toml). The interface is described in the [plugin protocol](https://github.com/anycon-ai/anycon/blob/main/docs/spec/integration-plugins.md) (Chinese).

## Build

You need Node.js 22 or later (the tests need 22.18 or later). Plugin support currently requires an Anycon node built from source.

```sh
npm ci
npm run typecheck
npm test
npm run build
```

The installable package is `dist/`.

## Install and configure

The chat service is made up. In another terminal, start a local stand-in that prints what it receives and answers 200:

```sh
node -e 'require("http").createServer((q,s)=>{q.pipe(process.stdout);q.on("end",()=>s.end())}).listen(8080,"127.0.0.1")'
```

Run the following on the node itself.

```sh
anycon plugin inspect dist
anycon plugin install dist
anycon integration configure example.hello --label "Example chat" \
  --capability receive.http --capability send.text \
  --field workspace_id=demo --field allowed_senders=alice \
  --field send_url=http://127.0.0.1:8080/
anycon integration status
```

`configure` prompts for `receive_token` and `send_token`; `--secret-file NAME=PATH` and `--secrets-stdin` also work. Do not put credentials in `--field` or elsewhere on the command line. `send_url` must use HTTPS, except on `127.0.0.1`, `[::1]` and `localhost`.

Add rules with the connection ID shown by `status`, then send a test message:

```sh
ID='connection ID'
anycon integration rule message.received inbox --source "$ID"
anycon integration rule notice.follow_up send --target-connection "$ID" --source-label "Dev machine"
anycon integration send "$ID" --text "Build passed"
```

Troubleshooting:

- When the plugin refuses the settings, the CLI only says `platform plugin could not complete the request`. Compare them with the checks in `open` in `src/plugin.ts`.
- An installed plugin is never overwritten. To install a new build, revoke its connections and uninstall the old one first:

```sh
anycon integration revoke "$ID"
anycon plugin uninstall example.hello
npm run build
anycon plugin install dist
```

## Try receiving locally

Set up the local listener ([setup guide](https://github.com/anycon-ai/anycon/blob/main/docs/integrations.md#5-配置节点和公网入口), Chinese: section 5 「配置节点和公网入口」, subsection 「只用自己的反向代理」), restart the daemon, and copy the callback path from `status`.

`anycon service restart` restarts an installed service. If the daemon runs in the foreground, stop it and run `anycon daemon` again instead.

```sh
anycon config set integration_listen 127.0.0.1:8959
anycon service restart
anycon integration status
```

The `read` line waits for you to type the receive token.

```sh
CALLBACK_PATH='/hooks/v1/...'
read -rs RECEIVE_TOKEN
printf 'x-example-token: %s\n' "$RECEIVE_TOKEN" | curl -i -H @- \
  -H 'content-type: application/json' \
  -d '{"workspace_id":"demo","id":"42","sender":"alice","text":"Check the build"}' \
  "http://127.0.0.1:8959$CALLBACK_PATH"
anycon integration inbox
```

The node drops a repeated `id`, so change it to send another message. An event `id` must be unique across all event types of one account.

## Make it your own

Copy this directory into your repository, then change:

- `plugin.toml`: ID, version, capabilities, credentials, fields, events and HTTP headers. Name the ID as your GitHub user or organization name, a dot, and a name, all lowercase, for example `alice.jira`.
- `src/plugin.ts`: the checks in `open`, authentication and parsing in `webhook`, the request and result mapping in `send`.

Keep these rules:

- The node copies only `plugin.mjs`, so every dependency must be bundled into it. No `node_modules`, no extra files.
- Standard output carries protocol frames only. Keep `import './stdout.ts'` first.
- The environment is empty and the working directory is temporary. Settings arrive in `connection.open`.
- Return `retry` only when you know nothing was sent. If you cannot tell, return `uncertain`.
- Some platforms answer 200 and report the error in the body. Read it and confirm success before returning `sent`.
- Some platforms put a token in the webhook URL itself. Declare such a URL in `[secrets]`, not in `[[fields]]`.
- Never put credentials or message text in errors.
