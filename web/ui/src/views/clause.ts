import type { Clause, ClauseRef } from '../model/policy'

/** 一个副本要求条目写成一句话，各页面提到条目时都用它，不直接写 n of 选择器。 */
export function clauseText(r: Clause): string {
  const count = r.n === 'all' ? '每个各一份' : `${r.n} 份`
  const where = r.selector ? `放在 ${r.selector}` : '放在任意存储位置'
  return `${count}，${where}${r.spreadBy ? `，${r.spreadBy} 相同的至多一份` : ''}`
}

/** “副本要求名：条目”。 */
export function clauseRefText(x: ClauseRef): string {
  return `${x.requirement}：${clauseText(x.clause)}`
}
