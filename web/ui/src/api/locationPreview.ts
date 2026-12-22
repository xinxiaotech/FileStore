import { get, post } from '../api'
import type { LocationPreview } from '../model/locationPreview'

/** 要预览的改动。tags 是改后的全部标签，写法和保存标签的接口一样（见 tagsQuery）。 */
export type PreviewRequest = { name: string } & ({ change: 'drain'; noFallback: boolean } | { change: 'tags'; tags: string } | { change: 'enable' } | { change: 'remove' })

/**
 * 预览一次改动（`/api/location/preview`）：不改变任何东西。副本很多时要算几秒。
 * id 是自己起的，算的期间用它问进度、取消；signal 中断请求，服务端发现没有人等了也会停下。
 */
export const previewLocation = (r: PreviewRequest, id?: string, signal?: AbortSignal) =>
  get<LocationPreview>(
    '/api/location/preview',
    { name: r.name, change: r.change, no_fallback: r.change === 'drain' && r.noFallback, tags: r.change === 'tags' ? r.tags : undefined, id },
    signal,
  )

/** 是不是在排队、看过几个 object、一共几个；还没开始或者已经算完时是 null。 */
export const getPreviewProgress = (id: string) => get<{ queued: boolean; done: number; total: number } | null>('/api/location/preview/progress', { id })

export const cancelPreview = (id: string) => post('/api/location/preview/cancel', { id })
