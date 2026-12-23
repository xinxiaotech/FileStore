import { useCallback, useEffect, useRef, useState } from 'react'
import { failText, NoAnswer } from '../api'
import { useApp } from '../app'

/**
 * 对话框里的提交：做着的时候不能再点；没有做成时原因留在对话框里，填的东西还在，可以改了再试。
 * 对话框已经关掉（或换成别的）时，没有做成的改在页面顶部报告。关掉和换对话框时都要调 reset。
 * 没有收到回应的不知道做成了没有：照实说，重读页面上的数据；onUnknown 重读这一页自己的。
 */
export function useSubmit(onUnknown?: () => void) {
  const { notify, reload } = useApp()
  const [state, setState] = useState<{ busy: boolean; error?: string }>({ busy: false })
  // 每次 reset 加一：晚到的结果只管自己那个对话框。
  const turn = useRef(0)
  const sending = useRef(false)
  const reset = useCallback(() => {
    turn.current++
    sending.current = false
    setState({ busy: false })
  }, [])
  // 离开了这一页的，和关掉对话框一样。
  useEffect(() => () => {
    turn.current++
  }, [])
  /** failed：没有做成时写在原因前面的话。ok 的 shown：对话框还开着，由它关掉。onError 返回 true 表示它自己说明了。 */
  const submit = <T,>(request: Promise<T>, failed: string, ok: (result: T, shown: boolean) => void, onError?: (e: unknown) => boolean) => {
    const mine = turn.current
    sending.current = true
    setState({ busy: true })
    request.then(
      (r) => {
        const shown = mine === turn.current
        if (shown) {
          sending.current = false
          setState({ busy: false })
        }
        ok(r, shown)
      },
      (e: unknown) => {
        const text = failText(failed, e)
        if (e instanceof NoAnswer) {
          reload()
          onUnknown?.()
        }
        if (mine !== turn.current) return notify('bad', text)
        sending.current = false
        setState({ busy: false, error: onError?.(e) ? undefined : text })
      },
    )
  }
  return { ...state, sending, submit, reset }
}
