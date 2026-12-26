import react from '@vitejs/plugin-react'
import { defineConfig, type Plugin } from 'vite'
import { viteSingleFile } from 'vite-plugin-singlefile'

/** 记下真正打进界面的 npm 包，写在 dist/bundled-packages.json；licenses/generate.py 按它收集许可文本。 */
function bundledPackages(): Plugin {
  return {
    name: 'bundled-packages',
    apply: 'build',
    generateBundle(_, bundle) {
      const names = new Set<string>()
      for (const chunk of Object.values(bundle)) {
        if (chunk.type !== 'chunk') continue
        for (const [id, m] of Object.entries(chunk.modules)) {
          if (m.renderedLength === 0) continue
          // 构建工具自己加进来的代码，编号以 \0 开头，例如 \0rolldown/runtime.js。
          const name = id.startsWith('\0')
            ? /^\0(rolldown|vite)\//.exec(id)?.[1] ?? id.slice(1)
            : id.split('\\').join('/').split('/node_modules/').slice(1).pop()?.match(/^(@[^/]+\/)?[^/]+/)?.[0]
          if (name) names.add(name)
        }
      }
      this.emitFile({ type: 'asset', fileName: 'bundled-packages.json', source: JSON.stringify([...names].sort()) + '\n' })
    },
  }
}

// 构建成一个自包含的 index.html，由服务端嵌进二进制。
// 开发时 `npm run dev`，接口请求转发给本机运行的 filestore serve；
// 它不在默认地址时用环境变量 FILESTORE_API 指出，例如 FILESTORE_API=http://127.0.0.1:18080。
const backend = { target: process.env.FILESTORE_API ?? 'http://127.0.0.1:8080', changeOrigin: false }

export default defineConfig({
  plugins: [react(), bundledPackages(), viteSingleFile()],
  server: { proxy: { '/api': backend, '/third-party-licenses.txt': backend } },
})
