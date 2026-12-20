/** 一个标签：键和值。存储位置标签、文件标签、绑定条件、新文件规则都用这个形状；值可以是空串。 */
export interface Tag {
  key: string
  value: string
}

/** 标签写成“键=值”给人看，多个用逗号隔开。 */
export function tagsText(tags: Tag[]): string {
  return tags.map((t) => `${t.key}=${t.value}`).join(', ')
}
