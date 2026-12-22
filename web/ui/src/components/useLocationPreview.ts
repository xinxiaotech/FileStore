import { useEffect, useRef, useState } from 'react'
import { errorText } from '../api'
import { cancelPreview, getPreviewProgress, previewLocation, type PreviewRequest } from '../api/locationPreview'
import { useApp } from '../app'
import { reserveHit, type LocationInfo } from '../model/location'
import type { PreviewState } from '../model/locationPreview'

/** 会影响预览结果的存储位置状态。待启用的不参与放置，不算；正在确认的多半马上回到在线。 */
const worldOf = (locations: LocationInfo[]) =>
  JSON.stringify(
    locations
      .filter((l) => l.desired !== 'pending')
      .map((l) => [l.id, l.desired, l.observed === 'confirming' ? 'online' : l.observed, reserveHit(l), Object.entries(l.tags).sort()])
      .sort(),
  )

/** 只用来认出自己的这次预览。不用 randomUUID：不是 https 也不是本机地址时没有它。 */
const newId = () => Array.from(crypto.getRandomValues(new Uint32Array(3)), (n) => n.toString(36)).join('-')

const STARTING: PreviewState = { at: 'computing', queued: false, done: 0, total: 0 }

/**
 * 算一次改动的预览。request 变了就停下原来的重新算（delay：先等这么多毫秒，边打字边改时不每个字都算）；
 * 是 null 时不算，state 也是 null。对话框关掉（组件卸载）时取消。
 * 算好之后别的存储位置离线、改了设置：标成 stale，由用户决定要不要重新算。
 */
export function useLocationPreview(request: PreviewRequest | null, delay = 0): { state: PreviewState | null; again: () => void; stop: () => void } {
  const { locations } = useApp()
  const world = worldOf(locations)
  const [turn, setTurn] = useState(0)
  const key = request && JSON.stringify(request)
  const run = `${turn} ${key}`
  const [result, setResult] = useState<{ run: string; world: string; state: PreviewState }>()
  const worldRef = useRef(world)
  useEffect(() => {
    worldRef.current = world
  })
  const stopRef = useRef(() => {})

  useEffect(() => {
    if (key == null) return
    const id = newId()
    const abort = new AbortController()
    let sent = false
    let over = false
    let poll: ReturnType<typeof setInterval> | undefined
    let before = worldRef.current
    const show = (state: PreviewState) => setResult({ run, world: before, state })
    const end = () => {
      over = true
      clearTimeout(start)
      clearInterval(poll)
    }
    const cancel = () => {
      if (over) return
      end()
      if (!sent) return
      abort.abort()
      // 中间有代理时连接不一定跟着断开，所以也明说。
      cancelPreview(id).catch(() => {})
    }
    const start = setTimeout(() => {
      sent = true
      before = worldRef.current
      previewLocation(JSON.parse(key) as PreviewRequest, id, abort.signal).then(
        (preview) => {
          if (over) return
          end()
          show({ at: 'ready', preview })
        },
        (e: unknown) => {
          if (over) return
          end()
          show({ at: 'failed', error: errorText(e) })
        },
      )
      poll = setInterval(() => {
        getPreviewProgress(id).then(
          (p) => {
            if (p && !over) show({ at: 'computing', ...p })
          },
          () => {},
        )
      }, 500)
    }, delay)
    stopRef.current = () => {
      if (over) return
      cancel()
      show({ at: 'stopped' })
    }
    return cancel
  }, [key, run, delay])

  const mine = result?.run === run ? result : undefined
  const state = key == null ? null : (mine?.state ?? STARTING)
  return {
    state: state?.at === 'ready' && mine?.world !== world ? { ...state, stale: true } : state,
    again: () => setTurn((t) => t + 1),
    stop: () => stopRef.current(),
  }
}
