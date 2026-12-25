import { useState } from 'react'
import { NoAnswer } from '../../api'
import {
  encryptionBehind, encryptionFailed, encryptionHeld, encryptionLeakEnding, encryptionLeakNewer, encryptionLeakStuck, encryptionLeaked, encryptionMissing, encryptionNever, encryptionNotBackedUp, encryptionOldBackups, encryptionOldContent, encryptionOldContentCancelled, encryptionOldContentStuck, encryptionOn, encryptionPaused, encryptionPending, encryptionPlainLeft, encryptionProblem,
  encryptionQueued, encryptionReady, encryptionRewriting, encryptionStartedOver, encryptionTurningOff, encryptionWaiting, exampleKey, lostElsewhere,
} from '../../fixtures/encryption'
import type { EncryptionInfo } from '../../model/encryption'
import { BackupMasterKeyDialog, ChangeMasterKeyDialog, EncryptionView, ImportMasterKeyDialog, StartOverDialog, SwitchEncryptionDialog } from '../../views/EncryptionView'
import { Framed } from '../Framed'
import type { StoryGroup } from '../groups'
import { noop } from '../shared'

function EncryptionStory({ data }: { data: EncryptionInfo }) {
  const [last, setLast] = useState('')
  return (
    <Framed active="encryption" last={last}>
      <EncryptionView
        data={data}
        onBackup={() => setLast('备份主密钥')}
        onImport={() => setLast('导入主密钥')}
        onChange={(leaked) => setLast(leaked ? '主密钥可能泄露了' : '换主密钥')}
        onStartOver={() => setLast('用新的主密钥重新开始')}
        onSwitch={(l) => setLast(`${l.encrypted ? '停用' : '启用'} ${l.name}`)}
        onOpenLocation={(id) => setLast(`详情 ${id}`)}
        onOpenTasks={() => setLast('到任务页')}
        onMerge={(l) => setLast(`现在就合并 ${l.name}`)}
      />
    </Framed>
  )
}
const page = (data: EncryptionInfo) => <EncryptionStory data={data} />
const change = { onCancel: noop, onNext: noop }
const backup = { onSaveFile: noop, onCancel: noop, onConfirm: noop }
const sw = { onCancel: noop, onConfirm: noop }

export default {
  id: 'encryption',
  title: '加密',
  order: 175,
  stories: [
    { id: 'enc-never', title: '还没有用过加密', desc: '先备份主密钥；说清挡得住什么、挡不住什么。', el: page(encryptionNever) },
    { id: 'enc-ready', title: '主密钥备份好了，还没有启用', desc: '接着选要加密的存储位置。', el: page(encryptionReady) },
    { id: 'enc-on', title: '平常的样子', desc: '没有要做的事时不显示进度的卡片。', el: page(encryptionOn) },
    { id: 'enc-rewriting', title: '正在换过来', desc: '以前写的在后台一份份换，可以到任务页暂停或限速。', el: page(encryptionRewriting) },
    { id: 'enc-paused', title: '暂停了', desc: '', el: page(encryptionPaused) },
    { id: 'enc-queued', title: '排着', desc: '等别的任务做完。', el: page(encryptionQueued) },
    { id: 'enc-waiting', title: '放不下，等着', desc: '写明上一次停在哪里、为什么。', el: page(encryptionWaiting) },
    { id: 'enc-failed', title: '上一次没有做成', desc: '写明原因，之后会再试。', el: page(encryptionFailed) },
    { id: 'enc-held', title: '元数据库刚恢复', desc: '检查做完之前不重写。', el: page(encryptionHeld) },
    { id: 'enc-turning-off', title: '停用之后还没有换完', desc: '以前加密的在后台换成不加密的。', el: page(encryptionTurningOff) },
    { id: 'enc-old-content', title: '删掉的旧内容还没有合并掉', desc: '合成大文件的盘：副本都换过来了，删掉的没有加密的旧内容还在大文件里，合并之后才没有。', el: page(encryptionOldContent) },
    { id: 'enc-old-content-cancelled', title: '删掉的旧内容：合并取消了', desc: '说明过多久自己再做，可以现在就合并。', el: page(encryptionOldContentCancelled) },
    { id: 'enc-old-content-stuck', title: '有旧内容去不掉', desc: '有一个大文件读不出来，不能合并：一直说着，不说已经全部加密。', el: page(encryptionOldContentStuck) },
    { id: 'enc-pending', title: '新的主密钥准备了一半', desc: '还没有换上，可以接着做。', el: page(encryptionPending) },
    { id: 'enc-behind', title: '换了主密钥，有的离线', desc: '列出还要用旧主密钥打开的存储位置和手动备份，说清是上面的什么。', el: page(encryptionBehind) },
    { id: 'enc-old-backups', title: '换了主密钥，以前做过加密备份', desc: '备份要旧的那把才打得开；别的都不用它了。', el: page(encryptionOldBackups) },
    { id: 'enc-leaked', title: '主密钥可能泄露，正在换掉一切', desc: '还差哪些存储位置、哪些旧快照。', el: page(encryptionLeaked) },
    { id: 'enc-leak-newer', title: '主密钥可能泄露，有的旧快照要用户删', desc: '恢复元数据库之前留下的、序号更大的快照不自动删。', el: page(encryptionLeakNewer) },
    { id: 'enc-plain-left', title: '还有没加密的', desc: '没加密的旧快照、以前隔离的副本；还没有查过的，上面有打不开的密钥文件的。', el: page(encryptionPlainLeft) },
    { id: 'enc-leak-ending', title: '主密钥可能泄露，快做完了', desc: '数据和快照都换了，等旧文件过了宽限期删掉。', el: page(encryptionLeakEnding) },
    { id: 'enc-leak-stuck', title: '主密钥可能泄露，被隔离的副本挡着', desc: '不会自己做完：说清是哪些、到哪里删。', el: page(encryptionLeakStuck) },
    { id: 'enc-missing', title: '这台机器上没有主密钥', desc: '说清数据没有坏，导入就能用；备份也找不回来了，可以重新开始。', el: page(encryptionMissing) },
    { id: 'enc-started-over', title: '主密钥丢了，换了新的重新开始', desc: '以前加密的读不出来，一直列着，没有删。', el: page(encryptionStartedOver) },
    { id: 'enc-not-backed-up', title: '在用的主密钥没有备份过', desc: '恢复元数据库时一路打开的那一把，用户手里没有它的备份。', el: page(encryptionNotBackedUp) },
    { id: 'enc-problem', title: '存主密钥的文件读不出来', desc: '不当成还没有用过加密。', el: page(encryptionProblem) },
    { id: 'dlg-key-backup', title: '备份主密钥', desc: '抄下或者存成文件；存好了要输回两组。', bare: true, el: <BackupMasterKeyDialog {...backup} keyData={exampleKey} ask={[3, 11]} /> },
    { id: 'dlg-key-backup-loading', title: '备份主密钥：正在取出', desc: '', bare: true, el: <BackupMasterKeyDialog {...backup} ask={[3, 11]} /> },
    { id: 'dlg-key-backup-failed', title: '备份主密钥：取不出来', desc: '例如没有设置登录、又不是从本机打开的网页。', bare: true, el: <BackupMasterKeyDialog {...backup} ask={[3, 11]} error="没有准备好主密钥：没有设置登录时，只有本机能看和改主密钥" /> },
    { id: 'dlg-key-backup-insecure', title: '备份主密钥：从别的机器、没有用 HTTPS', desc: '取出来之前先说明主密钥会不加密地经过网络。', bare: true, el: <BackupMasterKeyDialog {...backup} ask={[3, 11]} onShowAnyway={noop} /> },
    { id: 'dlg-key-backup-again', title: '再备份一次', desc: '以前确认过，不再问。', bare: true, el: <BackupMasterKeyDialog {...backup} keyData={exampleKey} ask={null} /> },
    { id: 'dlg-key-import-unknown', title: '导入主密钥：没有收到回应', desc: '不说没有导入；可以再点一次。', bare: true, el: <ImportMasterKeyDialog wanted={['7c41e09a']} error={new NoAnswer().message} onCancel={noop} onImport={noop} /> },
    { id: 'dlg-key-import', title: '导入主密钥', desc: '说清要的是哪一把；输错时说得出是哪一组。', bare: true, el: <ImportMasterKeyDialog wanted={['7c41e09a']} error="没有导入：第 5 组输错了：看一下备份再输一遍" onCancel={noop} onImport={noop} /> },
    { id: 'dlg-key-change', title: '换主密钥', desc: '数据不用重写；有离线的先说明。', bare: true, el: <ChangeMasterKeyDialog {...change} leaked={false} offline={['移动盘']} /> },
    { id: 'dlg-key-leaked', title: '主密钥可能泄露了', desc: '一次做完全部；说清要多久、救不回什么。', bare: true, el: <ChangeMasterKeyDialog {...change} leaked offline={[]} /> },
    { id: 'dlg-key-start-over', title: '用新的主密钥重新开始', desc: '先劝再找一找备份，说清哪些读不出来、都不删。', bare: true, el: <StartOverDialog {...change} lost={encryptionMissing.lost} /> },
    { id: 'dlg-key-start-over-elsewhere', title: '重新开始：别处都有好的', desc: '会照着重写。', bare: true, el: <StartOverDialog {...change} lost={lostElsewhere} /> },
    { id: 'dlg-encrypt-on', title: '启用加密', desc: '说清已有的怎么办、删掉的旧内容可能找得回来。', bare: true, el: <SwitchEncryptionDialog {...sw} name="移动盘" on objectCount={11_532} /> },
    { id: 'dlg-encrypt-first', title: '第一次启用加密，网盘', desc: '先备份主密钥；网盘上占流量。', bare: true, el: <SwitchEncryptionDialog {...sw} name="网盘" on network needsBackup objectCount={11_532} /> },
    { id: 'dlg-encrypt-failed', title: '启用加密失败', desc: '', bare: true, el: <SwitchEncryptionDialog {...sw} name="移动盘" on objectCount={0} error="没有启用：存储位置 移动盘 现在不在线：要先上线，把打开它要用的密钥存到它上面" /> },
    { id: 'dlg-encrypt-off', title: '停用加密', desc: '', bare: true, el: <SwitchEncryptionDialog {...sw} name="移动盘" on={false} objectCount={640} /> },
    { id: 'dlg-encrypt-off-last', title: '停用最后一个加密的', desc: '元数据库快照之后也不加密，先说清。', bare: true, el: <SwitchEncryptionDialog {...sw} name="移动盘" on={false} last objectCount={640} /> },
  ],
} satisfies StoryGroup
