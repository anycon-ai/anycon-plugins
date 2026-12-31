// 把插件和它的依赖打成 dist/plugin.mjs，再把清单放到旁边。dist/ 就是可安装的插件包。
import { copyFile, rm } from 'node:fs/promises'
import { build } from 'esbuild'

await rm('dist', { recursive: true, force: true })
await build({
  entryPoints: ['src/plugin.ts'],
  outfile: 'dist/plugin.mjs',
  bundle: true,
  format: 'esm',
  platform: 'node',
  target: 'node22',
  // CommonJS 依赖打进 ESM 后仍会调用 require 加载 Node 自带模块。
  // 换个名字导入，避免和依赖自己导入的 createRequire 重名。
  banner: { js: "import { createRequire as nodeRequire } from 'node:module';\nconst require = nodeRequire(import.meta.url);" },
})
await copyFile('plugin.toml', 'dist/plugin.toml')
