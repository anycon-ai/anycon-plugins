// 本示例用到的插件协议类型。以 anycon 仓库 `crates/protocol/src/integration.rs` 的 Rust 类型为准。

export type Capability = 'receive.http' | 'send.text'
export type Fields = Record<string, string>

export interface Request {
  jsonrpc: '2.0'
  id: number
  method: string
  params: unknown
}

/** plugin.initialize 的参数和结果。 */
export interface Initialize {
  protocol: number
  plugin_id: string
}

export interface Open {
  connection_id: string
  capabilities: Capability[]
  config: Fields
  secrets: Fields
}

export interface Opened {
  account_id: string | null
}

export interface WebhookRequest {
  headers: Fields
  body_base64: string
  received_at_ms: number
}

export interface Event {
  id: string
  name: string
  kind: 'signal' | 'message'
  fields: Fields
  sender: string | null
  text: string | null
}

export type WebhookResult = { kind: 'reject' } | { kind: 'ignore' } | { kind: 'events'; events: Event[] }

export interface Send {
  delivery_id: string
  text: string
  target?: Fields | null
  reply_ref?: string | null
}

export type SendResult =
  | { status: 'sent'; external_id: string | null }
  | { status: 'retry'; retry_after_ms: number | null }
  | { status: 'failed' | 'uncertain' | 'unauthorized' }
