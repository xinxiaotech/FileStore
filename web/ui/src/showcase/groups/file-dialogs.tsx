import { useState } from 'react'
import { NoAnswer } from '../../api'
import { newFileRules } from '../../fixtures/policy'
import { deleteDir, deleteEmptyDir, deleteFile, dirTree, downloadOffline, uploadConflicts } from '../../fixtures/fileOps'
import { DeleteDialog, DownloadFailedDialog, MkdirDialog, MoveDialog, RenameDialog, UploadConflictDialog } from '../../views/FileDialogs'
import { EditFileTagsDialog, NewFileRulesDialog } from '../../views/FileTagDialogs'
import { detailOk, photos2024 } from '../../fixtures/files'
import type { StoryGroup } from '../groups'
import { noop } from '../shared'

/** 移动对话框：在示意的目录树里逐层选。 */
function MoveStory({ from, kind, start, conflict, busy }: { from: string; kind: 'file' | 'dir'; start: string[]; conflict?: boolean; busy?: boolean }) {
  const [path, setPath] = useState(start)
  const [last, setLast] = useState('')
  return (
    <div>
      <MoveDialog
        from={from}
        kind={kind}
        picker={{ path, dirs: dirTree[path.join('/')] ?? [] }}
        conflict={conflict}
        busy={busy}
        onOpen={(d) => setPath([...path, d])}
        onUp={() => setPath(path.slice(0, -1))}
        onCancel={() => setLast('取消')}
        onMove={() => setLast(`移到 /${path.join('/')}`)}
      />
      <p className="muted">触发：{last || '（点一个按钮试试）'}</p>
    </div>
  )
}

export default {
  id: 'file-dialogs',
  title: '文件 · 对话框',
  order: 40,
  stories: [
    { id: 'dlg-file-tags', title: '编辑文件标签', desc: '规则打的标签旁边有“规则”，其余的不标；删掉规则打的标签试试，会提示规则不会自己再打上。', bare: true, el: <EditFileTagsDialog name={detailOk.name} fileTags={detailOk.fileTags} onCancel={noop} onSave={noop} /> },
    { id: 'dlg-file-tags-bad', title: '编辑文件标签：写得不对', desc: '边填边在那一行下面说明哪里不对，规则和服务端的一样；改好之前“保存”不能点。', bare: true, el: <EditFileTagsDialog name={detailOk.name} fileTags={[{ key: '类型', value: '照片' }, { key: 'a=b', value: '1' }, { key: '', value: '没有键' }, { key: '类型', value: '视频,短片' }].map((t) => ({ ...detailOk.fileTags![0], ...t, byRule: false }))} onCancel={noop} onSave={noop} /> },
    { id: 'dlg-file-tags-failed', title: '编辑文件标签：没有保存', desc: '原因写在按钮上面，填的都还在，可以再试。别的对话框也一样。', bare: true, el: <EditFileTagsDialog name={detailOk.name} fileTags={detailOk.fileTags} error="没有保存：没有权限" onCancel={noop} onSave={noop} /> },
    { id: 'dlg-newfile-rules', title: '目录的新文件规则', desc: '按扩展名自动加标签。保存不改动已有的文件；要按新规则重算，用“保存并对已有文件应用…”，进入确认页查看和挑选。', bare: true, el: <NewFileRulesDialog rules={newFileRules[0]} taggedFiles={6510} onCancel={noop} onSave={noop} /> },
    { id: 'dlg-upload-conflict', title: '上传时同名文件已存在', desc: '逐个勾选要覆盖的，其余跳过；默认一个都不勾。覆盖找不回原来的内容。', bare: true, el: <UploadConflictDialog dir="/照片/2024" conflicts={uploadConflicts} onSkipAll={noop} onOverwrite={noop} /> },
    { id: 'dlg-delete-file', title: '删除文件', desc: '没有回收站，说清楚找不回来。', bare: true, el: <DeleteDialog t={deleteFile} onCancel={noop} onConfirm={noop} /> },
    { id: 'dlg-delete-busy', title: '删除文件：正在删', desc: '请求发出去了，不能再点。', bare: true, el: <DeleteDialog t={deleteFile} busy onCancel={noop} onConfirm={noop} /> },
    { id: 'dlg-delete-unknown', title: '删除文件：没有收到回应', desc: '可能已经删了，也可能没有：不说“没有删除”，说不知道、先看现在的情况；同时重读列表。', bare: true, el: <DeleteDialog t={deleteFile} error={new NoAnswer().message} onCancel={noop} onConfirm={noop} /> },
    { id: 'dlg-delete-dir', title: '删除非空目录', desc: '列出里面有多少；要输入目录名才能删。里面有数据在离线存储位置上的，说明数据等它上线后才清理。', bare: true, el: <DeleteDialog t={deleteDir} onCancel={noop} onConfirm={noop} /> },
    { id: 'dlg-delete-empty', title: '删除空目录', desc: '空目录不用输入目录名。', bare: true, el: <DeleteDialog t={deleteEmptyDir} onCancel={noop} onConfirm={noop} /> },
    { id: 'dlg-newfile-rules-new', title: '目录的新文件规则：还没有设，保存没成', desc: '目录还没有自己的规则时先给一条空的；把各条都删掉再保存就是去掉这个目录的规则。保存没成时在对话框里说明原因，改了再存。', bare: true, el: <NewFileRulesDialog rules={{ id: '', dir: '/下载', rules: [{ extensions: 'a.b', fileTags: [], fileCount: 0 }] }} taggedFiles={0} error="保存失败：扩展名里不能有点、斜杠、等号、冒号和控制字符：a.b（只比较文件名最后一个点之后的部分）" onCancel={noop} onSave={noop} /> },
    { id: 'dlg-mkdir', title: '新建目录', desc: '名字为空、含 /、和已有的重名时不能新建，提示原因。上级目录有新文件规则时说明新目录里也按它打标签。', bare: true, el: <MkdirDialog parent="/录播/2025" siblings={['2025-01 直播 01.flv']} rulesFrom="/录播" onCancel={noop} onCreate={noop} /> },
    { id: 'dlg-mkdir-failed', title: '新建目录：没有新建', desc: '', bare: true, el: <MkdirDialog parent="/录播/2025" siblings={[]} error="没有新建：没有权限" onCancel={noop} onCreate={noop} /> },
    { id: 'dlg-rename-file', title: '改名文件', desc: '没改、为空或和同目录里的重名时不能保存。说明改名不搬数据、不改标签。', bare: true, el: <RenameDialog name="IMG_2041.CR3" kind="file" siblings={photos2024.map((e) => e.name)} onCancel={noop} onSave={noop} /> },
    { id: 'dlg-move', title: '移动', desc: '逐层选目标目录（可以点“打开”和“上一级”试试）。还在原来的目录时不能移；说明移动不搬数据、不改标签，目标目录的新文件规则不管移进来的。', bare: true, el: <MoveStory from="/照片/2024/IMG_2041.CR3" kind="file" start={['照片', '2024']} /> },
    { id: 'dlg-move-busy', title: '移动：正在移动', desc: '请求发出去了：不能再点，也不能换目录。', bare: true, el: <MoveStory from="/照片/2024/IMG_2041.CR3" kind="file" start={['照片']} busy /> },
    { id: 'dlg-move-conflict', title: '移动：目标目录里有同名的', desc: '不覆盖，提示先改名。', bare: true, el: <MoveStory from="/照片/2024/IMG_2041.CR3" kind="file" start={['照片', '2023']} conflict /> },
    { id: 'dlg-download-failed', title: '下载不了', desc: '下载前先检查读不读得到；读不到时说明原因、给出去存储位置的入口，而不是让浏览器存下一个错误页。', bare: true, el: <DownloadFailedDialog x={downloadOffline} onClose={noop} onGoLocations={noop} /> },
  ],
} satisfies StoryGroup
