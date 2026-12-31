// 把标准输出留给协议帧。必须是入口的第一个 import。
//
// 依赖可能调用 console.log 或直接写 process.stdout，多出的一行会被宿主当成坏帧。
// import 按书写顺序执行，所以要单独成一个模块：写在 plugin.ts 的正文里，
// 会晚于所有依赖的初始化代码。宿主丢弃标准错误，改到那里的输出不会保存。

const write = process.stdout.write.bind(process.stdout)
process.stdout.write = process.stderr.write.bind(process.stderr)

// 平台按 UTF-16 长度截断文字时会留下半个 emoji（单独的代理项）。JSON.stringify 原样写出它的
// 转义，宿主的 JSON 解析器拒绝整帧并结束进程，平台每次重投结果都一样。换成 U+FFFD 再写。
const wellFormed = (_key: string, value: unknown) => (typeof value === 'string' ? value.toWellFormed() : value)

export function writeFrame(message: unknown): void {
  write(`${JSON.stringify(message, wellFormed)}\n`)
}
