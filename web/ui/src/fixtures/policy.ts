import type { PolicyPreview, RuleDraft, RuleRow } from '../model/policy'

const GiB = 1024 ** 3

export const rules: RuleRow[] = [
  { id: '1', label: '#1', condition: '路径 /照片/**', requirements: ['2 of media=hdd，分散于 disk', '1 of media=cloud'], cacheText: '读缓存 1 of media=ssd · 14 天', status: { kind: 'ok', text: '达成' } },
  { id: '2', label: '#2', condition: '扩展名 .iso .dmg · 大于 4 GiB', requirements: ['1 of media=hdd'], cacheText: '不建缓存', status: { kind: 'warn', text: '37 个未达成' } },
  { id: '3', label: '#3', condition: '路径 /构建/**', requirements: ['1 of media=ssd'], cacheText: '写缓存 media=ssd · 写缓存写完即回报', status: { kind: 'warn', text: '有持久性窗口' } },
  { id: '4', label: '#4', condition: '属主 user · 修改超过 1 年', requirements: ['all of media=hdd，分散于 disk'], cacheText: '不建缓存', status: { kind: 'ok', text: '达成' } },
  { id: 'default', label: '默认', condition: '其余所有文件', requirements: ['2 of media=hdd，分散于 disk'], cacheText: '读缓存 1 of media=ssd · 7 天；写：先写全部，至少写成 1 份', status: { kind: 'ok', text: '达成' } },
]

export const draftPhotos: RuleDraft = {
  condition: '路径 /照片/**',
  requirements: [
    { n: '2', selector: 'media=hdd', spread: 'disk' },
    { n: '1', selector: 'media=cloud', spread: '' },
  ],
  readCache: true,
  readCacheText: '1 of media=ssd，有效期 14 天，被读取时续期',
  writeCache: false,
  writeFirst: '全部',
  writeAtLeast: '1',
  objectMax: '64 MiB',
  compress: false,
  encrypt: false,
}

export const preview: PolicyPreview = {
  objects: 3102,
  bytes: 94 * GiB,
  from: '外置盘 Seagate-4T',
  to: '网盘',
  space: { ok: true, text: '足够 · 网盘剩 804 GiB' },
}

export const previewNoSpace: PolicyPreview = { ...preview, space: { ok: false, text: '不足 · 网盘剩 12 GiB，还差 82 GiB' } }
