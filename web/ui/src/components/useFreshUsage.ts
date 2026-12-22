import { useEffect, useState } from 'react'
import { errorText } from '../api'
import { getFreshUsage, getUsage, type LocationUsage } from '../api/locations'
import type { Uncounted } from '../model/location'

/** 这么快就数完的，不先显示“正在统计”，免得闪一下。 */
const FLASH = 300

/**
 * 做决定前要看的份数和大小：先等现数的，数完之后每隔两秒重读（副本很多时接着用这一次的，过一会儿再数）。
 * uncounted：还没有数完，或者没有数出来；刚开始的一小会儿两个都没有。name 要一直是同一个存储位置。
 */
export function useFreshUsage(name: string): { usage?: LocationUsage; uncounted?: Uncounted; again: () => void } {
  const [turn, setTurn] = useState(0)
  const [state, setState] = useState<{ usage?: LocationUsage; uncounted?: Uncounted }>({})
  useEffect(() => {
    const abort = new AbortController()
    let poll: ReturnType<typeof setInterval> | undefined
    const show = (s: typeof state) => !abort.signal.aborted && setState(s)
    const slow = setTimeout(() => show({ uncounted: { at: 'counting' } }), FLASH)
    getFreshUsage(name, abort.signal)
      .then(
        (usage) => {
          show({ usage })
          if (abort.signal.aborted) return
          let reading = false
          poll = setInterval(() => {
            if (reading) return
            reading = true
            // 重读失败时留着这一次的，它带着是什么时候数的。
            getUsage(name).then((usage) => show({ usage }), () => {}).finally(() => { reading = false })
          }, 2000)
        },
        (e: unknown) => show({ uncounted: { at: 'failed', error: errorText(e) } }),
      )
      .finally(() => clearTimeout(slow))
    return () => {
      abort.abort()
      clearTimeout(slow)
      clearInterval(poll)
    }
  }, [name, turn])
  return { ...state, again: () => setTurn((t) => t + 1) }
}
