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
// 每截一张，浏览器都要把整页重新排版、绘制一遍：只留着要截的那个故事，不然一百多个故事的长页面每张要好几秒。
await page.addStyleTag({ content: 'section[id]:not([data-shoot]) { display: none !important }' })
for (const id of ids) {
  await page.$eval('#' + id, (e) => e.setAttribute('data-shoot', ''))
  await (await page.$('#' + id)).screenshot({ path: `${out}/${id}.png` })
  await page.$eval('#' + id, (e) => e.removeAttribute('data-shoot'))
}
await page.evaluate(() => document.querySelectorAll('section[id]').forEach((e) => e.setAttribute('data-shoot', '')))

await page.setViewport({ width: 480, height: 900 })
await new Promise((r) => setTimeout(r, 300))
const overflow = await page.evaluate(() => document.documentElement.scrollWidth > innerWidth)

console.log(`${ids.length} 个故事已截图到 ${out}`)
console.log(`窄屏（480）横向溢出：${overflow ? '有' : '没有'}`)
console.log(`脚本错误：${errors.length ? '\n' + errors.join('\n') : '没有'}`)
await browser.close()
process.exit(errors.length || overflow ? 1 : 0)
