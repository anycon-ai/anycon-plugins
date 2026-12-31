// 启动构建好的 dist/plugin.mjs，按协议逐行收发。只连回环地址。

import assert from 'node:assert/strict'
import { spawn, type ChildProcessByStdio } from 'node:child_process'
import { once } from 'node:events'
import { mkdtemp, rm } from 'node:fs/promises'
import { createServer, type IncomingHttpHeaders, type ServerResponse } from 'node:http'
import { createServer as createTcpServer, type AddressInfo, type Socket } from 'node:net'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import type { Readable, Writable } from 'node:stream'
import { test, type TestContext } from 'node:test'
import { setTimeout as sleep } from 'node:timers/promises'
import { fileURLToPath } from 'node:url'

const PLUGIN = fileURLToPath(new URL('../dist/plugin.mjs', import.meta.url))
const MAX_FRAME = 2 * 1024 * 1024

function within<T>(promise: Promise<T>, ms = 5000): Promise<T> {
  let timer: NodeJS.Timeout | undefined
  const timeout = new Promise<never>((_, reject) => {
    timer = setTimeout(() => reject(new Error('timed out')), ms)
  })
  return Promise.race([promise, timeout]).finally(() => clearTimeout(timer))
}

async function start(t: TestContext, preload?: string) {
  const cwd = await mkdtemp(join(tmpdir(), 'plugin-test-'))
  const env: NodeJS.ProcessEnv = {}
  if (process.platform === 'win32') env.SystemRoot = process.env.SystemRoot
  const args = preload ? ['--import', `data:text/javascript,${encodeURIComponent(preload)}`, PLUGIN] : [PLUGIN]
  // stderr 直接显示，启动崩溃时能看到原因；有预加载脚本时收下来检查。
  const stdio: ['pipe', 'pipe', 'pipe' | 'inherit'] = ['pipe', 'pipe', preload ? 'pipe' : 'inherit']
  const child = spawn(process.execPath, args, { cwd, env, stdio }) as ChildProcessByStdio<Writable, Readable, Readable | null>
  let errors = ''
  child.stderr?.setEncoding('utf8').on('data', (data: string) => (errors += data))
  const exited = once(child, 'close').then(([code]) => code as number | null)
  // 进程因坏帧退出后，剩下的写入会报 EPIPE。
  child.stdin.on('error', () => {})

  // 和宿主一样只按 \n 切。
  let output = ''
  const lines: string[] = []
  let wake = () => {}
  child.stdout.setEncoding('utf8').on('data', (data: string) => {
    const parts = (output + data).split('\n')
    output = parts.pop() ?? ''
    lines.push(...parts)
    wake()
  })
  let id = 0

  const plugin = {
    stderr: () => errors,
    frame(method: string, params: unknown): Buffer {
      return Buffer.from(`${JSON.stringify({ jsonrpc: '2.0', id: ++id, method, params })}\n`)
    },
    write(data: Buffer | string) {
      child.stdin.write(data)
    },
    async read(): Promise<{ jsonrpc: string; id: number; result?: unknown; error?: unknown }> {
      await within(
        (async () => {
          while (lines.length === 0) await new Promise<void>((resolve) => (wake = resolve))
        })(),
        12_000,
      )
      return JSON.parse(lines.shift() ?? '')
    },
    async call(method: string, params: unknown) {
      plugin.write(plugin.frame(method, params))
      const reply = await plugin.read()
      assert.equal(reply.jsonrpc, '2.0')
      assert.equal(reply.id, id)
      return reply
    },
    async result(method: string, params: unknown) {
      const reply = await plugin.call(method, params)
      assert.equal(reply.error, undefined)
      return reply.result
    },
    /** 关闭 stdin（或等进程自己退出），确认没有多余输出，返回退出码。 */
    async finish(close = true): Promise<number | null> {
      if (close) child.stdin.end()
      const code = await within(exited)
      assert.deepEqual(lines, [])
      assert.equal(output, '')
      return code
    },
  }
  t.after(async () => {
    child.kill()
    await within(exited)
    await rm(cwd, { recursive: true, force: true })
  })
  return plugin
}

const HANDSHAKE = { protocol: 1, plugin_id: 'example.hello' }

function settings(config: Record<string, string> = {}) {
  return {
    connection_id: 'connection-1',
    capabilities: ['receive.http', 'send.text'],
    config: {
      workspace_id: 'demo',
      allowed_senders: 'alice, bob',
      send_url: 'https://chat.example.com/messages',
      ...config,
    },
    secrets: { receive_token: 'fake-receive-token', send_token: 'fake-send-token' },
  }
}

async function connect(t: TestContext, config?: Record<string, string>) {
  const plugin = await start(t)
  await plugin.result('plugin.initialize', HANDSHAKE)
  assert.deepEqual(await plugin.result('connection.open', settings(config)), { account_id: 'demo' })
  return plugin
}

const MESSAGE = { workspace_id: 'demo', id: '42', sender: 'alice', text: 'Check the build' }

function hook(body: unknown, token = 'fake-receive-token') {
  const raw = typeof body === 'string' ? body : JSON.stringify(body)
  return {
    headers: { 'x-example-token': token },
    body_base64: Buffer.from(raw).toString('base64'),
    received_at_ms: 1,
  }
}

function received(text: string) {
  return {
    kind: 'events',
    events: [
      { id: '42', name: 'message.received', kind: 'message', fields: { workspace_id: 'demo' }, sender: 'alice', text },
    ],
  }
}

test('handshake echoes a matching request and exits cleanly', async (t) => {
  const plugin = await start(t)
  assert.deepEqual(await plugin.result('plugin.initialize', HANDSHAKE), HANDSHAKE)
  assert.ok((await plugin.call('plugin.unknown', {})).error)
  assert.equal(await plugin.finish(), 0)
})

test('handshake checks the protocol and echoes the id', async (t) => {
  const plugin = await start(t)
  assert.ok((await plugin.call('plugin.initialize', { protocol: 2, plugin_id: 'example.hello' })).error)
  assert.ok((await plugin.call('connection.open', settings())).error)
  // 复制示例后只改清单里的 id 也能握手。
  const renamed = { protocol: 1, plugin_id: 'alice.jira' }
  assert.deepEqual(await plugin.result('plugin.initialize', renamed), renamed)
})

test('connection.open checks the send URL and credentials', async (t) => {
  const plugin = await start(t)
  await plugin.result('plugin.initialize', HANDSHAKE)
  const refused = async (params: unknown) => {
    assert.deepEqual((await plugin.call('connection.open', params)).error, {
      code: -32602,
      message: 'invalid connection settings',
    })
  }
  for (const send_url of [
    'http://chat.example.com/messages',
    'https://user:password@chat.example.com/messages',
    'http://127.0.0.1.example.com/messages',
    'not a url',
  ]) {
    await refused(settings({ send_url }))
  }
  await refused({ ...settings(), secrets: { receive_token: 'fake-receive-token' } })
  await refused({ ...settings(), secrets: { send_token: 'fake-send-token' } })
  await refused(settings({ allowed_senders: '' }))
  await refused(settings({ workspace_id: '' }))
  for (const send_url of ['http://[::1]:9/', 'http://localhost:9/', 'https://chat.example.com/messages']) {
    assert.deepEqual(await plugin.result('connection.open', settings({ send_url })), { account_id: 'demo' })
  }
})

test('webhook accepts only authenticated messages from allowed senders', async (t) => {
  const plugin = await connect(t)
  const handle = (params: unknown) => plugin.result('webhook.handle', params)
  assert.deepEqual(await handle(hook(MESSAGE)), received('Check the build'))
  assert.deepEqual(await handle(hook(MESSAGE, 'wrong')), { kind: 'reject' })
  assert.deepEqual(await handle({ ...hook(MESSAGE), headers: {} }), { kind: 'reject' })
  for (const body of [
    { ...MESSAGE, sender: 'mallory' },
    { ...MESSAGE, workspace_id: 'other' },
    { ...MESSAGE, id: 42 },
    { ...MESSAGE, text: '  ' },
    '{not json',
    'null',
  ]) {
    assert.deepEqual(await handle(hook(body)), { kind: 'ignore' }, JSON.stringify(body))
  }
})

test('webhook limits match what the host accepts', async (t) => {
  const plugin = await connect(t)
  const kind = async (patch: object) =>
    ((await plugin.result('webhook.handle', hook({ ...MESSAGE, ...patch }))) as { kind: string }).kind
  // 按 UTF-8 字节计算。
  assert.equal(await kind({ id: 'é'.repeat(256) }), 'events')
  assert.equal(await kind({ id: `${'é'.repeat(256)}a` }), 'ignore')
  assert.equal(await kind({ text: `${'中'.repeat(5461)}a` }), 'events')
  assert.equal(await kind({ text: `${'中'.repeat(5461)}ab` }), 'ignore')
  // allowed_senders 是 'alice, bob'。
  assert.equal(await kind({ sender: 'bob' }), 'events')
})

test('a lone surrogate is replaced so the host can parse the reply', async (t) => {
  const plugin = await connect(t)
  const result = await plugin.result('webhook.handle', hook({ ...MESSAGE, text: 'cut \ud83d' }))
  assert.deepEqual(result, received('cut \ufffd'))
  const renamed = await plugin.result('webhook.handle', hook({ ...MESSAGE, id: '42\ud83d' }))
  assert.equal((renamed as { events: { id: string }[] }).events[0]?.id, '42\ufffd')
})

test('frames are split on newline bytes only', async (t) => {
  const plugin = await connect(t)
  // U+2028 原样放在帧里，而不是只在 base64 正文中。
  const text = '第一行\u2028第二行\u2029结束'
  const frame = plugin.frame('webhook.handle', { ...hook({ ...MESSAGE, text }), note: text })
  plugin.write(frame)
  assert.deepEqual((await plugin.read()).result, received(text))

  plugin.write(
    Buffer.concat([plugin.frame('webhook.handle', hook(MESSAGE)), plugin.frame('webhook.handle', hook(MESSAGE, 'x'))]),
  )
  assert.deepEqual((await plugin.read()).result, received('Check the build'))
  assert.deepEqual((await plugin.read()).result, { kind: 'reject' })
  assert.equal(await plugin.finish(), 0)
})

test('a character split across writes arrives intact', async (t) => {
  const remote = await server(t, (response) => response.end())
  const plugin = await connect(t, { send_url: remote.url })
  const text = '构建通过\u2028😀'
  const frame = plugin.frame('delivery.send', { ...DELIVERY, text })
  // 在一个多字节字符中间切开。
  const middle = frame.indexOf(Buffer.from('建')) + 1
  plugin.write(frame.subarray(0, middle))
  await sleep(100)
  plugin.write(frame.subarray(middle))
  assert.deepEqual((await plugin.read()).result, { status: 'sent', external_id: null })
  assert.equal((JSON.parse(remote.requests[0]?.body ?? '') as { text: string }).text, text)
})

/** 把一条 webhook.handle 帧填充到指定长度（不含换行）。 */
function padded(plugin: Awaited<ReturnType<typeof start>>, length: number): Buffer {
  const empty = plugin.frame('webhook.handle', { ...hook(MESSAGE), pad: '' }).length - 1
  return plugin.frame('webhook.handle', { ...hook(MESSAGE), pad: 'x'.repeat(length - empty) })
}

test('the largest frame the host can send is accepted', async (t) => {
  const plugin = await connect(t)
  const frame = padded(plugin, MAX_FRAME)
  assert.equal(frame.length, MAX_FRAME + 1)
  plugin.write(frame)
  assert.deepEqual((await plugin.read()).result, received('Check the build'))
  assert.equal(await plugin.finish(), 0)
})

test('a bad or oversized frame ends the process with an error', async (t) => {
  const bad = async (write: (plugin: Awaited<ReturnType<typeof start>>) => Buffer | string, close = false) => {
    const plugin = await connect(t)
    plugin.write(write(plugin))
    assert.equal(await plugin.finish(close), 1)
  }
  await bad(() => 'not json\n')
  await bad(() => '{"jsonrpc":"1.0","id":9,"method":"x","params":{}}\n')
  await bad((plugin) => padded(plugin, MAX_FRAME + 1))
  await bad(() => 'x'.repeat(MAX_FRAME + 1))
  await bad(() => '{"jsonrpc":', true)
})

test('output from dependencies goes to stderr', async (t) => {
  // 预加载脚本模拟依赖：stdin 结束时插件早已加载完，这时写标准输出的内容应当被改道。
  const plugin = await start(
    t,
    "process.stdin.once('end', () => { console.log('via-log'); console.info('via-info'); process.stdout.write('via-write\\n') })",
  )
  await plugin.result('plugin.initialize', HANDSHAKE)
  assert.equal(await plugin.finish(), 0)
  for (const noise of ['via-log', 'via-info', 'via-write']) assert.ok(plugin.stderr().includes(noise), noise)
})

interface Received {
  method: string | undefined
  url: string | undefined
  headers: IncomingHttpHeaders
  body: string
}

async function server(t: TestContext, respond: (response: ServerResponse) => void) {
  const requests: Received[] = []
  const http = createServer((request, response) => {
    let body = ''
    request.setEncoding('utf8').on('data', (data: string) => (body += data))
    request.on('end', () => {
      requests.push({ method: request.method, url: request.url, headers: request.headers, body })
      respond(response)
    })
  })
  await within(once(http.listen(0, '127.0.0.1'), 'listening'))
  const close = async () => {
    if (!http.listening) return
    http.closeAllConnections()
    await within(once(http.close(), 'close'))
  }
  t.after(close)
  const { port } = http.address() as AddressInfo
  return { url: `http://127.0.0.1:${port}/messages`, port, requests, close }
}

const DELIVERY = { delivery_id: 'delivery-1', text: 'Build passed', target: {} }

test('delivery.send posts the message and maps the response', async (t) => {
  let reply: [number, Record<string, string>] = [200, {}]
  const remote = await server(t, (response) => response.writeHead(...reply).end('ignored body'))
  const plugin = await connect(t, { send_url: remote.url })
  const cases: [number, Record<string, string>, object][] = [
    [200, {}, { status: 'sent', external_id: null }],
    [204, {}, { status: 'sent', external_id: null }],
    [401, {}, { status: 'unauthorized' }],
    [403, {}, { status: 'failed' }],
    [429, { 'retry-after': '7' }, { status: 'retry', retry_after_ms: 7000 }],
    [429, { 'retry-after': 'later' }, { status: 'retry', retry_after_ms: 5000 }],
    [404, {}, { status: 'failed' }],
    [500, {}, { status: 'uncertain' }],
    [302, { location: '/elsewhere' }, { status: 'failed' }],
  ]
  for (const [status, headers, expected] of cases) {
    reply = [status, headers]
    assert.deepEqual(await plugin.result('delivery.send', DELIVERY), expected, `HTTP ${status}`)
  }
  // 重定向没有被跟随：每次投递只有一个请求。
  assert.equal(remote.requests.length, cases.length)
  const [first] = remote.requests
  assert.equal(first?.method, 'POST')
  assert.equal(first?.url, '/messages')
  assert.equal(first?.headers.authorization, 'Bearer fake-send-token')
  assert.equal(first?.headers['content-type'], 'application/json')
  assert.deepEqual(JSON.parse(first?.body ?? ''), { id: 'delivery-1', workspace_id: 'demo', text: 'Build passed' })
  assert.equal(await plugin.finish(), 0)
})

test('delivery.send refuses replies and explicit targets without a request', async (t) => {
  const remote = await server(t, (response) => response.end())
  const plugin = await connect(t, { send_url: remote.url })
  for (const params of [
    { ...DELIVERY, target: { room: 'other' } },
    { ...DELIVERY, reply_ref: 'message-1' },
    { delivery_id: 'delivery-1', text: 'Build passed', reply_ref: 'message-1' },
    { delivery_id: 'delivery-1', text: 'Build passed' },
  ]) {
    assert.deepEqual(await plugin.result('delivery.send', params), { status: 'failed' })
  }
  assert.equal(remote.requests.length, 0)
})

test('a refused connection is retried', async (t) => {
  const remote = await server(t, () => {})
  await remote.close()
  // localhost 可能解析出多个地址，走 AggregateError 的路径。
  for (const host of ['127.0.0.1', 'localhost']) {
    const plugin = await connect(t, { send_url: `http://${host}:${remote.port}/` })
    assert.deepEqual(await plugin.result('delivery.send', DELIVERY), { status: 'retry', retry_after_ms: 5000 }, host)
  }
})

test('a connection lost after the request is uncertain', async (t) => {
  const losses: Record<string, (socket: Socket) => void> = {
    FIN: (socket) => socket.destroy(),
    RST: (socket) => socket.resetAndDestroy(),
    'HTTP 101': (socket) => socket.write('HTTP/1.1 101 Switching Protocols\r\nUpgrade: x\r\nConnection: Upgrade\r\n\r\n'),
  }
  for (const [name, lose] of Object.entries(losses)) {
    const remote = await server(t, (response) => lose(response.socket as Socket))
    const plugin = await connect(t, { send_url: remote.url })
    assert.deepEqual(await plugin.result('delivery.send', DELIVERY), { status: 'uncertain' }, name)
    assert.equal(remote.requests.length, 1)
  }
})

test('silence after the request is uncertain', async (t) => {
  const remote = await server(t, () => {})
  const plugin = await connect(t, { send_url: remote.url })
  const started = Date.now()
  assert.deepEqual(await plugin.result('delivery.send', DELIVERY), { status: 'uncertain' })
  assert.ok(Date.now() - started < 8000)
})

test('an unanswered TLS handshake is retried', async (t) => {
  const sockets: Socket[] = []
  const silent = createTcpServer((socket) => sockets.push(socket.on('error', () => {})))
  await within(once(silent.listen(0, '127.0.0.1'), 'listening'))
  t.after(() => {
    for (const socket of sockets) socket.destroy()
    silent.close()
  })
  const { port } = silent.address() as AddressInfo
  const plugin = await connect(t, { send_url: `https://127.0.0.1:${port}/` })
  assert.deepEqual(await plugin.result('delivery.send', DELIVERY), { status: 'retry', retry_after_ms: 5000 })
  assert.equal(sockets.length, 1)
})
