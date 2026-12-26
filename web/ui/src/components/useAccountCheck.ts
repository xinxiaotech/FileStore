import { useEffect, useState } from 'react'
import { ApiError, errorText } from '../api'
import { getAccount } from '../api/account'
import type { AccountCheck } from '../model/account'

/** 停下来不打字这么久（毫秒）之后才去查。 */
const PAUSE = 300

/** 查正在填的用户是谁；空着不查。 */
export function useAccountCheck(typed: string): AccountCheck {
  const owner = typed.trim()
  const [found, setFound] = useState<{ owner: string; is: AccountCheck }>()
  useEffect(() => {
    if (!owner) return
    let current = true
    const t = setTimeout(() => {
      getAccount(owner).then(
        (a) => current && setFound({ owner, is: a }),
        // 连不上时不说填错了：保存时会再报。
        (e: unknown) => current && setFound({ owner, is: e instanceof ApiError ? { error: errorText(e) } : undefined }),
      )
    }, PAUSE)
    return () => {
      current = false
      clearTimeout(t)
    }
  }, [owner])
  return found?.owner === owner ? found.is : undefined
}
