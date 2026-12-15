// 在容器里运行：打开展示页，给每个故事截图，报告脚本错误和窄屏下的横向溢出。
// 用法：node shoot.mjs <输出目录>；有错误时退出码为 1。
import { createRequire } from 'node:module'

// puppeteer-core 装在镜像的 /tools 里；ESM 的 import 不读 NODE_PATH，所以从那里 require。
const puppeteer = createRequire('/tools/')('puppeteer-core')

const out = process.argv[2] ?? '/out'
const url = 'http://127.0.0.1:5173/showcase.html'

for (let i = 0; i < 60; i++) {
  try {
    if ((await fetch(url)).ok) break
  } catch {
    await new Promise((r) => setTimeout(r, 500))
  }
}

const browser = await puppeteer.launch({ executablePath: '/usr/bin/chromium', args: ['--no-sandbox'] })
const page = await browser.newPage()
const errors = []
page.on('pageerror', (e) => errors.push(String(e)))
// 字体来自网络，容器里可能取不到，不算错误
page.on('console', (m) => m.type() === 'error' && !/Failed to load resource/.test(m.text()) && errors.push(m.text()))

await page.setViewport({ width: 1280, height: 900 })
await page.goto(url, { waitUntil: 'networkidle0' })
const ids = await page.$$eval('section[id]', (els) => els.map((e) => e.id))
for (const id of ids) await (await page.$('#' + id)).screenshot({ path: `${out}/${id}.png` })

await page.setViewport({ width: 480, height: 900 })
await new Promise((r) => setTimeout(r, 300))
const overflow = await page.evaluate(() => document.documentElement.scrollWidth > innerWidth)

console.log(`${ids.length} 个故事已截图到 ${out}`)
console.log(`窄屏（480）横向溢出：${overflow ? '有' : '没有'}`)
console.log(`脚本错误：${errors.length ? '\n' + errors.join('\n') : '没有'}`)
await browser.close()
process.exit(errors.length || overflow ? 1 : 0)
