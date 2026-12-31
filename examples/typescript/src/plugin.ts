// 示例插件：接收一个虚构聊天服务的 HTTP 回调，并向它发送文本。
// 宿主每个连接启动一个进程，用标准输入输出逐行传 JSON-RPC 2.0。

import { writeFrame } from './stdout.ts'
import { createHash, timingSafeEqual } from 'node:crypto'
import http from 'node:http'
import https from 'node:https'
import type { Initialize, Open, Opened, Request, Send, SendResult, WebhookRequest, WebhookResult } from './protocol.ts'

const MAX_FRAME = 2 * 1024 * 1024
let initialized = false
let connection: Open | undefined

/** 错误文字固定，不拼接设置、凭据或收到的内容。 */
class Refused extends Error {}

function initialize(params: Initialize): Initialize {
  // 宿主按清单里的 id 启动进程并核对回应，原样返回即可。
  if (params.protocol !== 1) throw new Refused('unsupported protocol')
  initialized = true
  return { protocol: params.protocol, plugin_id: params.plugin_id }
}

/** 凭据只发往 HTTPS 地址；回环地址不出本机，允许 HTTP 方便调试。 */
function validSendUrl(value: string): boolean {
  if (!URL.canParse(value)) return false
  const url = new URL(value)
  if (url.username || url.password) return false
  const loopback = ['127.0.0.1', '[::1]', 'localhost'].includes(url.hostname)
  return url.protocol === 'https:' || (url.protocol === 'http:' && loopback)
}

function open(params: Open): Opened {
  const { capabilities, config, secrets } = params
  // 令牌要放进请求头，只接受可见的 ASCII 字符。
  const token = (key: string) => /^[\x21-\x7e]+$/.test(secrets[key] ?? '')
  const valid =
    capabilities.length > 0 &&
    capabilities.every((c) => c === 'receive.http' || c === 'send.text') &&
    /^[\w.-]{1,128}$/.test(config.workspace_id ?? '') &&
    (!capabilities.includes('receive.http') || (token('receive_token') && !!config.allowed_senders)) &&
    (!capabilities.includes('send.text') || (token('send_token') && validSendUrl(config.send_url ?? '')))
  if (!valid) throw new Refused('invalid connection settings')
  connection = params
  // account_id 标明绑定的账号，同一个值每次都要一样。
  return { account_id: config.workspace_id ?? null }
}

// 先取摘要，两边长度一定相同，比较耗时也不随内容变化。
const digest = (value: string) => createHash('sha256').update(value).digest()

/** 宿主不接受空的、过长的或带控制字符的 ID。 */
function isId(value: unknown, max: number): value is string {
  return typeof value === 'string' && value !== '' && Buffer.byteLength(value) <= max && !/\p{Cc}/u.test(value)
}

function webhook({ config, secrets }: Open, request: WebhookRequest): WebhookResult {
  const given = request.headers['x-example-token']
  const expected = secrets.receive_token
  // 没有收件密钥就无法认证，一律拒绝。
  if (given === undefined || !expected) return { kind: 'reject' }
  if (!timingSafeEqual(digest(given), digest(expected))) return { kind: 'reject' }

  // 认证通过但用不上的内容返回 ignore，平台就不会反复重投。
  let body: Record<string, unknown>
  try {
    const text = new TextDecoder('utf-8', { fatal: true }).decode(Buffer.from(request.body_base64, 'base64'))
    body = JSON.parse(text) ?? {}
  } catch {
    return { kind: 'ignore' }
  }
  const { workspace_id, id, sender, text } = body
  const allowed = (config.allowed_senders ?? '').split(',').map((item) => item.trim())
  if (
    workspace_id !== config.workspace_id ||
    !isId(id, 512) ||
    !isId(sender, 256) ||
    !allowed.includes(sender) ||
    typeof text !== 'string' ||
    text.trim() === '' ||
    Buffer.byteLength(text) > 16 * 1024 ||
    text.includes('\0')
  ) {
    return { kind: 'ignore' }
  }
  const fields = { workspace_id: String(workspace_id) }
  return { kind: 'events', events: [{ id, name: 'message.received', kind: 'message', fields, sender, text }] }
}

type Reply = { status: number; retryAfter: string }

/**
 * 用 node:http(s) 而不是 fetch：能看到连接什么时候建好。建好之前的失败一定没有发出，可以重试；
 * 之后的失败分不清是否已经发出。它也不跟随重定向，`agent: false` 每次新建连接。
 */
function post(url: URL, token: string, body: string): Promise<Reply | SendResult> {
  const tls = url.protocol === 'https:'
  return new Promise((resolve) => {
    let connected = false
    const failed = () =>
      resolve(connected ? { status: 'uncertain' } : { status: 'retry', retry_after_ms: 5000 })
    const headers = { authorization: `Bearer ${token}`, 'content-type': 'application/json' }
    // 要明显短于宿主的 10 秒。发送挂起时，同一连接的回调也在排队。
    const options = { method: 'POST', headers, agent: false, signal: AbortSignal.timeout(5000) } as const
    const request = (tls ? https : http).request(url, options, (response) => {
      response.destroy() // 只看状态码，不读正文。
      resolve({ status: response.statusCode ?? 0, retryAfter: response.headers['retry-after'] ?? '' })
    })
    request.on('socket', (socket) => socket.once(tls ? 'secureConnect' : 'connect', () => (connected = true)))
    request.on('error', failed)
    // 有些响应（例如 101）只关闭连接而不报错。已经有结果时，这里的调用不起作用。
    request.on('close', failed)
    request.end(body)
  })
}

/** retry 只用于确定没有发出的情况；可能已经发出时返回 uncertain，宿主不会重发。 */
async function send({ config, secrets }: Open, request: Send): Promise<SendResult> {
  // 目标固定为 send_url，所以只接受空的 target。
  const { target, reply_ref, delivery_id, text } = request
  if (reply_ref != null || !target || Object.keys(target).length > 0) return { status: 'failed' }
  // 对方可以用 id 去重。
  const body = JSON.stringify({ id: delivery_id, workspace_id: config.workspace_id, text })
  const reply = await post(new URL(config.send_url ?? ''), secrets.send_token ?? '', body)
  if (!('retryAfter' in reply)) return reply
  const { status, retryAfter } = reply
  // 这个虚构服务只看状态码。有些平台返回 200 而在正文里报错，这时要先读正文确认成功，再返回 sent。
  if (status >= 200 && status < 300) return { status: 'sent', external_id: null }
  // unauthorized 会暂停整个连接的发送并取消排队的消息。很多平台的 403 只是某个目标没有权限，
  // 所以只有 401 这样做，403 只让这一条失败。
  if (status === 401) return { status: 'unauthorized' }
  if (status === 429) {
    const seconds = /^\d+$/.test(retryAfter) ? Math.min(Math.max(Number(retryAfter), 1), 86_400) : 5
    return { status: 'retry', retry_after_ms: seconds * 1000 }
  }
  return { status: status >= 500 ? 'uncertain' : 'failed' }
}

async function dispatch(method: string, params: unknown): Promise<unknown> {
  if (method === 'plugin.initialize') return initialize(params as Initialize)
  if (initialized && method === 'connection.open') return open(params as Open)
  if (connection && method === 'webhook.handle') return webhook(connection, params as WebhookRequest)
  if (connection && method === 'delivery.send') return send(connection, params as Send)
  throw new Refused('method not available')
}

async function handle(frame: Buffer): Promise<void> {
  // 解析失败会抛到外层，进程退出。
  const request = JSON.parse(new TextDecoder('utf-8', { fatal: true }).decode(frame)) as Request
  const { jsonrpc, id, method, params } = request
  if (jsonrpc !== '2.0' || typeof id !== 'number' || typeof method !== 'string') throw new Error('bad frame')
  try {
    writeFrame({ jsonrpc, id, result: await dispatch(method, params) })
  } catch (error) {
    const message = error instanceof Refused ? error.message : 'invalid plugin request'
    writeFrame({ jsonrpc, id, error: { code: -32602, message } })
  }
}

// 不用 node:readline：较新的 Node（24 会，22 的部分版本不会）把 U+2028、U+2029 也当换行，而
// JSON 字符串里可以原样出现这两个字符，一帧会被拆成两段。这里只按字节 0x0A 切，凑齐一帧再解码，
// 跨 chunk 的多字节字符不会损坏。
async function main(): Promise<void> {
  let pending = Buffer.alloc(0)
  for await (const chunk of process.stdin) {
    pending = Buffer.concat([pending, chunk as Buffer])
    for (;;) {
      const end = pending.indexOf(0x0a)
      // 上限不含换行。还没收到换行时也要检查，避免无限攒数据。
      if ((end < 0 ? pending.length : end) > MAX_FRAME) throw new Error('frame too large')
      if (end < 0) break
      await handle(pending.subarray(0, end))
      pending = pending.subarray(end + 1)
    }
  }
  if (pending.length > 0) throw new Error('incomplete frame')
}

// 只设退出码，让已经写出的响应正常送达。
main().catch(() => {
  process.exitCode = 1
})
