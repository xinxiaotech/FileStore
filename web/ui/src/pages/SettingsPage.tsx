import { useState } from 'react'
import { useApp } from '../app'
import { notImplemented } from '../components/notImplemented'
import { Overlay } from '../components/Overlay'
import { size } from '../format'
import type { SettingsData } from '../model/settings'
import { SettingsView, WebdavHelpDialog } from '../views/SettingsView'

export function SettingsPage() {
  const { status: s, now } = useApp()
  const [webdavHelp, setWebdavHelp] = useState(false)
  const davAddress = `${location.origin}/dav/`

  // 数据库自检、备份记录、全局默认、多机访问的节点后端都还没有，不给，视图标“未实现”。
  const data: SettingsData = {
    fs: {
      name: s.name,
      owner: s.ownerUid == null ? null : `${s.ownerUid}:${s.ownerGid ?? s.ownerUid}`,
      uid: null,
      tileSize: s.tileSize == null ? '—' : size(s.tileSize),
      version: s.schemaVersion,
      createdAt: s.createdAt,
    },
    metadata: { path: s.dbPath, size: s.dbBytes },
    access: { listen: s.listen, auth: s.auth, webdav: s.webdav ? davAddress : null },
  }

  const onMachine = '在运行服务的机器上用命令行 '
  return (
    <>
      <SettingsView
        data={data}
        now={now}
        onBackup={() => notImplemented('在网页上备份元数据库', { alternative: `${onMachine}filestore metadata backup <目标文件>；服务运行时也可以备份。` })}
        onVerify={() => notImplemented('在网页上检查元数据库', { alternative: `${onMachine}filestore metadata verify。` })}
        onRestore={() => notImplemented('在网页上从备份恢复', { reason: '恢复是把备份校验后写成一个新的元数据库文件，服务要改用它启动。', alternative: `${onMachine}filestore --db <新的元数据库路径> metadata restore <备份文件>（新路径上不能已有文件），再用它启动服务。` })}
        onSetAuth={() => notImplemented(s.auth ? '在网页上修改登录' : '在网页上设置登录', { reason: '登录由启动服务时的环境变量决定，不保存在元数据库里。', alternative: '设置环境变量 FILESTORE_AUTH=用户名:密码 后重新启动服务。' })}
        onStop={() => notImplemented('在网页上停止常驻进程', { alternative: '在运行服务的终端里按 Ctrl-C（或给进程发 SIGINT）：它会先卸载全部挂载，再退出。' })}
        onWebdavHelp={() => setWebdavHelp(true)}
        onDefaults={() => {}}
        onSave={() => notImplemented('保存全局默认')}
      />
      {webdavHelp && (
        <Overlay onClose={() => setWebdavHelp(false)}>
          <WebdavHelpDialog address={davAddress} enabled={s.webdav} auth={s.auth} onClose={() => setWebdavHelp(false)} />
        </Overlay>
      )}
    </>
  )
}
