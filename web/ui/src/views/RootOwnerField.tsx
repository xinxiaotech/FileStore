import { type AccountCheck, accountText } from '../model/account'
import { Field, Note } from './parts'

/** 填根目录的 uid:gid：下面显示填的是谁，是 root 时提醒。 */
export function RootOwnerField({ value, check, onChange, windows }: {
  value: string
  check: AccountCheck
  onChange?: (v: string) => void
  /** 服务运行在 Windows 上：没有 uid，不填是 0:0。 */
  windows?: boolean
}) {
  const wrong = check && 'error' in check ? check.error : null
  const who = check && !('error' in check) ? check : undefined
  return (
    <>
      <Field
        label="根目录的 uid:gid"
        value={value}
        mono
        onChange={onChange}
        error={wrong}
        placeholder={windows ? '0:0' : undefined}
        hint={
          <>
            {who && <>现在填的是 <b>{accountText(who)}</b>。</>}
            从网页、WebDAV、命令行新建的文件也用它。{windows ? 'Windows 上没有 uid，不填就记成 0:0；以后要在 Linux 或 macOS 上用同一个文件系统时才有区别。' : '可以写数字，也可以写用户名或“用户名:组名”。'}
          </>
        }
      />
      {who?.uid === 0 && !windows && <Note kind="warn">这是 root：普通用户经挂载的目录改不了根目录，也改不了从网页、WebDAV、命令行新建的文件。</Note>}
    </>
  )
}
