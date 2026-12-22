import { useRef, useState, type ReactNode } from 'react'
import { errorText } from '../api'
import { deleteRules, rulesOfDir, setRules, type RuleInfo } from '../api/rules'
import { useApp } from '../app'
import { Overlay } from '../components/Overlay'
import type { NewFileRules } from '../model/policy'
import type { Tag } from '../model/tag'
import { navigate } from '../route'
import { NewFileRulesDialog } from '../views/FileTagDialogs'

/** “对已有文件应用”确认页的地址。 */
export const openApply = (dir: string) => navigate('policy', ['apply', ...dir.split('/').filter(Boolean)])

/**
 * 编辑一个目录的新文件规则（文件页和放置策略页共用）。edit(目录)：先读出它现在的规则再打开对话框；
 * 已经读到时可以直接给出。保存整组替换；把各条都删掉再保存就是删除这个目录的规则（打过的标签保留）。
 */
export function useRuleEditor(onSaved: () => void): { edit: (dir: string, known?: RuleInfo) => void; dialogs: ReactNode } {
  const { notify } = useApp()
  const [open, setOpen] = useState<{ dir: string; info?: RuleInfo; error?: string }>()
  const busy = useRef(false)
  const close = () => setOpen(undefined)

  const edit = (dir: string, known?: RuleInfo) => {
    if (known) return setOpen({ dir, info: known })
    rulesOfDir(dir).then(
      (r) => setOpen({ dir, info: r.own }),
      (e: unknown) => notify('bad', `读取 ${dir} 的新文件规则失败：${errorText(e)}`),
    )
  }

  const save = (rows: { extensions: string; fileTags: Tag[] }[], thenApply: boolean) => {
    if (!open || busy.current) return
    const dir = open.dir
    // 没填键的标签行不算。
    const lines = rows.map((r) => ({ extensions: r.extensions.trim(), fileTags: r.fileTags.filter((t) => t.key.trim()) }))
    let request: Promise<string>
    if (lines.length === 0) {
      if (!open.info) return close()
      request = deleteRules(open.info.rules.id).then((n) => `已删除 ${dir} 的新文件规则。` + (n > 0 ? `${n.toLocaleString()} 个文件带着它打的标签，标签保留，来源显示为“规则已删除”。` : ''))
    } else {
      request = setRules(dir, lines).then(
        (r) =>
          `已保存 ${dir} 的新文件规则，之后在这里新建的文件按它打标签。` +
          (r.fileCount > 0 && !thenApply ? `${r.fileCount.toLocaleString()} 个已有的文件带着这里的规则以前打的标签，没有改动；要按新规则重算，用“对已有文件应用”。` : ''),
      )
    }
    busy.current = true
    request
      .then(
        (done) => {
          close()
          notify('ok', done)
          onSaved()
          if (thenApply && lines.length > 0) openApply(dir)
        },
        // 规则写得不对时留在对话框里说明，改了再存。
        (e: unknown) => setOpen((cur) => cur && { ...cur, error: `保存失败：${errorText(e)}` }),
      )
      .finally(() => {
        busy.current = false
      })
  }

  let dialog: ReactNode = null
  if (open) {
    const rules: NewFileRules = open.info?.rules ?? { id: '', dir: open.dir, rules: [{ extensions: '', fileTags: [], fileCount: 0 }] }
    dialog = <NewFileRulesDialog key={open.dir} rules={{ ...rules, dir: open.dir }} taggedFiles={open.info?.fileCount ?? 0} error={open.error} onCancel={close} onSave={save} />
  }
  return { edit, dialogs: dialog && <Overlay onClose={close}>{dialog}</Overlay> }
}
