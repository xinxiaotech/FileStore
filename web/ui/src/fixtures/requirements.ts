import type { MatchedRequirement } from '../model/location'
import type { Clause } from '../model/policy'

/**
 * 示意用的起了名字的副本要求，只在这里定义一次。
 * 存储位置“匹配的副本要求”和放置策略页“匹配到的存储位置”都由它和存储位置的标签算出，免得两边对不上。
 */
export const REQUIREMENT_DEFS: { name: string; clauses: Clause[]; usedBy: string[] }[] = [
  { name: '保留', clauses: [{ n: 2, selector: 'media=hdd', spreadBy: 'disk' }], usedBy: ['默认策略 · 持久副本要求'] },
  { name: 'SSD 一份', clauses: [{ n: 1, selector: 'media=ssd', spreadBy: '' }], usedBy: ['第 4 条 · 写缓存', '默认策略 · 读缓存'] },
  { name: '常在线', clauses: [{ n: 1, selector: 'media=ssd', spreadBy: '' }, { n: 1, selector: 'media=hdd', spreadBy: '' }], usedBy: ['第 1 条 · 持久副本要求'] },
  // 第 3 条绑定（原始录像）编辑时要选的；保存前还没有人用。
  { name: '只存一份', clauses: [{ n: 1, selector: 'media=hdd', spreadBy: '' }], usedBy: [] },
  // 两块机械硬盘再加网盘一份。
  { name: '异地', clauses: [{ n: 2, selector: 'media=hdd', spreadBy: 'disk' }, { n: 1, selector: 'media=cloud', spreadBy: '' }], usedBy: ['第 2 条 · 持久副本要求'] },
  // 点名两个存储位置：不论它们的标签怎样改，都是这两个。
  { name: '随身和网盘', clauses: [{ n: 'all', selector: '', named: [{ id: 'a1d0…53be', name: '内置 SSD' }, { id: 'c04e…77f2', name: '网盘' }], spreadBy: '' }], usedBy: [] },
  // 没人用，选择器也匹配不到任何存储位置：编辑副本要求时的示例。
  { name: '磁带归档', clauses: [{ n: 1, selector: 'media=tape', spreadBy: '' }], usedBy: [] },
]

/** 选择器“键=值, 键=值”：存储位置的标签全部符合才算匹配；一个条件也没有时匹配所有存储位置。 */
export function selectorMatches(selector: string, tags: Record<string, string>): boolean {
  const parts = selector.split(',').map((s) => s.trim()).filter(Boolean)
  return parts.every((p) => {
    const [k, v = ''] = p.split('=').map((s) => s.trim())
    return tags[k] === v
  })
}

/** 条目的选择器是否匹配这个存储位置：点名的看 id，按标签的看标签。 */
export const clauseMatches = (c: Pick<Clause, 'selector' | 'named'>, l: { id: string; tags: Record<string, string> }) =>
  c.named ? c.named.some((x) => x.id === l.id) : selectorMatches(c.selector, l.tags)

/** 这个存储位置匹配到的副本要求。 */
export function matchedRequirements(id: string, tags: Record<string, string>): MatchedRequirement[] {
  return REQUIREMENT_DEFS.map((r) => ({ name: r.name, clauses: r.clauses, hit: r.clauses.flatMap((c, i) => (clauseMatches(c, { id, tags }) ? [i] : [])) })).filter((m) => m.hit.length > 0)
}
