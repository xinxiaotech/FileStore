import type { Clause, ClauseRef, NamedLocation } from '../model/policy'

/** 点名之后被移除的存储位置：没有名字了，带上 id 的开头，几个移除了的分得开。和后端的写法一致。 */
export const removedText = (id: string) => `已移除的存储位置 ${id.slice(0, 8)}`

/** 点名的存储位置写在一起：现在的名字。 */
export const namedText = (named: NamedLocation[]) => named.map((x) => x.name ?? removedText(x.id)).join('、')

/** 一个副本要求条目写成一句话，各页面提到条目时都用它，不直接写 n of 选择器。 */
export function clauseText(r: Clause): string {
  const count = r.n === 'all' ? '每个各一份' : `${r.n} 份`
  const place = r.named ? namedText(r.named) || '（还没有选存储位置）' : r.selector
  const where = place ? `放在 ${place}` : '放在任意存储位置'
  return `${count}，${where}${r.spreadBy ? `，${r.spreadBy} 相同的至多一份` : ''}`
}

/** “副本要求名：条目”。 */
export function clauseRefText(x: ClauseRef): string {
  return `${x.requirement}：${clauseText(x.clause)}`
}
