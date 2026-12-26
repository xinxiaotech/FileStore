import { useState } from 'react'
import { type Account, accountIds } from '../model/account'
import { RootOwnerDialog } from '../views/SettingsView'
import { useAccountCheck } from './useAccountCheck'

/** 修改根目录 uid:gid 的对话框，边填边查是谁。 */
export function RootOwner({ onSave, ...rest }: { now: Account; windows: boolean; busy?: boolean; error?: string; onCancel: () => void; onSave: (owner: string) => void }) {
  const [value, setValue] = useState(accountIds(rest.now))
  return <RootOwnerDialog {...rest} value={value} check={useAccountCheck(value)} onChange={setValue} onSave={() => onSave(value.trim())} />
}
