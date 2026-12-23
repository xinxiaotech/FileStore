import type { ReactNode } from 'react'

/** 一个故事：某个视图在某种状态下的样子。`bare`：不带外框的单个部件或对话框，放在页面底色上。 */
export interface Story { id: string; title: string; desc: string; el: ReactNode; bare?: boolean }

/** 一组故事，一组一个文件。`order` 决定目录里的先后，留着间隔方便插入。 */
export interface StoryGroup { id: string; title: string; order: number; stories: Story[] }

/** `groups/` 里的每个文件默认导出一组，放进去就会出现，不用在别处登记。 */
const files = import.meta.glob<StoryGroup>('./groups/*.tsx', { eager: true, import: 'default' })

export const groups: StoryGroup[] = Object.values(files).sort((a, b) => a.order - b.order || a.id.localeCompare(b.id))

// 地址里只写 id，组和故事的 id 都不能重复：重复的那个永远打不开，直接报错。
const seen = new Set<string>()
for (const id of groups.flatMap((g) => [g.id, ...g.stories.map((s) => s.id)])) {
  if (seen.has(id)) throw new Error(`展示页里的 id 重复：${id}`)
  seen.add(id)
}

/** 地址里 `#` 后面的部分对应哪一组、哪个故事：`组`、`组/故事`，或者只有故事 id（以前的链接）。空的是第一组；找不到时没有 group。 */
export function resolve(hash: string): { group?: StoryGroup; story?: string } {
  const at = hash.replace(/^#/, '')
  if (!at) return { group: groups[0] }
  const [first, second] = at.split('/')
  const group = groups.find((g) => g.id === first)
  if (group && !second) return { group }
  // 故事以后可能换组：按故事 id 找，不管地址里写的是哪一组。
  const story = second ?? first
  const owner = groups.find((g) => g.stories.some((s) => s.id === story))
  return owner ? { group: owner, story } : {}
}

/** 按标题、说明、id 找故事，几个词用空格隔开，都要有。组的标题或 id 也算，所以输入组名会列出整组。 */
export function search(query: string): StoryGroup[] {
  const words = query.toLowerCase().split(/\s+/).filter(Boolean)
  if (words.length === 0) return groups
  return groups
    .map((g) => ({ ...g, stories: g.stories.filter((s) => {
      const text = [g.title, g.id, s.title, s.desc, s.id].join('\n').toLowerCase()
      return words.every((w) => text.includes(w))
    }) }))
    .filter((g) => g.stories.length > 0)
}
