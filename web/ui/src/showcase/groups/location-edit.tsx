import { cloud, healthy, seagate, ssd, wd8t } from '../../fixtures/locations'
import { computing, failed, previewNothing, ready, tagsMove, tagsShort } from '../../fixtures/locationPreview'
import { CheckEveryDialog, EditLocationTagsDialog, RenameLocationDialog, ReserveDialog } from '../../views/LocationDialogs'
import type { StoryGroup } from '../groups'
import { noop } from '../shared'

export default {
  id: 'location-edit',
  title: '存储位置 · 名称、标签与设置',
  order: 90,
  stories: [
    { id: 'dlg-rename', title: '存储位置改名', desc: '没改或为空时不能保存。', bare: true, el: <RenameLocationDialog l={wd8t} onCancel={noop} onSave={noop} /> },
    { id: 'dlg-rename-failed', title: '存储位置改名：失败', desc: '保存失败时对话框不关，原因写在里面，填的东西还在；添加存储位置和编辑标签也一样。', bare: true, el: <RenameLocationDialog l={wd8t} error={`已有名为“${seagate.name}”的存储位置，换一个名字。`} onCancel={noop} onSave={noop} /> },
    { id: 'dlg-rename-taken', title: '存储位置改名：名称已经有了', desc: '边填边在那一栏下面说明。', bare: true, el: <RenameLocationDialog l={wd8t} taken={[wd8t.name]} onCancel={noop} onSave={noop} /> },
    { id: 'dlg-edit-tags', title: '编辑存储位置标签', desc: '逐行写键和值。停下打字后预览，会搬数据时先说清楚，保存即开始搬。', bare: true, el: <EditLocationTagsDialog l={healthy[2]} preview={ready(tagsMove)} onAgain={noop} onStop={noop} onCancel={noop} onSave={noop} /> },
    { id: 'dlg-edit-tags-unchanged', title: '编辑存储位置标签：还没有改', desc: '没有可保存的。', bare: true, el: <EditLocationTagsDialog l={healthy[2]} preview={null} unchanged onAgain={noop} onStop={noop} onCancel={noop} onSave={noop} /> },
    { id: 'dlg-edit-tags-nothing', title: '编辑存储位置标签：不用搬数据', desc: '一句话说完。', bare: true, el: <EditLocationTagsDialog l={healthy[2]} preview={ready(previewNothing)} onAgain={noop} onStop={noop} onCancel={noop} onSave={noop} /> },
    { id: 'dlg-edit-tags-short', title: '编辑存储位置标签：改后副本不够', desc: '没有要复制的，但有的文件副本会变少、补不上。', bare: true, el: <EditLocationTagsDialog l={healthy[2]} preview={ready(tagsShort)} onAgain={noop} onStop={noop} onCancel={noop} onSave={noop} /> },
    { id: 'dlg-edit-tags-computing', title: '编辑存储位置标签：正在算', desc: '算出来或者不等了之后才能保存。', bare: true, el: <EditLocationTagsDialog l={healthy[2]} preview={computing} onAgain={noop} onStop={noop} onCancel={noop} onSave={noop} /> },
    { id: 'dlg-edit-tags-failed', title: '编辑存储位置标签：没算出来', desc: '说明原因，可以重新算，也可以直接保存。', bare: true, el: <EditLocationTagsDialog l={healthy[2]} preview={failed} onAgain={noop} onStop={noop} onCancel={noop} onSave={noop} /> },
    { id: 'dlg-check-every', title: '设置定期检查', desc: '网盘自己设了每 90 天：说明一轮读多少、网盘上是流量和时间。', bare: true, el: <CheckEveryDialog l={cloud} global={null} builtin={30 * 24 * 3600_000} onCancel={noop} onSave={noop} /> },
    { id: 'dlg-check-every-off', title: '设置定期检查：不定期检查', desc: '选了不定期检查：说明冷数据坏了不会被发现。', bare: true, el: <CheckEveryDialog l={{ ...ssd, checkEvery: 'off', checkEveryFrom: 'location', checkEverySetting: 'off' }} global={7 * 24 * 3600_000} onCancel={noop} onSave={noop} /> },
    { id: 'dlg-check-every-follow-off', title: '设置定期检查：和整个文件系统一样，而它不定期检查', desc: '整个文件系统设的是不定期检查：不说开销，说明后果。', bare: true, el: <CheckEveryDialog l={{ ...ssd, checkEvery: 'off', checkEveryFrom: 'global', checkEverySetting: null, checkDue: null }} global="off" builtin={30 * 24 * 3600_000} onCancel={noop} onSave={noop} /> },
    { id: 'dlg-check-every-unread', title: '设置定期检查：读不到整个文件系统的设置、保存失败', desc: '不知道整个文件系统设的是什么时照实说；保存失败时原因留在对话框里。', bare: true, el: <CheckEveryDialog l={ssd} global={null} globalError="连不上服务" error="周期至少 1 天（两轮定期检查之间本来就至少隔一天）" onCancel={noop} onSave={noop} /> },
    { id: 'dlg-reserve', title: '设置保留空间', desc: '', bare: true, el: <ReserveDialog l={ssd} global={{ size: { value: 20, unit: 'GiB' }, percent: null }} onCancel={noop} onSave={noop} /> },
    { id: 'dlg-reserve-unread', title: '设置保留空间：读不到整个文件系统的设置', desc: '不知道整个文件系统设的是什么时照实说，不说成没有设置。', bare: true, el: <ReserveDialog l={ssd} global={null} globalError="连不上服务" onCancel={noop} onSave={noop} /> },
    { id: 'dlg-reserve-builtin-failed', title: '设置保留空间：整个文件系统没设置、保存失败', desc: '整个文件系统的设置没有时写出内置默认；保存失败时原因留在对话框里。', bare: true, el: <ReserveDialog l={ssd} global={null} builtin={{ size: { value: 1, unit: 'GiB' }, percent: null }} error="设置保留空间失败：比例要在 0 到 100 之间" onCancel={noop} onSave={noop} /> },
  ],
} satisfies StoryGroup
