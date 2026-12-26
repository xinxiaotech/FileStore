import { useState } from 'react'
import { daemon } from '../../fixtures/shell'
import { NOW } from '../../fixtures/locations'
import { serviceAtBoot, serviceAtLogin, serviceUnsupported, settingsData, settingsRemote, settingsUnnamed, snapshotCancelled, snapshotInfo, snapshotNewerThere, snapshotNoLocation, snapshotOffFailed } from '../../fixtures/settings'
import { SettingsView } from '../../views/SettingsView'
import type { SettingsData } from '../../model/settings'
import { Framed } from '../Framed'
import type { StoryGroup } from '../groups'

function SettingsStory({ data, saveError, registerError }: { data: SettingsData; saveError?: string; registerError?: string }) {
  const [last, setLast] = useState('')
  const [defaults, setDefaults] = useState(data.defaults)
  const l = (s: string) => () => setLast(s)
  return (
    <Framed active="settings" daemon={{ ...daemon, web: data.access.listen }} last={last}>
      <SettingsView data={data} now={NOW} onRename={l('改名')} onRootOwner={l('修改根目录的 uid:gid')} onBackup={l('立即备份')} onVerify={l('检查元数据库')} onRestore={l('从备份恢复')} onSetAuth={l('设置登录')} onStop={l('停止服务')} onRegister={l('登录后自动启动')} registerError={registerError} onOpenAccess={l('到访问方式页')} onSnapshotNow={l('现在做一份快照')} onSnapshotSettings={l('修改快照的设置')} defaults={defaults} onDefaults={setDefaults} saveError={saveError} onSave={l('保存')} />
    </Framed>
  )
}

export default {
  id: 'settings',
  title: '设置',
  order: 180,
  stories: [
    { id: 'set-normal', title: '本机，未设置登录', desc: '', el: <SettingsStory data={settingsData} /> },
    { id: 'set-save-failed', title: '整个文件系统的设置没有保存', desc: '原因写在“保存”上面，改过的都还在。', el: <SettingsStory data={settingsData} saveError="没有保存：保留空间不能超过总空间" /> },
    { id: 'set-remote', title: '已设置登录、监听在其他地址；上一次快照没放成', desc: '元数据库快照一份也没放成时标红并写出各存储位置的原因，最近一次成功的时间照写。', el: <SettingsStory data={settingsRemote} /> },
    { id: 'set-service-login', title: '自动启动：登录后', desc: '写出登记在哪里、日志在哪里；开机就启动只给出命令，说明它影响别的用户服务。', el: <SettingsStory data={{ ...settingsData, service: serviceAtLogin }} /> },
    { id: 'set-service-boot', title: '自动启动：开机时，监听地址和现在的不一样', desc: '', el: <SettingsStory data={{ ...settingsData, service: serviceAtBoot, access: { ...settingsData.access, listen: '127.0.0.1:9000' } }} /> },
    { id: 'set-service-unsupported', title: '自动启动：在容器里', desc: '说明由运行它的办法负责，没有按钮。', el: <SettingsStory data={{ ...settingsData, service: serviceUnsupported }} /> },
    { id: 'set-service-other', title: '自动启动：登记的是另一个文件系统', desc: '“停止服务”那里说这个不会自己再启动。', el: <SettingsStory data={{ ...settingsData, service: { ...serviceAtLogin, otherDb: '/home/user/other.db' } }} /> },
    { id: 'set-service-missing', title: '自动启动：登记的程序不在了', desc: '', el: <SettingsStory data={{ ...settingsData, service: { ...serviceAtLogin, missingProgram: '/home/user/Downloads/filestore' } }} /> },
    { id: 'set-service-failed', title: '自动启动：没有登记成', desc: '原因写在按钮上面，可以再试。', el: <SettingsStory data={settingsData} registerError="没有登记：写 /home/user/.config/systemd/user/filestore.service 失败：设备上没有空间" /> },
    { id: 'set-service-unknown', title: '自动启动：登记的文件不是 FileStore 写的', desc: '不动它，说明是哪个文件。', el: <SettingsStory data={{ ...settingsData, service: { state: 'unknown', reason: '/home/user/.config/systemd/user/filestore.service 不是 filestore service install 写的，或者改过了，没有动它；不要了的话，先停掉它、移走这个文件' } }} /> },
    { id: 'set-snapshot-running', title: '元数据库快照正在做', desc: '按钮不能再点。', el: <SettingsStory data={{ ...settingsData, snapshot: { ...snapshotInfo, running: true } }} /> },
    { id: 'set-snapshot-off-failed', title: '不定期做快照，上一次手动做的没放成', desc: '各处都不说“定期”“过一会儿会再试”。', el: <SettingsStory data={{ ...settingsData, snapshot: snapshotOffFailed }} /> },
    { id: 'set-snapshot-cancelled', title: '元数据库快照放下第一份之前取消了', desc: '说已取消，不说没有放成。', el: <SettingsStory data={{ ...settingsData, snapshot: snapshotCancelled }} /> },
    { id: 'set-snapshot-unchanged', title: '元数据库快照：没有变化', desc: '各处已经有同样的，或者网络上的今天放过了：不算没有放成。', el: <SettingsStory data={{ ...settingsData, snapshot: { ...snapshotInfo, last: { ...snapshotInfo.last!, written: [], skipped: [], failed: [], unchanged: ['ssd-1'], recent: ['网盘'] } } }} /> },
    { id: 'set-snapshot-no-location', title: '元数据库快照：还没有存储位置', desc: '下一次写“添加之后才做”，按钮不能点，不标红。', el: <SettingsStory data={{ ...settingsData, snapshot: snapshotNoLocation }} /> },
    { id: 'set-snapshot-newer', title: '存储位置上有恢复之前取的快照', desc: '序号比刚放的大，不清理，提醒用户自己处理。', el: <SettingsStory data={{ ...settingsData, snapshot: snapshotNewerThere }} /> },
    { id: 'set-snapshot-unread', title: '读不到元数据库快照的情况', desc: '', el: <SettingsStory data={{ ...settingsData, snapshot: { error: '连不上服务' } }} /> },
    { id: 'set-defaults-unread', title: '读不到整个文件系统的设置', desc: '卡片上说明读不到和原因，不标“未实现”。', el: <SettingsStory data={{ ...settingsData, defaults: undefined, defaultsError: '连不上服务' }} /> },
    { id: 'set-unnamed', title: '没有起名字、从未备份、没做过快照', desc: '名称处写“（没有起名字）”；根目录的 uid、gid 在这台机器上没有对应的用户，只写数字。快照设成了不定期做。', el: <SettingsStory data={settingsUnnamed} /> },
  ],
} satisfies StoryGroup
