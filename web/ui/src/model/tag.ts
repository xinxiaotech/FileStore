/** 一个标签：键和值。存储位置标签、文件标签、绑定条件、新文件规则都用这个形状；值可以是空串。 */
export interface Tag {
  key: string
  value: string
}

/** 标签写成“键=值”给人看，多个用逗号隔开。 */
export function tagsText(tags: Tag[]): string {
  return tags.map((t) => `${t.key}=${t.value}`).join(', ')
}

/** 哪一种标签：文件标签（包括绑定条件和新文件规则里的）和存储位置标签的写法不一样，都照服务端的规则。 */
export type TagKind = 'file' | 'location'

const bytes = (s: string) => new TextEncoder().encode(s).length
const MAX = { key: 200, value: 1024 }

/** 首尾的空白保存时去掉；键和值都空的行不算。 */
export const cleanTags = (tags: Tag[]): Tag[] => tags.map((t) => ({ key: t.key.trim(), value: t.value.trim() })).filter((t) => t.key || t.value)

function textProblem(text: string, what: 'key' | 'value', kind: TagKind): string | undefined {
  const name = what === 'key' ? '键' : '值'
  const banned = kind === 'location' && what === 'value' ? [','] : ['=', ',']
  const found = banned.find((c) => text.includes(c))
  if (found) return `${name}里不能有${found === '=' ? '等号' : '逗号'}`
  if ([...text].some((c) => c < ' ' || (c >= '\u007f' && c <= '\u009f'))) return `${name}里不能有换行等控制字符`
  if (kind === 'file' && bytes(text) > MAX[what]) return `${name}太长：${bytes(text)} 字节，至多 ${MAX[what]} 字节（一个汉字 3 字节）`
  return undefined
}

/** 第 i 行现在有什么写得不对；没有时两个都不给。 */
export function tagProblem(tags: Tag[], i: number, kind: TagKind): { key?: string; value?: string } {
  const key = tags[i].key.trim()
  const value = tags[i].value.trim()
  if (!key && !value) return {}
  return {
    key: !key ? '键不能为空' : textProblem(key, 'key', kind) ?? (tags.findIndex((t) => t.key.trim() === key) !== i ? '这个键上面已经有了，一个键只有一个值' : undefined),
    value: textProblem(value, 'value', kind),
  }
}

/** 第一处写得不对的地方；都能写时返回 null。 */
export function tagsProblem(tags: Tag[], kind: TagKind): string | null {
  for (let i = 0; i < tags.length; i++) {
    const p = tagProblem(tags, i, kind)
    const text = p.key ?? p.value
    if (text) return `第 ${i + 1} 个标签：${text}`
  }
  return null
}
