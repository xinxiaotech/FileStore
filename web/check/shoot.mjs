// 在容器里运行：打开展示页，一组一组地给每个故事截图，报告脚本错误和窄屏下的横向溢出。
// 用法：node shoot.mjs <输出目录> [组或故事 id…]；有错误、找不到要的组或组里没有故事时退出码为 1。
import { createRequire } from 'node:module'

// puppeteer-core 装在镜像的 /tools 里；ESM 的 import 不读 NODE_PATH，所以从那里 require。
const puppeteer = createRequire('/tools/')('puppeteer-core')

const out = process.argv[2] ?? '/out'
const wanted = process.argv.slice(3)
const url = 'http://127.0.0.1:5173/showcase.html'
/** 目录在左边占一列，剩下的宽度正好是故事的最大宽度（1232）。 */
const WIDE = 1560
const NARROW = [480, 390]

for (let i = 0; i < 60; i++) {
  try {
    if ((await fetch(url)).ok) break
  } catch {
    await new Promise((r) => setTimeout(r, 500))
  }
}

const browser = await puppeteer.launch({ executablePath: '/usr/bin/chromium', args: ['--no-sandbox'], timeout: 180_000 })
const page = await browser.newPage()
// 开发服务器第一次要现编译全部源码，机器忙时半分钟不够。
page.setDefaultTimeout(180_000)
const errors = []
let at = '打开页面'
const failed = (what) => errors.push(`${at}：${what}`)
page.on('pageerror', (e) => failed(String(e)))
// 字体来自网络，容器里可能取不到，不算错误
page.on('console', (m) => m.type() === 'error' && !/Failed to load resource/.test(m.text()) && failed(m.text()))

async function finish(code) {
  await browser.close()
  process.exit(code)
}
async function fail(text) {
  console.log(text)
  if (errors.length) console.log(errors.join('\n'))
  await finish(1)
}

await page.setViewport({ width: WIDE, height: 900 })
await page.goto(url, { waitUntil: 'networkidle0' })
const main = await page.$('main[data-groups]')
if (!main) await fail('展示页没有显示出来。')
const groups = await main.evaluate((e) => JSON.parse(e.dataset.groups))

const unknown = wanted.filter((w) => !groups.some((g) => g.id === w || g.stories.includes(w)))
if (unknown.length) await fail(`没有这个组或故事：${unknown.join('、')}\n现有的组：${groups.map((g) => `${g.id}（${g.title}）`).join('、')}`)
const plan = groups
  .map((g) => ({ ...g, shoot: wanted.length === 0 || wanted.includes(g.id) ? g.stories : g.stories.filter((s) => wanted.includes(s)), asked: wanted.length === 0 || wanted.includes(g.id) }))
  .filter((g) => g.asked || g.shoot.length)
const empty = plan.filter((g) => g.stories.length === 0)
if (empty.length) await fail(`组里没有故事：${empty.map((g) => `${g.id}（${g.title}）`).join('、')}`)

const overflow = []
let count = 0
for (const g of plan) {
  at = g.id
  await page.setViewport({ width: WIDE, height: 900 })
  await page.evaluate((id) => { location.hash = id }, g.id)
  await page.waitForSelector(`main[data-group="${g.id}"]`)
  const shown = await page.$$eval('main section[id]', (els) => els.map((e) => e.id))
  if (shown.join() !== g.stories.join()) await fail(`${g.id} 显示的故事和登记的不一样：${shown.join('、') || '一个也没有'}`)
  // 默认的截图会为每一张把整页重新排版、绘制一遍，长的组每张要一秒多：窗口改成装得下最高的故事，滚过去只截看得见的部分。
  const tallest = await page.$$eval('main section[id]', (els) => Math.max(...els.map((e) => e.offsetHeight)))
  await page.setViewport({ width: WIDE, height: Math.max(900, tallest + 40) })
  for (const id of g.shoot) {
    at = `${g.id}/${id}`
    await (await page.$(`[id="${id}"]`)).screenshot({ path: `${out}/${id}.png`, captureBeyondViewport: false })
    count++
  }
  at = g.id
  // 故事的边框会裁掉超出的部分，整页不会因此变宽：每个故事单独量，再量整页（目录和标题）。
  for (const width of NARROW) {
    await page.setViewport({ width, height: 900 })
    await page.evaluate(() => new Promise((r) => requestAnimationFrame(() => requestAnimationFrame(r))))
    const wide = await page.evaluate((ids) => [
      ...ids.map((id) => [id, document.getElementById(id).querySelector('.sc-frame')]),
      ['整页', document.documentElement],
    ].filter(([, e]) => e.scrollWidth > e.clientWidth).map(([id, e]) => `${id} 超出 ${e.scrollWidth - e.clientWidth} px`), g.shoot)
    overflow.push(...wide.map((w) => `${width}：${g.id}/${w}`))
  }
}

console.log(`${plan.length} 组 ${count} 个故事已截图到 ${out}`)
console.log(`窄屏（${NARROW.join('、')}）横向溢出：${overflow.length ? '\n' + overflow.join('\n') : '没有'}`)
console.log(`脚本错误：${errors.length ? '\n' + errors.join('\n') : '没有'}`)
await finish(errors.length || overflow.length ? 1 : 0)
