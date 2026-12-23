import { useCallback, useEffect, useRef, useState } from 'react'
import { ApiError, errorText, onConnection } from './api'

export interface Loaded<T> {
  /** 最近一次读到的数据；还没读到过是 undefined。 */
  data: T | undefined
  /** 最近一次读取失败的原因；成功后清掉。 */
  error: string | undefined
  /** 重读一次；返回的 Promise 在这次读完（不论成败）之后完成。 */
  reload: () => Promise<void>
}

/**
 * 读数据：挂载时读一次，deps 变了重读，给了 every 就每隔这么多毫秒重读。
 * deps 变了之后，读到新数据之前 data 是 undefined（不拿上一个目录的内容充数）；
 * 上一次还没读完就跳过这一次：读得比间隔慢时（副本很多），不越积越多；一直没有回应的，过了时限算失败（见 api.ts 的 get），接着读。
 * 没有回应的，等别的请求又有回应了就重读，不留着断开之前的内容。
 * 同一个 deps 下重读失败时 data 保留上一次的，error 给出原因。
 */
export function useLoad<T>(load: () => Promise<T>, deps: unknown[] = [], every?: number): Loaded<T> {
  const key = JSON.stringify(deps)
  const [state, setState] = useState<{ key: string; data?: T; error?: string }>({ key })
  const loadRef = useRef(load)
  const keyRef = useRef(key)
  // 换了 deps 之后，旧请求晚到的结果不要盖掉新的。
  const turn = useRef(0)
  const unanswered = useRef(false)
  useEffect(() => {
    loadRef.current = load
  })
  const reload = useCallback(() => {
    const mine = turn.current
    const k = keyRef.current
    return loadRef.current().then(
      (data) => {
        if (mine !== turn.current) return
        unanswered.current = false
        setState({ key: k, data })
      },
      (e: unknown) => {
        if (mine !== turn.current) return
        unanswered.current = !(e instanceof ApiError)
        setState((s) => (s.key === k ? { ...s, error: errorText(e) } : { key: k, error: errorText(e) }))
      },
    )
  }, [])
  useEffect(() => {
    turn.current++
    keyRef.current = key
    let reading = false
    const read = () => {
      reading = true
      void reload().then(() => {
        reading = false
      })
    }
    read()
    const off = onConnection((ok) => {
      if (ok && unanswered.current && !reading) read()
    })
    const t = every ? setInterval(() => !reading && read(), every) : undefined
    return () => {
      off()
      clearInterval(t)
    }
  }, [reload, every, key])
  const fresh = state.key === key
  return { data: fresh ? state.data : undefined, error: fresh ? state.error : undefined, reload }
}

/** 当前时间（毫秒），每隔一会儿更新一次；视图不读时钟，由页面传进去。 */
export function useNow(every = 30_000): number {
  const [now, setNow] = useState(() => Date.now())
  useEffect(() => {
    const t = setInterval(() => setNow(Date.now()), every)
    return () => clearInterval(t)
  }, [every])
  return now
}
