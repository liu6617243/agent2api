import * as React from 'react'
import { createRoot } from 'react-dom/client'
import { Button, Input, SegmentedControl, Switch } from '@ui'
import { mountOnPage } from '../island-lazy'
import { t } from '../i18n'
import * as m from './memory-api'
import { Empty, Panel, StateBadge, fullTime, timeText } from './memory-shared'
import { notifyEnter, useLoad } from './webdav-sync-shared'

/**
 * WebDAV 同步（一级页面）：WebDAV 状态 + 同步动作 + 冲突去向 + 同步设备 + 同步日志。
 *
 * ── 为什么从记忆中枢的页签提升成独立菜单项 ──────────────────
 * 它原来是记忆中枢的第八个页签。问题是：这一页做的事**不是记忆的一种视图**，
 * 而是一条独立的跨设备链路 —— 连哪台服务器、账号密码、自动同步节奏、
 * 设备清单、同步日志。把它压在记忆页签栏里，代价是三重的：
 *
 *   · 发现成本：侧边栏里看不到同步入口，用户以为本产品不支持多设备。
 *     真机反馈就是「换台电脑要怎么把记忆带过去」找不到入口。
 *   · 语义污染：记忆中枢其余七个页签都是「看 / 改本机这份数据」，这一页却是
 *     「和另一台机器对账」。混在一条页签栏里，用户分不清哪些操作会改远端。
 *   · 页签栏膨胀：记忆页原本已有九项，再加「配置 / 导入 / 自动化」这类长尾，
 *     一条平铺页签栏塞到十几个，横向扫读的成本已经超过它的便利。
 *
 * 提升成一级页面之后，它和「记忆中枢」「技能仓库」并列在侧边栏的「资源库」
 * 组里 —— 三者都是「本机攒下来的资料」的不同面向：记忆管 Agent 该记住什么、
 * 技能管 Agent 能用什么、WebDAV 同步管这份资料怎么跟着人走。
 *
 * ── 名字为什么是「WebDAV 同步」──────────────────────────────
 * 这一页只实现 WebDAV 一条通道（S3 尚未接入），名字直接把协议和动作说清楚：
 * 什么时候、往哪台服务器、怎么对账。传的对象是**记忆库**（general / projects /
 * profile 目录），配置面在「设置 → 数据」里，两处各写各的包、互不覆盖。
 *
 * ── 数据层为什么还留在 `memory-api` ─────────────────────────
 * 这一页调的全是 `/api/memory/sync/*`：同步的**对象**是记忆目录，后端实现
 * 也在 `core/memory/sync.rs`。页面搬了家，接口没有搬 —— 所以 `import * as m
 * from './memory-api'` 保持不变。给 WebDAV 同步单开一份 api 文件只会把同一批类型
 * 声明抄两遍，然后两份慢慢漂开。
 *
 * ── 为什么同步是「整包 tar.gz + manifest」而不是逐文件同步 ────
 * 逐文件同步要为每个文件算增量、处理远端不支持 MOVE/COPY 的服务器、还要在
 * 弱网下反复往返。记忆目录总共几 MB、几百个文件，整包上传一次更快也更省心；
 * `manifest.json` 里带每个文件的 hash，接收端据此做三方合并（base / local /
 * remote）—— 这跟 git 的思路一样：包是传输单位，hash 是合并依据。
 *
 * ── 为什么冲突要人裁决而不是自动「保留最新」───────────────
 * 「最新」在两端各自成立：这台机器上刚改的，和另一台上刚改的，mtime 都新。
 * 自动挑一个必然有一边的工作丢失，而记忆是「只有用户自己能重建」的数据。
 * 所以冲突进队列，等人选。这也意味着**冲突会阻塞**：不裁决，那一条就一直是
 * 两边的旧版本 —— 这比静默丢数据好。
 *
 * ── 为什么不显示 WebDAV 密码 ────────────────────────────
 * 这个响应会出现在浏览器里、会被贴进 issue。密码是 `Kind::Secret`，后端落盘
 * 加密、`flat()` 只回空串，所以这里永远拿不到原文；输入框只按 `hasPassword`
 * 画一串掩码点，空串的语义是「沿用已保存的那份」（`config::apply_one`）。
 *
 * ── 为什么这里没有「进度条」──────────────────────────────
 * 一次同步是同步阻塞跑完的，后端不落中间态，没有真实的百分比可显示。假装有
 * 进度条，要么是匀速动画（跟实际无关），要么卡在 90%（更糟）。所以只在按钮上
 * 写「同步中…」，跑完把 summary 说成一句人能读的话。
 *
 * ── 为什么凭据也能在这一页改 ──────────────────────────────
 * 原来「凭据」只有一个「修改凭据」的跳转，指向配置页的「同步」分组。真用过
 * 一次就知道那句话是废话：填地址 / 账号 / 密码、测连接、看远端有没有包，
 * 这三件事是**同一个动作的上下一步**，中间夹一次页签跳转（还把用户刚改的
 * 草稿留在配置页）纯属自找麻烦。所以这一页直接给一组输入框，保存走
 * `POST /api/memory/sync/setup`（只接受 `sync.*` 键，不碰配置页草稿）。
 *
 * ── 为什么现在有四个模块，而不是只有记忆 ─────────────────────
 * 早先这一页只给记忆一个模块：打包、三方合并、冲突裁决都是围着记忆目录转的，
 * 技能仓库 / 用量统计 / 号池管家只有目录名、没有同步实现 —— 摆一排点了没反应
 * 的「立即同步」比没有按钮更糟，所以那三格连显示都撤了。
 *
 * 现在四条通道都真跑起来了，各自的数据形态不同，所以分成两套引擎：
 *   · 技能仓库（目录树）→ 复用记忆那套「整包 tar.gz + manifest + 三方合并」，
 *     因为它同样是「一堆文件，两台机器各改一份」；
 *   · 用量统计 / 号池管家（SQLite 表 + kv 键）→ 走快照切片，整表替换。表没有
 *     「逐行合并」的语义（同一账号在两台机器上各有一次余额查询，合并出一条没有
 *     意义），所以按「内容哈希变了就整体覆盖」处理；
 *   · 记忆中枢 → 仍然由 `memory/sync.rs` 自己跑，这一页只给它目录名与入口。
 *
 * 四个模块共用**同一台服务器、同一套凭据** —— 让用户在两个页面各填一遍账号，
 * 必然出现「记忆能同步、技能报 401」这种无从解释的状态。
 *
 * ── 冲突队列与同步流水也是四模块共用的（2026-11-29）──────────────
 * 早先「冲突裁决」「同步日志」两张卡读的 `sync_conflict` / `sync_log` 只有记忆
 * 会写，所以它们事实上是记忆专属：技能仓库同步出了冲突，页面依旧显示「0 条待
 * 裁决」，冲突只在一次性的 `result.conflicts` 数字里闪一下；流水里也看不到用量
 * 统计 / 号池管家做过什么。
 *
 * 现在两张表都带 `module` 维度，四条通道都往里写，页面按模块打标签、按模块筛
 * 流水。裁决按模块分派：记忆走记忆的基线 + 回收站语义，技能仓库走目录树基线，
 * 表类通道只有整表快照、不产生逐文件冲突。
 *
 * ── 但裁决按钮不在这一页了（2026-12-10）────────────────────────
 * 上面那段写的是「两张表都带 module，页面按模块打标签」—— 现在只留下半句：
 * 流水还在这里按模块筛，**冲突裁决搬回各自模块的页面**（技能 → 技能仓库「去重」，
 * 记忆 → 记忆中枢「待确认」）。理由不是「看起来更顺」，是裁决需要上下文：
 *
 *   · 一条技能冲突的 `path` 是「渠道/技能名/SKILL.md」，判「留哪边」得知道那个
 *     技能是什么、本机装在哪、上游有没有动过 —— 这些全在技能仓库页；
 *   · 一条记忆冲突要对着「某天的日志」两份正文逐段比，那在记忆页里。
 *
 * 这一页留着只有路径、哈希和三个按钮的那张卡，用户实际上是在对着一串十六进制
 * 做决定。所以改成一个**信息卡**：报「有几条、分属哪个模块」，两个按钮跳过去 ——
 * 信号不丢（进来就知道有没有待办），动作回它该在的地方。
 */

/**
 * 字节数 → 「5.3MB」。
 *
 * 数字与单位之间不留空格：这一串会出现在「同步完成：上传 5.3MB · 冲突 0 条」
 * 这种一句话里，空格会把一个数值读成两个词。
 */
function sizeText(bytes: number | null | undefined): string {
  if (!bytes || bytes < 0) return '—'
  if (bytes < 1024) return `${bytes}B`
  if (bytes < 1024 * 1024) return `${(bytes / 1024).toFixed(1)}KB`
  if (bytes < 1024 * 1024 * 1024) return `${(bytes / 1024 / 1024).toFixed(1)}MB`
  return `${(bytes / 1024 / 1024 / 1024).toFixed(2)}GB`
}

/**
 * 「11-16 19:18」。
 *
 * 为什么不用 toLocaleString：它给出「2026/11/16 19:18:00」——年份和秒在这里
 * 都是噪声。同步是近几天的事，月日时分足够定位；完整时刻放 title 里悬停看。
 */
function clockText(timestamp: number | null | undefined): string {
  if (!timestamp) return '—'
  const at = new Date(timestamp)
  const pad = (value: number) => String(value).padStart(2, '0')
  return `${pad(at.getMonth() + 1)}-${pad(at.getDate())} ${pad(at.getHours())}:${pad(at.getMinutes())}`
}

/**
 * 右上角那个徽标：说的是「上一次跑成什么样」。
 *
 * 为什么不是「功能开没开」：开关状态由 switch 与 auto 两个配置决定，用户改完
 * 立刻生效，不需要一个「运行中」的假象。真正想知道的是「上次同步成功了没有」，
 * 所以这里按 lastRun / lastSyncAt 出四种结果。
 */
function runBadge(configured: boolean, running: boolean, lastRun: m.Outcome | null, lastSyncAt: number): {
  state: 'ok' | 'warn' | 'bad' | 'idle'
  label: string
} {
  if (!configured) return { state: 'warn', label: t('未配置') }
  if (running) return { state: 'warn', label: t('同步中') }
  const status = lastRun?.status ?? (lastSyncAt ? 'done' : '')
  if (!status) return { state: 'idle', label: t('从未同步') }
  if (status === 'done') return { state: 'ok', label: t('完成') }
  if (status === 'skipped') return { state: 'warn', label: t('已跳过') }
  return { state: 'bad', label: t('失败') }
}

/**
 * 「多久以前」：设备列表与快速同步里用。
 *
 * 与 `timeText` 的分工：那个给的是「11-16 19:18」这种绝对时刻 —— 适合「上次同步
 * 发生在哪一天」；这里是「58 分钟前」，适合「那台机器还活不活」。两者都在
 * `title` 里带上对方的形态，悬停就能互换。
 *
 * ── 分档为什么是「刚刚 / 分钟 / 小时 / 绝对时刻」（2026-11-29）──
 * 照 AgentHub 的 `ue()`：**超过 1 天就不再说「N 天前」，直接给完整时刻**。
 * 原先这里一直说到 30 天才回退，于是「17 天前」这种读起来毫无信息量的说法
 * 会占满一屏 —— 用户看到「上次同步 17 天前」并不能判断那是哪一天，反而要多算
 * 一次。给绝对时刻（`2026/10/13 20:44:05`）他扫一眼就知道是不是换过机器。
 * 一天的边界也符合直觉：今天的说「几小时前」，更早的直接报日期。
 */
function agoText(timestamp: number | null | undefined): string {
  if (!timestamp) return t('从未同步')
  const delta = Date.now() - timestamp
  if (delta < 0) return t('刚刚')
  const minutes = Math.floor(delta / 60000)
  if (minutes < 1) return t('刚刚')
  if (minutes < 60) return t('{n} 分钟前', { n: minutes })
  const hours = Math.floor(minutes / 60)
  if (hours < 24) return t('{n} 小时前', { n: hours })
  return absoluteText(timestamp)
}

/**
 * 「2026/10/13 20:44:05」—— `agoText` 超过一天时用的完整时刻。
 *
 * 为什么不用现成的 `clockText`（「11-16 19:18」）：那一串是给**今年最近几天**看的，
 * 省掉年份是为了短。跨天之后「是哪一年」重新变成有用信息（换机、重装、隔月才开
 * 一次的场景都会遇到），所以这里带上年份与秒，与 AgentHub 的 `toLocaleString`
 * 同形。
 */
function absoluteText(timestamp: number): string {
  const at = new Date(timestamp)
  const pad = (value: number) => String(value).padStart(2, '0')
  return `${at.getFullYear()}/${pad(at.getMonth() + 1)}/${pad(at.getDate())} ${pad(at.getHours())}:${pad(at.getMinutes())}:${pad(at.getSeconds())}`
}

/**
 * 「自动同步」的节奏文案。
 *
 * 后端默认 1440 分钟（24 小时）；直接按分钟写出来会变成「每 1440 分钟自动同步」，
 * 用户得自己除 60。整小时就换成小时，除不尽才退回分钟（5 分钟 / 90 分钟都能表达）。
 */
function intervalText(minutes: number): string {
  if (minutes >= 60 && minutes % 60 === 0) return t('每 {h} 小时自动同步', { h: minutes / 60 })
  return t('每 {n} 分钟自动同步', { n: minutes })
}

/**
 * 模块 id → 中文名。
 *
 * 冲突队列与同步流水都带 `module`，而这两个字在界面上不能直接显示成 `skills` /
 * `usage`：这一页的读者是「配同步的人」，不是看日志字段的开发者。四个名字与
 * 「快速同步」四行、`sync_roots::MODULES` 的 `label` 保持一致，同一份数据在
 * 两个位置必须叫同一个名字，否则用户会以为是两套东西。
 *
 * 未知 id 原样返回：老库里只可能是 `memory`，未来加模块时宁可显示一个英文 id，
 * 也不要显示「未知模块」这种把数据藏起来的兜底。
 */
const MODULE_LABEL: Record<string, string> = {
  usage: '用量统计',
  skills: '技能仓库',
  pool: '号池管家',
  memory: '记忆中枢',
}

/**
 * 四模块的固定顺序：与「快速同步」四行一致（用量 → 技能 → 号池 → 记忆）。
 *
 * 凡是「按模块列一串」的地方都用它排序，不按条数或字母：顺序在两次刷新之间
 * 跳动，读的人会以为某一行换了意思。
 */
const MODULE_ORDER = ['usage', 'skills', 'pool', 'memory']

function moduleLabel(id: string | null | undefined): string {
  if (!id) return t(MODULE_LABEL.memory)
  return t(MODULE_LABEL[id] ?? id)
}

/**
 * 按钮右侧的待裁决条数徽标。0 条时**什么都不渲染**（不是渲染一个 0）。
 *
 * ── 为什么徽标要跟着按钮一起变，而不是只改按钮底色 ──────────────
 * 只把底色从灰改成主色，用户还得读一遍「去技能仓库裁决技能冲突」才知道那边有几条；
 * 而「有几条」正是决定他先点哪一颗的唯一信息。徽标放在文案右侧、与文字同色
 * （继承按钮前景色，深浅底都读得清），扫一眼就能比出哪边更急。
 *
 * 0 条不显示 0：`0` 会被读成「有一条待办编号 0」之外的歧义，而且白占宽度。
 *
 * ── 为什么用 `<span>` 而不是再套一个 `Badge` 组件 ──────────────
 * 徽标要继承按钮的 `currentColor`（主色实心底上是近白字，描边底上是正文色），
 * ui-kit 的 Badge 自带配色，套进来会在实心按钮里出现一块对不上的色块。
 */
function PendingCount({ n }: { n: number }) {
  if (n <= 0) return null
  return (
    <span className='mm-sync-pending-count' aria-hidden='true'>
      {n}
    </span>
  )
}

/**
 * 一个模块「上次同步」的一句话结论。
 *
 * 三种数据形态的 `result` 字段完全不同（目录树给 `pulled/pushed/conflicts`、
 * 表给 `pulled/uploaded/rows`），所以这里按模块分派，而不是写一个「通用」的
 * 拼装函数 —— 那个函数只会把三套字段的并集都写一遍，然后每套都缺一半。
 *
 * ── 四行统一收尾：体积 + 时间（2026-11-29）────────────────────
 * 原来只有技能仓库与记忆中枢带体积，时间则一律塞在括号里；用量与号池两行
 * 连体积都没有，看起来像「这两个模块不产生数据」。实际四条通道都报了 `bytes`
 * （目录树见 `run_tree`，表类见 `run_tables`），只是表类在「内容无变化」时
 * 给 0 —— 那不是「传了 0 字节」，而是**没传**，所以 0 不写体积。
 *
 * 收尾统一交给 `tail()`：`[模块自己的读数] · [体积]（[时间]）`。四行同一个位置
 * 放同一种信息，扫一遍就能横向比「哪个模块最后一次跑得更早、传得更多」——
 * 这正是把这些数字放在各自行上（而不是卡片头上）的意义：卡片头那一句读的是
 * **记忆中枢**的 `lastSyncAt` 与 `bytes`，摆在「四个模块共用」的标题旁会被读成
 * 四者合计，而四行是各自独立同步的，不存在这样一个合计。
 *
 * 返回空串 = 还没同步过（调用方不渲染那一段，避免出现「· 」这种孤零零的分隔符）。
 */
function moduleSummary(row: m.SyncModuleRow): string {
  const result = row.state?.result as Record<string, unknown> | undefined
  if (!result) return ''
  const when = row.state?.lastAt
  const ago = typeof when === 'number' ? agoText(when) : ''
  /**
   * 收尾：体积进正文、时间进括号。
   *
   * 体积只在**真传了东西**时写（>0）：表类通道「内容无变化」时 `bytes` 是 0，
   * 写成「0 B」会被读成「传了一个空包」。时间无条件带（只要拿到了 `lastAt`）——
   * 这一行存在的意义就是回答「上次跑在什么时候」。
   */
  const tail = (parts: string[], bytes: number | null): string => {
    if (bytes !== null && bytes > 0) parts.push(sizeText(bytes))
    const body = parts.join(' · ')
    return ago ? `${body}（${ago}）` : body
  }
  if (row.id === 'skills') {
    // 后端给的字段是 `pulled` / `deleted` / `conflicts` / `files` / `bytes`。
    // 没有「上传了几个」—— 上行永远是整棵树重打一个包（见后端 `run_tree`），
    // 所以这里报「共 N 个文件」比编一个「上传 N 个」更接近事实。
    const pulled = Number(result.pulled ?? 0)
    const deleted = Number(result.deleted ?? 0)
    const conflicts = Number(result.conflicts ?? 0)
    const files = Number(result.files ?? 0)
    const bytes = typeof result.bytes === 'number' ? result.bytes : null
    const parts = [t('共 {n} 个文件', { n: files })]
    if (pulled > 0) parts.push(t('下行 {n} 个', { n: pulled }))
    if (deleted > 0) parts.push(t('删除 {n} 个', { n: deleted }))
    if (conflicts > 0) parts.push(t('冲突 {n} 条', { n: conflicts }))
    return tail(parts, bytes)
  }
  if (row.id === 'memory') {
    // 记忆的 summary 来自 `memory/sync.rs`，字段是 `pulled` / `pushed` /
    // `deleted` / `conflicts` / `merged` / `skipped` / `files` / `packed` /
    // `bytes` —— 与技能仓库那一套**同形但不完全相同**（多了 `pushed` / `merged`
    // / `skipped`，少了「共 N 个文件」里的那个语义）。
    //
    // 不能落到下面表类分支：那里读 `uploaded` 与 `rows`，记忆两者都没有，于是
    // 会渲染成「0 行 · 内容无变化」—— 一句彻头彻尾的假话，而且看起来像成功。
    const pulled = Number(result.pulled ?? 0)
    const pushed = Number(result.pushed ?? 0)
    const conflicts = Number(result.conflicts ?? 0)
    const bytes = typeof result.bytes === 'number' ? result.bytes : null
    const parts: string[] = []
    if (pulled > 0) parts.push(t('下行 {n} 条', { n: pulled }))
    if (pushed > 0) parts.push(t('上传 {n} 条', { n: pushed }))
    if (conflicts > 0) parts.push(t('冲突 {n} 条', { n: conflicts }))
    // 什么都没动时说清「跑过了、没变化」—— 否则那一行只剩一个时间，看不出
    // 是「同步成功但无变化」还是「压根没跑」。
    if (!parts.length) parts.push(t('无变化'))
    return tail(parts, bytes)
  }
  const pulled = Number(result.pulled ?? 0)
  const uploaded = result.uploaded === true
  const rows = (result.rows ?? {}) as Record<string, unknown>
  const total = Object.values(rows).reduce<number>((sum, value) => sum + Number(value ?? 0), 0)
  const bytes = typeof result.bytes === 'number' ? result.bytes : null
  const parts = [t('{n} 行', { n: total }), uploaded ? t('已上传') : t('内容无变化')]
  if (pulled > 0) parts.unshift(t('下行 {n} 行', { n: pulled }))
  return tail(parts, bytes)
}

/**
 * 每一行那个 `i` 的悬停说明：说清「这个模块传的是什么」。
 *
 * 写具体表名而不是「相关数据」：用户排查「为什么另一台机器少了几个账号」时，
 * 需要知道号池带的是哪几张表 —— 这句话就是那件事的唯一出处。
 */
function moduleHint(id: string): string {
  if (id === 'skills') {
    return t('把技能仓库整个目录树打包上传；远端有别的设备的包时做三方合并，冲突留在本机不覆盖')
  }
  if (id === 'usage') {
    return t(
      '传用量统计的两张表：每账号的余额查询记录、按天聚合的请求量。按主键合并 —— 两台机器各记的日期都会保留，同一天取跑得多的那份'
    )
  }
  if (id === 'pool') {
    // 这里必须说清两件会让用户吃大亏的事，AgentHub 的原话也点了这两点：
    //   1. 凭据是**加密**搬运的，而密钥是各机自己的 —— 换机后可能解不开；
    //   2. 整表替换意味着「本机删掉的号，在另一台上也会消失」。
    // 第二件是破坏性的，只在悬停里说不够，所以下面还有一个常驻的副标题。
    return t('账号本体、限流事件与签到记录一起传；凭据按密文搬运，两台机器密钥不同时解不开')
  }
  return t('把 general / projects / profile 打包上传；远端有别人的包时做三方合并')
}

/**
 * 号池那一行的常驻副标题（不藏在悬停里）。
 *
 * 为什么它不跟别的行一样只写「根目录 /xxx」：号池同步是四个模块里**唯一会删数据**
 * 的通道 —— 整表替换，本机删掉一个号，下一次同步会把它在另一台机器上也删掉。
 * 这件事写进悬停等于没说（没人会为一个「立即同步」按钮去悬停），必须画在按钮
 * 旁边。AgentHub 在同一位置也是这么处理的。
 *
 * 其余三个模块没有这一行：它们只增不减，或者删的是自己那一份。
 */
function poolNote(): string {
  return t('本机删号会同步删他机')
}

/**
 * 新目录名 → 旧版单层目录名（`agent2api/agent2api-pool` → `agent2api-pool`）。
 *
 * 只用来在「已收进父目录」那句提示的悬停里告诉用户「原来那个目录叫什么」——
 * 2026-12-10 把四个模块收进 `agent2api/` 之后，老机器上显式存过旧默认值的那一格
 * 会自动跟着新默认走。如果旧目录里还有没同步过来的数据，用户需要知道改回哪一串
 * 才能先把旧数据同步一次。
 *
 * 判据与后端 `is_legacy_default` 同形：取最后一段。这样默认值将来再变（比如加
 * 到三层），这里不用跟着改。
 */
function legacyOf(root: string): string {
  const parts = root.split('/').filter(Boolean)
  return parts.length > 1 ? parts[parts.length - 1] : root
}

/**
 * 存储类型的可选档位。
 *
 * `s3` 存得下、跑不起来（打包与列目录还是 WebDAV 那套），所以它带 `disabled`：
 * 让用户看得见「这条路在这里没通」，而不是选完之后报一个看不懂的错。
 */
const PROVIDERS = [
  { value: 'webdav', label: t('WebDAV 网盘') },
  { value: 's3', label: t('S3 兼容对象存储'), disabled: true, title: t('本仓尚未接入 S3：打包、列目录、三方合并都还是 WebDAV 那一套') },
] as const

/**
 * 存储预设：只是「这台机器接的是谁家的网盘」的备忘。
 *
 * 为什么要有它而不是干脆去掉：同一份配置在多设备之间同步时，值会因为换机而
 * 变成另一家的地址，届时「上一次是哪家」这个信息只有用户自己记得。它不改变
 * 任何行为——地址、账号、目录都还是各自那一格里的值。
 *
 * 取值必须与后端 `sync.preset` 的 `options` 一致（`config.rs` 的
 * `["custom","jianguoyun","nextcloud","synology","fnos"]`）：后端是 Enum，
 * 传进去不认的值会被 `apply_one` 拒掉，界面上表现为「保存设置」报错。
 */
const PRESETS = [
  { value: 'custom', label: '自定义' },
  { value: 'jianguoyun', label: '坚果云' },
  { value: 'nextcloud', label: 'Nextcloud' },
  { value: 'synology', label: '群晖 DSM' },
  { value: 'fnos', label: '飞牛 fnOS' },
] as const

type SetupForm = {
  provider: string
  url: string
  username: string
  password: string
  deviceName: string
  preset: string
}

/**
 * 从状态拼出表单初值。
 *
 * 密码恒为空串：后端从不下发原文，空串的语义是「沿用已保存的那份」
 * （`config::apply_one` 的 Secret 分支）。所以「用户没动密码框」与「密码本来是
 * 空的」在提交时是同一个值，区别只体现在占位符上（`hasPassword`）。
 */
function formOf(data: m.SyncStatus): SetupForm {
  return {
    provider: data.provider ?? 'webdav',
    // 地址后端已经兜了默认值（坚果云），所以这里拿到的一定是「该显示的那串」：
    // 用户填过就是他填的，没填过就是默认值。地址框因此不是空的 —— 用户只需补账号密码。
    url: data.url ?? '',
    username: data.username ?? '',
    password: '',
    // 电脑名没填过就用系统电脑名预填：系统本来就知道这台机器叫什么，让用户手打
    // 一遍只会多出一个打错的机器名（多设备列表里就多出一台不存在的机器）。
    // 预填之后它就是一个**看得见、可改、保存即落盘**的值，而不是一个空框。
    deviceName: data.deviceName || data.hostName || '',
    preset: String(data.preset ?? 'custom'),
  }
}

/**
 * WebDAV 同步页根组件。
 *
 * 从 `memory-tab-sync.tsx` 搬过来时**组件体一行没改**（除了 import 的 `useLoad`
 * 换了来源）—— 它本来就是自成一页的布局（`mm-sync` 是个纵向 flex 容器，
 * 内部自己滚动），当初挂在记忆页签里也只是被套进一个 `TabBoundary` 而已。
 * 所以搬家不需要重写渲染，只需要换外面那层壳。
 */
function WebdavSync(): React.ReactElement {
  // ── 四个端点都要 `refreshOnEnter: true`（2026-11-29 补）──────────
  // 这条页面的进入信号是本文件自己派发的 `notifyEnter()`（见下面 `wb:page` /
  // `visibilitychange` 那一段），它只对**声明了 `refreshOnEnter` 的端点**生效。
  //
  // 早先这四个 `useLoad` 都没传这个开关，症状是：切走再切回来，页面上还是上次
  // 离开时的快照（地址、上次同步时间、待裁决条数全都不变），只有手点「刷新」
  // 才会更新。而 `webdav-sync-shared.tsx` 的模块头恰好写着「继续用旧信号的表现
  // 就是进来看到上次离开时的快照」—— 信号换对了，开关忘了传，等于没修。
  //
  // `preview` 不传：它由 `showPreview` 开关驱动，展开时才请求，没有「进页面
  // 就该刷新」的语义。
  const { data, loading, error, reload } = useLoad(() => m.loadSync(), [], { refreshOnEnter: true })
  const conflicts = useLoad(() => m.loadSyncConflicts(), [], { refreshOnEnter: true })
  /**
   * 同步日志的模块筛选（`''` = 全部）。
   *
   * 四模块共用一张流水表之后，不筛选就是一锅粥：一次「立即同步」按四行写四条，
   * 出问题时要看的是**某个模块**那几条。筛选放前端做不行 —— 后端有 `LIMIT 50`，
   * 全量拉回来再过滤，很可能「筛技能仓库一条都没有」，而它其实在第 51 条之后。
   * 所以 `module` 作为查询参数下发，`total` 也跟着按模块算。
   */
  const [logModule, setLogModule] = React.useState('')
  const log = useLoad(() => m.loadSyncLog(50, logModule || undefined), [logModule], {
    refreshOnEnter: true,
  })
  const modules = useLoad(() => m.loadSyncModules(), [], { refreshOnEnter: true })
  const [busy, setBusy] = React.useState('')
  const [actionError, setActionError] = React.useState('')
  // 测连接的结果。早先有两处按钮（凭据卡 / 状态卡），所以带了一个 `from` 用来
  // 决定结果画在哪张卡里；状态卡在 2026-11-29 并进「快速同步」后只剩凭据卡一处
  // 入口，来源这个概念随之消失 —— 留着它只会让人以为还有第二个按钮。
  const [test, setTest] = React.useState<{ ok: boolean; message: string } | null>(null)
  const [lastRun, setLastRun] = React.useState<m.Outcome | null>(null)
  const [showLog, setShowLog] = React.useState(false)
  const [showPreview, setShowPreview] = React.useState(false)
  /**
   * 同步间隔输入框的草稿（`null` = 没在编辑，直接显示已保存的值）。
   *
   * 为什么不 onChange 直接存：输入「60」时中间会先经过「6」，存下去立刻 reload，
   * `data.intervalMin` 变成 6、框里的值被回写成 6，用户再敲一下就得到「66」——
   * 一个他从没打算填的数。所以中间态只活在草稿里，失焦或回车才提交。
   */
  const [intervalDraft, setIntervalDraft] = React.useState<string | null>(null)
  const preview = useLoad(() => (showPreview ? m.loadSyncPreview() : Promise.resolve(null)), [showPreview])

  /**
   * 模块根目录的草稿：`id → 输入框里的值`。**有键 = 这一行正在编辑**。
   *
   * 编辑入口在「快速同步」那一行的目录名上（2026-11-29 从下面那张独立卡并过去），
   * 点一下目录名就把当前值铺进草稿、换成输入框；失焦 / 回车提交，Esc 撤回。
   *
   * 与「间隔」同一套口径 —— 中间态只活在草稿里，失焦 / 回车才提交。不 onChange
   * 直接存的理由更硬：目录名一改就会让两台设备指向**两个互不相干的包**，各自
   * 同步都报成功却永远看不到对方的数据。逐字符落盘意味着用户敲 `agent2api-`
   * 的那一瞬间就已经把远端指歪了（虽然下一次敲键就改回来，但中间可能正好赶上
   * 一次自动同步）。没有这个草稿，也做不到「改一半反悔」。
   */
  const [rootDrafts, setRootDrafts] = React.useState<Record<string, string>>({})
  /**
   * 一键同步的进度。`null` = 没在跑。
   *
   * `current` 是被同步**那个模块的 id**，不是 `完成/总数`：四模块各要几秒到
   * 几十秒，用户能看懂的进度是「现在轮到技能仓库了」，而不是「2/4」——
   * 后者在卡住的 40 秒里一直是 2/4，读起来像挂了。
   */
  const [runAllProgress, setRunAllProgress] = React.useState<{
    done: number
    total: number
    current: string
  } | null>(null)

  // ── 凭据与目录的草稿 ──
  //
  // 这一份草稿只属于同步页：保存走 `/sync/setup`，不经过配置页那套草稿层。
  // 初值来自 `data`，但在 `data` 因为别的原因重载（比如刚同步完）时**不覆盖**
  // 用户正在改的内容 —— 所以用 `drafted` 记「用户动过没有」，动过就不铺初值。
  const [form, setForm] = React.useState<SetupForm | null>(null)
  const drafted = React.useRef(false)
  const [confirmReset, setConfirmReset] = React.useState(false)

  // 凭据卡在本页最上面。状态卡那一行「修改凭据」不再跨页签跳转，而是把它滚到
  // 视野里并让地址框获得焦点 —— 用户点这个按钮的意图就是「我要改那个地址」，
  // 在这里直接满足，比跳去配置页再让他自己找回来快一步。
  const credentialCard = React.useRef<HTMLElement | null>(null)
  const gotoCredentials = () => {
    const node = credentialCard.current
    if (!node) return
    node.scrollIntoView({ behavior: 'smooth', block: 'start' })
    const input = node.querySelector<HTMLInputElement>('input')
    input?.focus({ preventScroll: true })
  }

  React.useEffect(() => {
    if (!data || drafted.current) return
    setForm(formOf(data))
  }, [data])

  const put = (patch: Partial<SetupForm>) => {
    drafted.current = true
    setForm(current => (current ? { ...current, ...patch } : current))
  }

  const act = async (key: string, task: () => Promise<unknown>) => {
    setBusy(key)
    setActionError('')
    try {
      await task()
      reload()
      conflicts.reload()
      log.reload()
      modules.reload()
    } catch (caught) {
      setActionError(caught instanceof Error ? caught.message : String(caught))
      // 失败也要重载模块状态：后端在失败分支写了 `lastError`（见
      // `sync_modules::record_failure`），不重载的话那一行仍然停在旧样子 ——
      // 用户看到顶部一条红字，但下面「上次失败：401」迟迟不出现，会以为
      // 报错和那一行没关系。
      modules.reload()
    } finally {
      setBusy('')
    }
  }

  if (loading) return <Panel loading error=''>{null}</Panel>
  if (error) return <Panel loading={false} error={error} onRetry={reload}>{null}</Panel>
  if (!data) return <Empty>{t('读不到同步状态。')}</Empty>

  const devices = data.devices?.devices ?? []
  // 「N 条待裁决」用后端的**总数**，不是列表行数：`conflict_list(200)` 截断到
  // 200 条，用行数报会在第 201 条起永久少报，而且没有任何提示。
  //
  // 2026-12-10 之后本页不再列出逐条冲突（裁决动作已搬到技能仓库 / 记忆中枢），
  // 所以连「按 status 过滤」都不需要了 —— 这里只要那个数字和分模块构成。
  // `count` 后端就已经只数 `status='pending'`，口径与原来一致。
  const pendingTotal = conflicts.data?.count ?? 0
  /**
   * 待裁决的模块构成：「共 3 条 · 技能仓库 2 · 记忆中枢 1」。
   *
   * 四模块共用队列之后，只报一个合计等于把「该去点哪个模块」这条信息藏了 ——
   * 用户看到「3 条」还得逐条看路径才知道是技能还是记忆。顺序按 `MODULE_ORDER`
   * 固定（用量 → 技能 → 号池 → 记忆，与「快速同步」四行同序），不按条数排序：
   * 同一个位置在两次刷新之间换模块，读的人会以为看错了行。
   */
  const pendingByModule = Object.entries(conflicts.data?.byModule ?? {})
    .filter(([, n]) => n > 0)
    .sort((a, b) => MODULE_ORDER.indexOf(a[0]) - MODULE_ORDER.indexOf(b[0]))
  /**
   * 两个入口各自的待裁决条数。
   *
   * ── 为什么要按键统计，而不是共用一个 pendingTotal ──────────────
   * 按钮的「突不突出」必须跟着**它自己那个模块**有没有活走。原先两颗按钮写死了
   * `default` + `ghost`：技能那颗恒为主色实心（哪怕 0 条待裁决也最扎眼），记忆
   * 那颗恒为 ghost（ghost 在 ui-kit 里是 `text-subtle` + 透明底 + 无描边 —— 就是
   * 一段会变色的文字，用户原话「毫无存在感，不像是一个按钮」）。
   * 用户要的是「有活才突出，没活也看得出是按钮」，那就得按模块分开判。
   */
  const pendingOf = (id: string) => conflicts.data?.byModule?.[id] ?? 0
  const skillPending = pendingOf('skills')
  const memoryPending = pendingOf('memory')
  const running = busy === 'run'
  const badge = runBadge(data.configured, running, lastRun, data.lastSyncAt)
  const current = form ?? formOf(data)
  // 「就绪」只判账号和密码：地址有默认值，恒有值。不满足时说清楚缺哪个，
  // 用户才知道该回到上面那张卡补什么。
  const ready = data.configured && data.hasPassword !== false
  const blocked = !data.configured ? t('还没填 WebDAV 账号') : t('还没填 WebDAV 密码')

  /**
   * 四个模块的行。加载失败时给空数组而不是抛出去：这四格是**附加**信息，
   * 读不到只该让这四行消失，不该把整页（凭据 / 冲突 / 日志）一起变成错误页。
   * 老版本后端没有 `/api/sync-modules` 时就是这个情形 —— 页面其余部分照常可用。
   *
   * ── 为什么记忆中枢那一行要兜底（2026-11-29）──────────────────
   * 改成统一循环之后，四行全靠 `/api/sync-modules` 下发。那条接口是 2026-11-28
   * 才有的：装回旧版服务端、或接口临时报错，整张「快速同步」卡就会**一行都不剩** ——
   * 而记忆同步本来一直是可用的（它走 `/api/memory/sync/run`）。那等于把一条本来
   * 能用的通道一起藏掉。
   *
   * 所以这里在「接口没给出行」时补一行记忆中枢：只有它能在没有新接口的情况下
   * 独立工作，目录名与上次同步从本页已有的 `data` 里取。其余三个模块没有这个
   * 待遇 —— 它们的目录名与状态只存在于新接口。
   *
   * ── 这里**不能**用 `useMemo`（2026-11-29 事故）──────────────
   * 本行在 `if (loading) return …` 那三个提前返回**之后**。把 `useMemo` 放在
   * 提前返回之后，首帧 `loading=true` 直接 return、跳过这个 hook；数据回来后的
   * 次帧才调用它 —— 两次渲染的 hook 数量不一致，React 抛
   * `Rendered more hooks than during the previous render`，整页变成白板。
   *
   * 这不是「记得别写 useMemo」的问题：只要把任何 hook 写在提前返回后面，同一个
   * 白板就会再来一次。要么把 hook 全部提到提前返回之前，要么像这里一样用普通
   * 表达式 —— 这个计算只是拼一个长度 ≤4 的数组，包一层 memo 的收益是负的。
   */
  const moduleRows: m.SyncModuleRow[] = (() => {
    const rows = modules.data?.modules ?? []
    if (rows.length) return rows
    return [
      {
        id: 'memory',
        label: '记忆中枢',
        root: data.remoteDir,
        // 与 `sync_roots::MODULES` 里 memory 的 `default_root` 必须一致。
        // 这里是 `/api/sync-modules` 还没回来时的兜底行，只影响首帧的
        // 「恢复默认」占位；写死单层会让首帧显示 `/agent2api-memory`，
        // 数据回来后又变成 `/agent2api/agent2api-memory`，看着像配置被改了。
        defaultRoot: 'agent2api/agent2api-memory',
        custom: false,
        selfManaged: false,
        state: data.lastSyncAt
          ? { lastAt: data.lastSyncAt, result: data.lastResult ?? undefined }
          : {},
      },
    ]
  })()
  const modulesReady = modules.data?.ready ?? ready

  /**
   * 四个模块里**最近**跑过的那一次：`{ id, at }`，一个都没跑过是 `null`。
   *
   * ── 为什么需要它（2026-12-12）──────────────────────────────
   * 「同步设备」卡的本机行原先只读记忆中枢的 `sync.last.at`，于是刚同步完
   * 号池管家、那一行已经显示「刚刚」，这张卡却还是几天前的时刻 —— 用户以为
   * 同步没生效。四个模块各有独立远端目录、各自记录自己的上次运行，本机行该
   * 回答的问题是「这台机器最近一次同步是什么时候」，取最大值才对应这个问题。
   *
   * 判据用 `row.state.lastAt`（四行显示的那同一个字段），不另开一套口径 ——
   * 否则这张卡和上面四行会在同一时刻给出两个不同的时间，比现在更难解释。
   *
   * 与 `moduleRows` 一样**不能用 `useMemo`**：它在三个提前 `return` 之后执行，
   * 首帧 `loading=true` 会跳过这个 hook，次帧才调用 —— 两次渲染的 hook 数量
   * 不一致，React 抛「Rendered more hooks than during the previous render」。
   */
  const latestModule = (() => {
    let best: { id: string; at: number } | null = null
    for (const row of moduleRows) {
      const at = row.state?.lastAt
      if (typeof at !== 'number' || at <= 0) continue
      if (!best || at > best.at) best = { id: row.id, at }
    }
    return best
  })()

  /**
   * 一键同步：按四模块固定顺序**串行**跑一遍。
   *
   * ── 为什么定义在这里而不是跟其它动作放一起 ───────────────────
   * 它要读 `moduleRows`（判哪个模块走哪条接口），而 `moduleRows` 在三个提前
   * `return` **之后**才构造（理由见它自己的注释）。把 `runAll` 放进 JSX 之前
   * 的定义区，函数体里引用的就是 TDZ 里的 `const` —— 一调用就
   * `Cannot access 'moduleRows' before initialization`。所以它必须排在 `moduleRows`
   * 之后、`return` 之前。
   *
   * ── 为什么串行，不是 `Promise.all`（关键）──────────────────────
   * 四个模块共用同一台 WebDAV 服务器、同一套凭据、同一条上行带宽。并发跑会：
   *   · 抢带宽 —— 技能仓库几百个文件本来就慢，再挤上 22MB 的号池快照，两边都超时；
   *   · 撞限流 —— 坚果云这类对并发连接数有限制，同时 4 条连接容易被判成异常；
   *   · 撞 MKCOL —— 四条通道都要先建各自的目录，并发建同一父级第 N 层会互相
   *     拿到 405/409，虽然 `ensure_remote_directories` 有逐级回退，但会白跑一轮。
   * 串行总耗时就是四行各自耗时之和，与用户逐个点四次一样 —— 快的只是手。
   *
   * ── 为什么单个失败不中断 ─────────────────────────────────────
   * 四条通道互相独立（各自的目录、各自的包）。技能仓库报 401 时，号池管家
   * 没有理由跟着不跑。所以收集失败清单、跑完一起报，而不是让一个异常吃掉后面三个。
   *
   * ── 为什么进度要逐模块报 ─────────────────────────────────────
   * 四行加起来可能几十秒。一个「同步中…」转到底，用户不知道卡在哪一步、还剩几个
   * —— 那恰恰是原来不提供总按钮的理由。所以按钮上直接写「同步中 2/4 · 技能仓库」。
   */
  const runAll = async () => {
    // 顺序按 `MODULE_ORDER`（用量 → 技能 → 号池 → 记忆），与四行渲染同序：
    // 页面上从上到下就是这个顺序，进度文案里的名字才和眼睛看到的一致。
    const queue = MODULE_ORDER.filter(id => moduleRows.some(row => row.id === id))
    const failed: string[] = []
    setBusy('__all__')
    setActionError('')
    setRunAllProgress({ done: 0, total: queue.length, current: queue[0] ?? '' })
    try {
      for (let index = 0; index < queue.length; index += 1) {
        const id = queue[index]
        setRunAllProgress({ done: index, total: queue.length, current: id })
        try {
          const row = moduleRows.find(item => item.id === id)
          if (row && row.selfManaged === false) {
            // 记忆中枢走自己的引擎（`/api/memory/sync/run`），结果形状与另外三个
            // 不同，也还要给卡片头那句「上次同步」的戳留一份。
            const result = await m.runSync()
            setLastRun(result.outcome)
          } else {
            await m.runSyncModule(id)
          }
        } catch (caught) {
          failed.push(`${moduleLabel(id)}：${caught instanceof Error ? caught.message : String(caught)}`)
        }
      }
      if (failed.length > 0) {
        // 失败清单原样摆出来：只说「有 2 个失败」等于让用户自己再逐个点一遍
        // 才知道是哪两个、为什么。
        setActionError(t('一键同步完成，但有 {n} 个模块失败：{list}', {
          n: failed.length,
          list: failed.join(' / '),
        }))
      }
      reload()
      conflicts.reload()
      log.reload()
      modules.reload()
    } finally {
      setBusy('')
      setRunAllProgress(null)
    }
  }

  /**
   * 「间隔」的唯一写入点：失焦 / 回车。
   *
   * 越界值（<5 或 >1440）不提交，也不弹一句报错：输入框是受控的，草稿一清就
   * 自动回到已保存的值 —— 用户看到「填了 0 又变回去」就懂了。报错反而要解释
   * 「0 不代表关掉自动同步，关掉请用上面的开关」，那是一句话说不完的注解。
   */
  const commitInterval = () => {
    const raw = (intervalDraft ?? '').trim()
    setIntervalDraft(null)
    if (!raw) return
    const next = Math.round(Number(raw))
    if (!Number.isFinite(next) || next === data.intervalMin) return
    if (next < 5 || next > 1440) return
    void act('interval', () => m.saveSyncSetup({ 'sync.intervalMin': next }))
  }

  /**
   * 某一格目录名的唯一写入点：失焦 / 回车。
   *
   * 三种「不用提交」的情形，都不该产生一次写盘（写盘会顺带触发整页 reload，
   * 表现为「点一下框再点走，页面闪一下」）：
   *   · 没在编辑（草稿里没有这个 id）；
   *   · 值和生效值一样（用户只是点进来看了看）；
   *   · 只改了首尾斜杠 / 空格 —— 后端会把它们去掉，等于没改。
   *
   * 清空 = 恢复默认（后端的 `save` 对空串就是 `remove` 语义）。原来那张独立卡上
   * 还有一个「恢复默认」按钮，并卡删掉后这条路径就是唯一的恢复方式，所以输入框的
   * `placeholder` 填的就是默认目录名 —— 清空时看到的那串灰字就是「退回去是哪个」。
   */
  const commitRoot = (row: m.SyncModuleRow) => {
    const draft = rootDrafts[row.id]
    if (draft === undefined) return
    const next = draft.trim().replace(/^\/+|\/+$/g, '')
    if (next === row.root) {
      setRootDrafts(current => {
        const rest = { ...current }
        delete rest[row.id]
        return rest
      })
      return
    }
    void act(`root:${row.id}`, async () => {
      await m.saveSyncRoots({ [row.id]: next })
      setRootDrafts(current => {
        const rest = { ...current }
        delete rest[row.id]
        return rest
      })
    })
  }

  return (
    <div className='mm-sync'>
      {actionError ? <div className='mm-error'>{actionError}</div> : null}

      {/* ── 顶部：一句话说清这页在干什么 ──
          主操作不在这儿：截图里这张卡是纯说明条，真正的「立即同步」在下面的
          「快速同步」里 —— 用户要按的是「哪一份数据」，而不是笼统的「同步」。
          顶栏再放一个同名按钮会让人以为有两个入口。 */}
      <div className='mm-sync-bar'>
        <span className='mm-sync-bar-text'>
          {t('四个模块各自打包上传/下载，两边都改且不一样时进冲突队列等你裁决')}
        </span>
      </div>

      {/* ── WebDAV 服务器（凭据）──
          截图里这张卡自带账号 / 密码两个框和三个按钮。这里照做，但
          「测连接」测的是**当前输入框里的值**（后端 `post_sync_test` 接 body），
          这样可以「先验再存」；密码框从不下发原文，占位符说明「已保存」与否。

          ── 远端目录为什么从这张卡里撤掉了 ────────────────────────
          它和地址 / 账号 / 密码看着像一类（都能改「连哪儿」），但改它的后果
          完全不同：地址填错只是连不上，改一眼就看出来；远端目录改错会让两台
          设备指向**两个互不相干的包**，各自同步都「成功」，却永远看不到对方
          的数据 —— 这种错没有任何报错会提示。它的默认值（`agent2api/agent2api-memory`）
          对所有人都对，所以它从「怎么连」里拿出去，退回配置页「高级」那一栏，
          要改的人自己会去找。这张卡只管三件事：连哪、用谁连、密码。 */}
      <section className='mm-cfg-card' ref={credentialCard}>
        <div className='mm-cfg-card-head'>
          <div className='mm-cfg-card-title'>{t('统一 WebDAV 服务器')}</div>
          <span className='mm-cfg-card-note'>
            {t('密码经系统密钥加密保存，界面只显示掩码')}
          </span>
        </div>

        <div className='mm-sync-field'>
          <span className='mm-sync-field-label'>{t('存储类型')}</span>
          <SegmentedControl
            className='mm-sync-seg'
            aria-label={t('存储类型')}
            options={PROVIDERS}
            value={current.provider === 's3' ? 's3' : 'webdav'}
            onValueChange={next => put({ provider: next })}
          />
          {current.provider === 's3' ? (
            <span className='mm-sync-field-hint mm-sync-pending'>
              {t('S3 只存得下配置，跑不起来：打包、列目录、三方合并都还是 WebDAV 那一套。选 WebDAV 才有可用的同步。')}
            </span>
          ) : null}
        </div>

        <div className='mm-sync-pair'>
          <label className='mm-sync-field'>
            <span className='mm-sync-field-label'>
              {t('服务器地址（WebDAV）')}
              {/* 「默认值」这枚标记只在 `sync.url` 没填过时出现：框里那串是后端
                  替我们填的坚果云地址，不是用户确认过的。不标出来，用户会以为
                  自己上次填过它。改任何一个字符（或保存一次）它就消失。 */}
              {data.urlDefault ? (
                <span className='mm-sync-field-aside'>{t('（预填默认值，可改）')}</span>
              ) : null}
            </span>
            <Input
              value={current.url}
              placeholder='https://dav.jianguoyun.com/dav/'
              spellCheck={false}
              onChange={event => put({ url: event.target.value })}
            />
          </label>
          <label className='mm-sync-field'>
            <span className='mm-sync-field-label'>{t('账号')}</span>
            <Input
              value={current.username}
              spellCheck={false}
              autoComplete='username'
              onChange={event => put({ username: event.target.value })}
            />
          </label>
        </div>

        <label className='mm-sync-field'>
          <span className='mm-sync-field-label'>
            {t('密码')}
            <span className='mm-sync-field-aside'>{t('（WebDAV 密码，多设备必须一致；经系统密钥加密保存）')}</span>
          </span>
          <Input
            type='password'
            autoComplete='new-password'
            value={current.password}
            /* 已经存过就画一串掩码点（跟真密码的显示一模一样），而不是写一句
               「已保存」。理由：这里的位置语义就是「密码框」，用户扫一眼就知道
               「这格填过了」；写一句话反而让人怀疑这格是不是不用填。
               真正的事实放在 title 里，悬停能看到「留空 = 沿用」。 */
            placeholder={
              data.hasPassword
                ? '••••••••'
                : t('未设置（留空 = 沿用已保存的密码）')
            }
            title={t('留空 = 沿用已保存的密码；输入任意字符即覆盖')}
            onChange={event => put({ password: event.target.value })}
          />
        </label>

        <div className='mm-sync-actions'>
          <Button
            type='button'
            size='sm'
            variant='outline'
            disabled={busy === 'probe'}
            onClick={() =>
              void act('probe', async () => {
                const result = await m.testSync({
                  url: current.url,
                  username: current.username,
                  // 空串 = 没动这一栏，交给后端沿用已保存的密码
                  password: current.password,
                })
                setTest({ ...result })
              })
            }
          >
            {busy === 'probe' ? t('测试中…') : t('测试连接')}
          </Button>
          <Button
            type='button'
            size='sm'
            variant='default'
            disabled={busy === 'setup'}
            onClick={() =>
              void act('setup', async () => {
                await m.saveSyncSetup({
                  'sync.provider': current.provider,
                  'sync.url': current.url,
                  'sync.username': current.username,
                  'sync.password': current.password,
                  // `sync.remoteDir` 故意不发：这张卡不再管远端目录，不发 = 不改，
                  // 已保存的值原样留在原地（配置页「高级」里才有它的入口）。
                  'sync.preset': current.preset,
                  'sync.deviceName': current.deviceName,
                })
                // 保存成功后草稿清空：下一次 `data` 回来就铺新值
                drafted.current = false
                setForm(null)
              })
            }
          >
            {busy === 'setup' ? t('保存中…') : t('保存设置')}
          </Button>
          <Button
            type='button'
            size='sm'
            variant='destructive'
            onClick={() => setConfirmReset(true)}
          >
            {t('清除配置')}
          </Button>
        </div>

        {confirmReset ? (
          <div className='mm-cfg-confirm'>
            <span>
              {t('会清掉地址 / 账号 / 密码这些同步配置（远端包与本机已同步的数据不动）。确定？')}
            </span>
            <div className='mm-inline-actions'>
              <Button
                type='button'
                size='sm'
                variant='destructive'
                onClick={() =>
                  void act('reset', async () => {
                    await m.resetSyncSetup()
                    drafted.current = false
                    setForm(null)
                    setTest(null)
                    setConfirmReset(false)
                  })
                }
              >
                {t('确认清除')}
              </Button>
              <Button type='button' size='sm' variant='ghost' onClick={() => setConfirmReset(false)}>
                {t('取消')}
              </Button>
            </div>
          </div>
        ) : null}

        {test ? (
          <p className={`mm-outcome ${test.ok ? 'mm-outcome-done' : 'mm-outcome-fail'}`}>
            {test.ok ? t('连接正常：') : t('连接失败：')}{test.message}
          </p>
        ) : null}
      </section>

      {/* ── 本机与存储预设 ──
          存储预设记着这台机器接的是谁家的网盘，电脑名是别的设备在「设备列表」
          里看到的称呼。两者都不改变同步行为，所以跟真正决定「怎么连」的凭据
          分开，单独存。 */}
      <section className='mm-cfg-card'>
        <div className='mm-cfg-card-head'>
          <div className='mm-cfg-card-title'>{t('本机与存储预设')}</div>
          <span className='mm-cfg-card-note'>
            {t('存储预设只是备忘，不改变任何同步行为；电脑名随同步包上传，别的设备在「设备列表」里看到的就是它')}
          </span>
        </div>

        <label className='mm-sync-field'>
          <span className='mm-sync-field-label'>
            {t('存储预设')}
            <span className='mm-sync-field-aside'>{t('（仅备忘，帮你记服务器是哪家的）')}</span>
          </span>
          <select
            className='mm-select mm-sync-select'
            value={current.preset}
            onChange={event => put({ preset: event.target.value })}
          >
            {PRESETS.map(item => (
              <option key={item.value} value={item.value}>{t(item.label)}</option>
            ))}
          </select>
        </label>

        {/* 「电脑名」这一格：标签独占一行，输入框和「保存预设与电脑名」按钮并排一行。
            为什么不是原来那种「label 里塞标签+输入框，按钮当 label 的兄弟」：
            那样按钮的参照系是「标签+输入框」整块（52px 高），而 align-items 又被
            .mm-sync-inline 的 center 盖成了居中 —— 按钮既没跟输入框对齐，
            中间隔着一整片空白，「这一格和这个按钮是同一件事」的关联也被切断了。
            现在输入框和按钮是同一行的兄弟节点（都是 30px 高），天然平齐，
            按钮也紧跟在输入框右边。 */}
        <div className='mm-sync-device'>
          <label className='mm-sync-field-label' htmlFor='mm-sync-device-name'>
            {/* 名字随包上传进 `manifest.name`，别的机器在下面「设备列表」里看到的就是它。 */}
            {t('电脑名（下方设备列表里显示）')}
          </label>
          <div className='mm-sync-inline'>
            <Input
              id='mm-sync-device-name'
              className='mm-sync-device-input'
              value={current.deviceName}
              spellCheck={false}
              /* 占位符给设备 id：电脑名已经预填成系统电脑名了，框里通常不是空的，
                 这行占位符只在用户手动清空后可见 —— 那时他需要知道「留空会退到什么」，
                 答案就是同步包名用的设备 id。 */
              placeholder={data.device}
              onChange={event => put({ deviceName: event.target.value })}
            />
            <Button
              type='button'
              /* default 档 = h-[30px]，跟 Input 的 h-[30px] 一致。
                 原来用 sm（26px），就算对齐了也会比输入框矮 4px。 */
              size='default'
              variant='outline'
              disabled={busy === 'dirs'}
              onClick={() =>
                void act('dirs', async () => {
                  await m.saveSyncSetup({
                    'sync.deviceName': current.deviceName,
                    'sync.preset': current.preset,
                  })
                  drafted.current = false
                  setForm(null)
                })
              }
            >
              {busy === 'dirs' ? t('保存中…') : t('保存预设与电脑名')}
            </Button>
          </div>
        </div>
      </section>

      {/* ── 快速同步 ──
          四个模块各一行，每行一个「立即同步」。按钮可用与否读的是 WebDAV 凭据
          齐不齐（四个模块共用同一台服务器），跑的是各自的通道：

            · 记忆中枢 → `/api/memory/sync/run`（`selfManaged: false`）
            · 其余三个 → `/api/sync-modules/run`

          为什么不合并成一个「全部同步」按钮：四条通道的耗时差一个量级（技能仓库
          几百个文件、用量统计几十行），一个总按钮会让人以为「点了就要等很久」，
          于是不敢点。分开之后每一行的时间成本是它自己那一份。

          页头不放「刷新状态」：每次动作（保存 / 测连接 / 同步）之后 `act()` 已经
          重载了状态，再给一个手动刷新按钮等于承认「显示的可能过期」—— 而它并不会。

          ── 为什么现在是「一个循环」而不是「特例 + 循环」（2026-11-29）────
          早先记忆中枢那一行是手写的（它的目录名与上次同步来自 `/api/memory/sync/status`，
          另外三个来自 `/api/sync-modules`），其余三个走 `filter(id !== 'memory')`。
          两个来源、两段渲染，代价是：顺序不能由后端一处决定；任何字段改名都要改
          两处，漏一处那一行就静默变空。

          现在 `sync_modules::overview()` 把记忆的状态**翻译成同一种形状**下发，
          于是这里只剩一个循环，顺序完全由 `sync_roots::MODULES` 决定（与 AgentHub
          的「用量 → 技能 → 号池 → 记忆」一致）。`selfManaged` 仍然区分「点下去
          调哪个接口」，那是唯一需要分支的地方。 */}
      <section className='mm-cfg-card'>
        <div className='mm-cfg-card-head'>
          <div className='mm-cfg-card-title'>{t('快速同步')}</div>
          {/* 卡片头只留状态徽标（2026-11-29）。这里原来还有一句
              「11-25 13:56（…）· 上传 730.1KB」，整句删掉，两半各有更准的出处：
                · 时刻 —— 四行各自都带自己的 `lastAt`（`moduleSummary` 收尾处），
                  而这一句读的是**记忆中枢**的 `lastSyncAt`；
                · 体积 —— `bytes` 也只属于记忆中枢那一次结果。
              摆在「四个模块共用」的标题旁，它们会被读成「四者合计」，而四行是各自
              独立同步的，不存在这样一个合计。判据：**一个数字属于哪一行就画在
              哪一行**，挂到上一层容器上，读的人只能按容器的语义理解它。 */}
          <div className='mm-cfg-card-actions'>
            <StateBadge state={badge.state} label={badge.label} />
            {/* ── 一键同步（2026-12-10，用户要求）──────────────────
                「想四个内容全部同步时不用一个一个点」。位置选在卡片头而不是
                再加第五行：它是**对这张卡四行的批量动作**，不是第五个模块 ——
                混进列表里，用户会以为还有第五份数据。

                为什么只在全部就绪时可用：只要有一个模块的目录名不合法（后端
                `check_root` 会拒），串行跑到它就会失败并中断后面的。与其让用户
                点一次、看一条红字、再去改，不如先把「去配置」留在那一行。 */}
            <Button
              type='button'
              size='sm'
              variant='default'
              disabled={busy !== '' || !modulesReady}
              onClick={() => void runAll()}
            >
              {busy === '__all__'
                ? runAllProgress
                  ? t('同步中 {done}/{total} · {name}', {
                      done: runAllProgress.done + 1,
                      total: runAllProgress.total,
                      name: moduleLabel(runAllProgress.current),
                    })
                  : t('同步中…')
                : t('一键同步全部')}
            </Button>
          </div>
        </div>
        <div className='mm-cfg-card-sub'>
          {t('四个模块共用上面那台服务器，各自传到自己的根目录（点目录名可改，清空恢复默认）')}
        </div>

        {moduleRows.map(row => {
          // 记忆中枢走自己的接口（`/api/memory/sync/run`），其余三个走
          // `/api/sync-modules/run`。除这一处外，四行的渲染完全相同。
          // 后端字段叫 `selfManaged`（「由 sync_modules 自己管」），**为 false 的
          // 恰恰是记忆中枢** —— 它有独立引擎。直接沿用这个名字会读反：`if (selfManaged)`
          // 看起来像「走记忆那条路」，实际是「走本模块的接口」。这里换成按**目标
          // 接口**命名，读起来就不用再翻后端定义。
          const viaModuleApi = row.selfManaged !== false
          const key = viaModuleApi ? `run:${row.id}` : 'run'
          const isBusy = busy === key
          // 名字带上 `row`：外层那个 `summary` 是「记忆中枢上一次的结果」，
          // 给卡片头那条戳算体积用。两个同名变量在同一个函数体里，读的人
          // 容易以为下面那三行渲染的是外层那个值。
          const rowSummary = moduleSummary(row)
          const lastError =
            typeof row.state?.lastError === 'string' ? row.state.lastError : ''
          // 后端在 `run_tables` 的 result 里写 `rootChangedFrom`：这一轮用的目录
          // 与上一次成功同步时不是同一个。只写日志等于没写，所以在这里常驻一行。
          const rawResult = row.state?.result
          const rootChangedFrom =
            typeof rawResult === 'object' && rawResult !== null
              ? String((rawResult as Record<string, unknown>).rootChangedFrom ?? '')
              : ''
          const rowReady = modulesReady
          return (
            <div className='mm-quick-row' key={row.id}>
              <div className='mm-quick-main'>
                <div className='mm-quick-title'>
                  {t(row.label)}
                  <span className='mm-sync-info' title={moduleHint(row.id)}>
                    i
                  </span>
                </div>
                {/* 根目录就在这一行里改（2026-11-29）。
                    这里原来只是一个只读的 `/{row.root}`，另有一整张「模块根目录」
                    卡在下面承担编辑 —— 同一份数据画了两遍，而两处对不上时（比如
                    某一行已经改过、卡片还显示旧值）没有任何提示。现在编辑入口
                    回到「这个目录属于哪个模块」的那一行：点目录名变输入框，
                    失焦 / 回车提交，清空 = 恢复默认（后端 `save` 对空串就是
                    `remove` 语义，与原来那个「恢复默认」按钮同一条路）。
                    逐格提交的理由不变：改一格和改四格是两件事，四格一起提交时
                    一格没通过校验会连坐另外三格。 */}
                <div className='mm-quick-sub'>
                  {t('根目录')}{' '}
                  {rootDrafts[row.id] !== undefined ? (
                    <span className='mm-quick-root'>
                      <span className='mm-quick-root-slash'>/</span>
                      <input
                        className='mm-quick-root-input'
                        value={rootDrafts[row.id]}
                        spellCheck={false}
                        autoFocus
                        aria-label={t('{name}的网盘根目录', { name: t(row.label) })}
                        placeholder={row.defaultRoot}
                        onChange={event =>
                          setRootDrafts(current => ({ ...current, [row.id]: event.target.value }))
                        }
                        onBlur={() => commitRoot(row)}
                        onKeyDown={event => {
                          if (event.key === 'Enter') {
                            event.currentTarget.blur()
                          }
                          if (event.key === 'Escape') {
                            setRootDrafts(current => {
                              const next = { ...current }
                              delete next[row.id]
                              return next
                            })
                          }
                        }}
                      />
                    </span>
                  ) : (
                    <code
                      className='mm-quick-root-edit'
                      role='button'
                      tabIndex={0}
                      title={t('点击修改网盘上的目录名（清空 = 恢复默认 /{root}）', {
                        root: row.defaultRoot,
                      })}
                      onClick={() =>
                        setRootDrafts(current => ({ ...current, [row.id]: row.root }))
                      }
                      onKeyDown={event => {
                        if (event.key === 'Enter' || event.key === ' ') {
                          event.preventDefault()
                          setRootDrafts(current => ({ ...current, [row.id]: row.root }))
                        }
                      }}
                    >
                      /{row.root}
                    </code>
                  )}
                  {row.legacy ? (
                    <span className='mm-quick-warn'> · {t('沿用旧配置，改一次即写入新位置')}</span>
                  ) : null}
                  {/* 存过旧版单层默认值的机器：后端把这一格判成「没配过」，跟着新
                      默认（`agent2api/` 下）走。用户没动过任何设置，网盘上却多出
                      一个 `agent2api/` —— 不说一句会以为是自己误操作。
                      与上面 `legacy` 互斥：`legacy` 是「用了老配置项」，
                      `migrated` 是「老配置项/老存值等于旧默认值，本轮已按新默认解析」。 */}
                  {row.migrated ? (
                    <span
                      className='mm-quick-warn'
                      title={t(
                        '这一格原来存的是旧版单层目录名，现在四个模块统一收进「agent2api/」父目录，所以按新的「{root}」解析。旧目录里的数据不会被合并进来 —— 如果那边的数据还要，先把它改回「{legacy}」同步一次，再改回新目录。',
                        { root: row.root, legacy: legacyOf(row.root) }
                      )}
                    >
                      {' · '}
                      {t('已收进「agent2api/」父目录（原为单层）')}
                    </span>
                  ) : null}
                  {/* 号池是唯一会删数据的通道，那句警告必须常驻（见 `poolNote`）。 */}
                  {row.id === 'pool' ? (
                    <span className='mm-quick-warn'> · {poolNote()}</span>
                  ) : null}
                </div>
                <div className={rowReady ? 'mm-quick-ok' : 'mm-quick-off'}>
                  {rowReady ? t('已就绪') : blocked}
                  {rowSummary ? (
                    <>
                      <span className='mm-sync-sep'> · </span>
                      {rowSummary}
                    </>
                  ) : null}
                </div>
                {/* 「上次失败」单独一行、不并进上面那句：失败原因往往很长
                    （HTTP 状态 + 远端回显），塞进同一行会把「已就绪」挤没。 */}
                {lastError ? (
                  <div className='mm-quick-fail' title={lastError}>
                    {t('上次失败：{reason}', { reason: lastError })}
                  </div>
                ) : null}
                {/* 目录被改过时也要说一声，而且**不能只在日志里**：
                    改完之后这一行照样显示「已就绪 · N 行」，看起来与平常一样，
                    但数据已经换到网盘上的另一条路径 —— 旧目录里的那份不会被
                    合并进来。2026-12-10：两台机器一个用 `agent2api-pool`、一个
                    用 `agent2api/agent2api-pool`，各自都绿，账号却在两条平行线上，
                    最后一台把另一台的账号清空了。 */}
                {rootChangedFrom ? (
                  <div
                    className='mm-quick-fail'
                    title={t(
                      '这个模块上次同步用的是网盘上的「{from}」，当前是「{root}」。改目录等于换了一条路径：旧目录里的数据不会被合并进来，两台机器要用同一个目录名才能看到同一份数据。',
                      { from: rootChangedFrom, root: row.root }
                    )}
                  >
                    {t('同步目录已从上一次的「{from}」改为「{root}」：旧目录的数据不会并入', {
                      from: rootChangedFrom,
                      root: row.root,
                    })}
                  </div>
                ) : null}
              </div>
              {rowReady ? (
                <Button
                  type='button'
                  size='sm'
                  variant='outline'
                  className='mm-quick-run'
                  disabled={isBusy}
                  onClick={() =>
                    void act(key, async () => {
                      if (viaModuleApi) {
                        await m.runSyncModule(row.id)
                      } else {
                        const result = await m.runSync()
                        setLastRun(result.outcome)
                      }
                    })
                  }
                >
                  {isBusy ? t('同步中…') : t('立即同步')}
                </Button>
              ) : (
                /* 没配好就不给一个按下去必然报错的按钮，直接指路到上面那张卡。
                   AgentHub 在这一格也是「去配置」—— 那是同一个判断：这里缺的是
                   凭据，不是模块本身。 */
                <Button type='button' size='sm' variant='outline' onClick={gotoCredentials}>
                  {t('去配置')}
                </Button>
              )}
            </div>
          )
        })}

        {/* 模块表读不到时的空态。原来这句挂在那张「模块根目录」卡上，卡删掉后
            如果不搬过来，`/api/sync-modules` 一挂这张卡就只剩标题和副标题 ——
            看起来像「同步功能不存在」，而不是「读不到目录」。 */}
        {moduleRows.length ? null : (
          <span className='mm-sync-field-hint'>
            {modules.error
              ? t('读不到模块目录：{error}', { error: modules.error })
              : t('正在读取模块目录…')}
          </span>
        )}

        {/* 「上一次整体跑成什么样」的收尾提示。原来跟着「同步状态」卡一起被删，
            但它不在别处出现：上面那条戳只报时刻与体积，徽标只报三档状态，
            失败原因（HTTP 状态 / 远端回显）没有第二个出口 —— 删掉等于把
            「为什么上次没成」从页面上抹掉，所以搬到这里。 */}
        {lastRun && lastRun.status !== 'done' ? (
          <p className='mm-outcome mm-outcome-fail'>
            {lastRun.status === 'skipped'
              ? t('跳过：{reason}', { reason: lastRun.reason ?? '—' })
              : t('失败：{reason}', { reason: lastRun.error ?? '—' })}
          </p>
        ) : null}
      </section>

      {/* ── 同步行为（总开关 / 自动定时 / 间隔）──
          这三个键原来只在配置页的「同步」分组里有控件，而配置页现在把它们标成
          owner=`sync`（那一页只留一句「去同步页改」）。所以编辑入口必须落在这一
          页 —— 否则「去同步页」指过去是一片只读状态，用户会以为功能坏了。

          为什么放在「快速同步」下面：那三张卡（凭据 / 快速同步 / 同步行为）里，
          前两张是「读」与「按一次就做一件事」，这三项是**能改的节奏**。混在一起，
          整卡会在「读」和「写」之间反复横跳；分开之后，卡片标题就是语义分界。
          （原来这里写的是「不要塞进同步状态卡」—— 那张卡 2026-11-29 已并进
          「快速同步」，这句话失去了指代对象，改成现在这三个名字。）

          为什么即时保存而不是给一个「保存」按钮：开关没有中间态，改了就是改了；
          一键保存还会引出「我改了没保存就切页签」的旧问题。 */}
      <section className='mm-cfg-card'>
        <div className='mm-cfg-card-head'>
          <div className='mm-cfg-card-title'>{t('同步行为')}</div>
          <span className='mm-cfg-card-note'>
            {t('决定「什么时候自动跑」；手动「立即同步」不受这两项影响')}
          </span>
        </div>

        <div className='mm-sync-grid mm-sync-behave'>
          <span>{t('自动同步')}</span>
          <div className='mm-sync-cell'>
            <Switch
              aria-label={t('自动同步')}
              checked={data.auto}
              /* 原来这里还受「同步总开关」管。那个开关删了（2026-12-12）：
                 它和 `sync.auto` 在后端是同一条 `&&` 的两个操作数，表达的是
                 同一件事，界面上却摆成两行、还要写「先打开上面的总开关」解释
                 联动 —— 用户第一反应是「下面这个是不是坏了」。现在只剩一行。 */
              disabled={busy === 'auto'}
              onCheckedChange={next => {
                if (next === data.auto) return
                void act('auto', () => m.saveSyncSetup({ 'sync.auto': next }))
              }}
            />
            <span className={data.auto ? 'mm-sync-on' : 'mm-muted'}>
              {data.auto ? intervalText(data.intervalMin) : t('只剩手动同步')}
            </span>
          </div>

          <span>{t('同步间隔')}</span>
          <div className='mm-sync-cell'>
            <Input
              type='number'
              className='mm-cfg-number'
              aria-label={t('同步间隔（分钟）')}
              min={5}
              max={1440}
              step={5}
              disabled={!data.auto}
              value={intervalDraft ?? String(data.intervalMin)}
              onChange={event => setIntervalDraft(event.target.value)}
              onBlur={commitInterval}
              onKeyDown={event => {
                // 回车 = 失焦：不逼用户去点别处才能提交一个数字。
                if (event.key === 'Enter') event.currentTarget.blur()
              }}
            />
            <span className='mm-muted'>{t('分钟（5 – 1440，改完点开别处即生效）')}</span>
          </div>
        </div>
      </section>

      {/* ── 冲突去向（只报数 + 跳转，不在这里裁决）──
          这一块原来是一整张「冲突裁决」卡：列出每条冲突、给「保留本地 / 保留远端 /
          忽略」三个按钮。2026-12-10 按用户要求改成信息卡，理由是裁决需要上下文，
          而上下文不在这一页：
            * 一条技能冲突的 `path` 是「渠道/技能名/SKILL.md」，判「留哪边」得知道
              那个技能是什么、本机装在哪 —— 这些全在技能仓库页，这里只有路径和哈希；
            * 记忆冲突要对着「某天的日志」两份正文看，那也在记忆页里。
          同步页的职责是配通道（服务器、账号、节奏、目录），不是处理数据。同一页
          既放服务器密码又放逐文件裁决，读的人分不清「这是设置还是待办」。
          所以这里只留「有几条、去哪个页处理」——信号不丢，动作回各自的页。 */}
      <section className='mm-cfg-card'>
        <div className='mm-cfg-card-head'>
          <div className='mm-cfg-card-title'>
            {t('冲突去向')}
            {/* 「不自动挑边」不是「不自动合并」：同一天的日志会按节拼平（两边内容
                都留下），那是合并、但没挑边。原句写「一律不自动合并」与新行为矛盾。 */}
            <span className='mm-sync-info' title={t('两边都改且内容不同时进队列，等人裁决 —— 自动挑一边必然丢掉另一边的工作。裁决按钮已移到各模块自己的页面：技能冲突在技能仓库「去重」，记忆冲突在记忆中枢「待确认」。')}>i</span>
          </div>
          <div className='mm-cfg-card-actions'>
            {/* 一行小字而不是徽标：零条是好消息，给它一个绿色圆角框会显得页面到处
                都在「报警/OK」。这里只想让人扫到「有没有要处理的」。 */}
            <span className={pendingTotal > 0 ? 'mm-sync-flag-warn' : 'mm-cfg-card-note'}>
              {t('{n} 条待裁决', { n: pendingTotal })}
            </span>
            {pendingByModule.length > 0 ? (
              <>
                <span className='mm-cfg-card-note'>·</span>
                <span className='mm-cfg-card-note'>
                  {pendingByModule.map(([id, n]) => `${moduleLabel(id)} ${n}`).join(' · ')}
                </span>
              </>
            ) : null}
          </div>
        </div>

        {/* 两个只可能有冲突的模块各给一个入口。用量统计与号池管家是整表快照通道，
            没有逐文件三方合并（`sync_modules::run_tables`），正常情况下不产生冲突行 ——
            给它们也摆一行按钮，只会让人点进去看到空页面。

            ── 按钮形态按「这个模块有没有活」切（2026-12-12）──────────
            原来技能那颗恒 `default`、记忆那颗恒 `variant='ghost'`。ghost 在 ui-kit
            里是 `border-transparent bg-transparent text-subtle shadow-none` —— 就是
            一段灰字，用户原话「毫无存在感，更是像是一个文字，不像是一个按钮」。
            而技能那颗不管有没有待裁决都最扎眼，「0 条待裁决」旁边挂一颗主色实心
            按钮，视觉重心和事实相反。

            现在两边同一套规则：
              · 有待裁决 → `default`（主色实心，带条数徽标）—— 这是「要做的事」；
              · 没有待裁决 → `outline`（控件底 + 描边）—— 仍然是个按钮，能看清能点，
                但不和主操作抢注意力。
            **不用 ghost 兜底零条状态**：那正是这次报障的形态。ghost 只适合「同一个
            动作的次要入口」（如日志卡的「刷新」），不适合「去另一个页面办一件事」。 */}
        <div className='mm-detail-actions'>
          <Button
            type='button'
            size='sm'
            variant={skillPending > 0 ? 'default' : 'outline'}
            onClick={() => {
              const host = window as unknown as {
                wbApp?: { showPage?: (name: string) => void }
                wbSkillsHub?: { open?: (tab?: string) => void }
              }
              // 必须先 open 再 showPage：技能仓库页是按需挂载的，用户此刻停在
              // 同步页时它还没挂载。open() 只切页签、不导航（它假设本页已挂载），
              // 所以先用它把 activeTab 记成 dedup（模块变量，挂载时首次渲染会读），
              // 再 showPage 导航过去触发挂载。少了 showPage 就是「点了没反应」。
              host.wbSkillsHub?.open?.('dedup')
              host.wbApp?.showPage?.('skills-hub')
            }}
          >
            {t('去技能仓库裁决技能冲突')}
            <PendingCount n={skillPending} />
          </Button>
          <Button
            type='button'
            size='sm'
            variant={memoryPending > 0 ? 'default' : 'outline'}
            onClick={() => (window as unknown as { wbApp?: { showPage?: (name: string) => void } })
              .wbApp?.showPage?.('memory')}
          >
            {t('去记忆中枢裁决记忆冲突')}
            <PendingCount n={memoryPending} />
          </Button>
        </div>

        <div className='mm-cfg-card-note' style={{ marginTop: 6 }}>
          {t('技能冲突要在「那个技能是什么」的上下文里判，记忆冲突要对着两份正文看 —— 两边都在各自的页面上，这里只报数。')}
        </div>
      </section>

      {/* ── 设备列表 ── */}
      <section className='mm-cfg-card'>
        <div className='mm-cfg-card-head'>
          <div className='mm-cfg-card-title'>
            {t('同步设备')}
            {/* 标题演变：「设备列表」→「记忆同步设备」（2026-11-29）→「同步设备」（2026-12-11）。
                
                上一版改名是为了防止误读：这张卡只读**记忆中枢**那个远端目录
                （`/api/memory/sync` 的 `devices`），而上面两张卡是四模块共用的。
                叫「设备列表」会让人在冲突卡看到「技能仓库 2 条」后、往下只看到
                一台设备，以为技能仓库没同步。四个模块各有一个远端目录、各自一份
                包清单，合并成一张表需要先有跨模块的设备并集，那是另一件事。

                现在改回短名，是因为「记忆同步设备」读起来像「记忆同步 的设备」，
                而且这一页四张卡里只有它把限定词顶在标题上，扫读时最扎眼。限定
                范围改由下面的 `i` 说明承担 —— 一件事只说一遍，不写在两处。

                两条解释都进 title：卡片下面不再挂一行说明。目标界面这张卡就是
                「标题 + 表」，多一行小字会让它比上面两张卡显得更重，而设备列表
                恰恰是最不需要读的一张。

                ── 2026-12-12 补：清单仍是记忆的包，时间不再是 ──────────
                改短名 + 把限定挪进 `i` 之后，出现了改名时没料到的一种误读：
                用户同步完号池管家，回来问「最后同步时间怎么没更新」。原因是
                本机那格的时间也来自记忆引擎。现在**清单**仍然只来自记忆的包
                （跨模块设备并集是另一件事，没做），但**本机那行的时间**改成
                四个模块里最近的一次 —— 一个数字属于哪一行就画在哪一行，这一格
                回答的是「这台机器最近同步过没有」，不该只由记忆一个模块代言。 */}
            <span
              className='mm-sync-info'
              title={t('设备清单本身只来自记忆中枢的包：远端每台设备各自上传一个包，这里列的是包，不是在线状态（用量统计 / 技能仓库 / 号池管家各自传到自己的根目录，各有各的包）。「最后同步」本机行取四个模块里最近的那一次，悬停看是哪一个；其他设备取它那个记忆包的修改时间 —— 那个包是它上传的那一刻写的。')}
            >
              i
            </span>
          </div>
        </div>

        {devices.length === 0 ? (
          <div className='mm-sync-empty'>
            {/* 两种空态：没账号 = 「还没开始配」，有账号 = 「配好了但远端还没有包」。
                这里不能再说「未配置 WebDAV」—— 地址栏里明明白白填着地址，用户会
                觉得页面在自相矛盾。 */}
            {data.configured ? t('远端还没有任何包，下一次「立即同步」会创建第一个。') : t('还没填 WebDAV 账号，远端没有设备。')}
          </div>
        ) : (
          <div className='mm-device-table'>
            <div className='mm-device-row mm-device-head'>
              <span>{t('设备')}</span>
              <span>{t('最后同步')}</span>
            </div>
            {devices.map(item => {
              /* ── 本机那一行为什么不再直接用 `item.lastSyncAt`（2026-12-12）──
                 用户的困惑原话：「我刚刚已经同步了，但是最后同步时间没有更新，
                 它什么时候会更新？」

                 根因是这一格与「记忆中枢」绑死了：后端 `devices()` 给本机行
                 塞的是记忆引擎的 `sync.last.at`，而用户刚点的是**号池管家**的
                 「立即同步」—— 那只写 `syncModuleState.pool.lastAt`。于是号池那
                 一行已经显示「刚刚」，这张卡却纹丝不动，看着像没生效。

                 四模块各自有独立的远端目录与自己的「上次跑」记录，本来就没有
                 单一时刻可以代表「这台机器同步过了」。所以本机行取**四个模块里
                 最近的那一次**，并把是哪个模块写在 title 里 —— 既不假装存在一个
                 「整体同步时间」，也不会让刚跑完的模块在这一格上隐身。
                 一个都没跑过（`latest` 为 null）才退回后端给的记忆时刻。 */
              const latest = item.self ? latestModule : null
              const when = latest ? latest.at : item.lastSyncAt
              const whenTitle = latest
                ? t('{name}：{time}', { name: moduleLabel(latest.id), time: fullTime(latest.at) })
                : when
                  ? fullTime(when)
                  : undefined
              return (
                <div key={item.package} className={item.self ? 'mm-device-row is-self' : 'mm-device-row'}>
                  <span className='mm-device-name'>
                    {/* 主名用人看得懂的显示名（`sync.deviceName`），设备 id 进 title：
                        「我的笔记本」是给人认的，`3f7a1c0e` 是用来对包的。
                        名字没读到过（这台设备还没被同步过）就退回设备 id，
                        而不是显示一片空白。
                        不把 id 也排在名字后面：这一列只有 120px（见
                        `page-memory.css` 的注释），两段挤在一行会把名字截成省略号，
                        而这一列唯一的用途就是「哪台设备」。 */}
                    <code title={item.name ? `${item.name} · ${item.device}` : item.device}>
                      {item.name || item.device}
                    </code>
                  </span>
                  <span
                    className={item.self ? 'mm-device-when self' : 'mm-device-when'}
                    title={whenTitle}
                  >
                    {/* 「多久以前」是这一列真正要回答的问题：它在读的时候是
                        「另一台还活着吗」，而不是「那是哪一天」。绝对时刻放
                        title 里，要精确定位时悬停即可。 */}
                    {when ? agoText(when) : '—'}
                  </span>
                </div>
              )
            })}
          </div>
        )}
      </section>

      {/* ── 同步日志（折叠） ── */}
      <section className='mm-cfg-card'>
        <div className='mm-cfg-card-head'>
          <div className='mm-cfg-card-title'>
            {t('同步日志')}
            <span
              className='mm-sync-info'
              title={t('四个模块共用这一份流水：用量统计、技能仓库、号池管家、记忆中枢每次同步都写一条，出问题时按模块筛。')}
            >
              i
            </span>
          </div>
          <div className='mm-cfg-card-actions'>
            <span className='mm-cfg-card-note'>
              {t('{n} 条，出问题时先看这里（含失败原因）', { n: log.data?.total ?? 0 })}
            </span>
            <Button type='button' size='sm' variant='ghost' onClick={() => setShowLog(value => !value)}>
              {showLog ? t('收起') : t('展开')}
            </Button>
            <span
              className='mm-sync-info'
              title={t('每次同步都会写一条：打包、上传、合并、冲突、失败原因。默认折叠是因为正常情况下没人需要看它，出问题时才需要。')}
            >
              i
            </span>
          </div>
        </div>

        {showLog ? (
          <>
            <div className='mm-inline-actions'>
              {/* 模块筛选：`''` = 全部。按钮而不是下拉 —— 只有五个选项，
                  下拉要多两次点击才看得到「有哪些模块」，而这一行的作用是让人
                  一眼看到「还能按模块看」。 */}
              <div className='mm-mod-filter'>
                <button
                  type='button'
                  className={logModule === '' ? 'mm-mod-chip is-on' : 'mm-mod-chip'}
                  onClick={() => setLogModule('')}
                >
                  {t('全部')}
                </button>
                {MODULE_ORDER.map(id => (
                  <button
                    key={id}
                    type='button'
                    className={logModule === id ? 'mm-mod-chip is-on' : 'mm-mod-chip'}
                    onClick={() => setLogModule(id)}
                  >
                    {moduleLabel(id)}
                  </button>
                ))}
              </div>
              <Button type='button' size='sm' variant='ghost' onClick={() => log.reload()}>{t('刷新')}</Button>
              <Button type='button' size='sm' variant='ghost' onClick={() => setShowPreview(value => !value)}>
                {showPreview ? t('收起包清单') : t('看本次会打包什么')}
              </Button>
            </div>

            {showPreview ? (
              preview.loading ? <Panel loading error=''>{null}</Panel> : preview.data ? (
                <div className='mm-file-list'>
                  <div className='mm-muted'>
                    {t('{n} 个文件，生成于 {when}', { n: preview.data.files.length, when: timeText(preview.data.createdAt) })}
                  </div>
                  {preview.data.files.slice(0, 200).map(file => (
                    <div key={file.path} className='mm-file-row'>
                      <code>{file.path}</code>
                      <span className='mm-muted'>{sizeText(file.size)}</span>
                    </div>
                  ))}
                  {preview.data.files.length > 200 ? (
                    <div className='mm-muted'>{t('还有 {n} 个未列出', { n: preview.data.files.length - 200 })}</div>
                  ) : null}
                </div>
              ) : null
            ) : null}

            {log.loading ? <Panel loading error=''>{null}</Panel> : null}
            {log.data && log.data.entries.length === 0 ? (
              <div className='mm-sync-empty'>{t('还没有同步记录。')}</div>
            ) : null}
            {log.data?.entries.map(row => (
              <div key={row.id} className='mm-log-row'>
                {/* 日志是历史记录：这里要的是「哪一天几点」，不是「多久以前」。
                    相对时间在日志里会让人反复心算，而且三天前的一行和三条前
                    的一行都显示「3 天前」时分不清先后。 */}
                <span className='mm-muted mm-log-when' title={fullTime(row.at)}>{clockText(row.at)}</span>
                <StateBadge state={row.ok ? 'ok' : 'bad'} label={row.ok ? t('成功') : t('失败')} />
                {/* 模块列常驻，即使当前筛选是「全部」：切到某一模块时这一列
                    会整列同值，看着冗余，但「全部」时它是唯一能区分四行来源的
                    信息 —— 只在筛选时才显示，等于让默认视图又退回一锅粥。 */}
                <span className='mm-mod-tag'>{moduleLabel(row.module)}</span>
                <span className='mm-log-action'>{row.action}</span>
                <span className='mm-muted'>{row.detail}</span>
              </div>
            ))}
          </>
        ) : null}
      </section>
    </div>
  )
}

/* ─── 页面壳 ───────────────────────────────── */

/**
 * 页面根。
 *
 * ── 这一层为什么必须存在 ────────────────────────────────────
 * 内容组件（`WebdavSync`）从页签搬过来时是「页签内容」：它假设外面已经有一个
 * 撑满高度、自己滚动的容器（记忆页的 `.mm-body-area` 就是那个）。作为一级页面，
 * 外面换成 `.page.active`（`display:block` + `overflow-y:auto`），两者的高度
 * 语义不一样 —— 直接塞进去，内容里的 `overflow:auto` 会算不出高度，滚动条
 * 要么消失要么跑到页面外。
 *
 * 所以补一层 `.mm-page`（`flex column` + `height:100%` + `min-height:0`）。
 * 这是记忆页同款的壳，`.mm-sync` 当初就是它的子节点，高度链完全一致 ——
 * 搬家后视觉不需要重新调。
 *
 * ── 为什么这里没有页签栏、也没有页面标题 ────────────────────
 * 页签栏是「同一份数据的多个视图」才需要的东西，这一页只有一份内容。
 * 标题也不必画：顶栏面包屑已经写着「WebDAV 同步」（`PAGE_LABELS`），页内再写一遍
 * 是重复信息 —— 和技能仓库 / 记忆中枢的处理一致，它们的页内也没有大标题。
 */
function WebdavSyncPage(): React.ReactElement {
  /**
   * 重新进入这一页就静默重拉。
   *
   * ── 两条触发路径，与记忆页同一口径 ──────────────────────────
   * 1. `wb:page`：用户点左侧导航切到本页，detail 就是 `webdav-sync`。
   * 2. `visibilitychange`：窗口被切走又切回来（`wb:page` 不派发，只看第一路会漏）。
   *
   * ── 为什么首屏那一次要跳过 ──────────────────────────────────
   * `index.tsx` 在模块求值末尾会为「上次停留的页面」先派发一次 `wb:page`。
   * 上次正好停在 WebDAV 同步页时，这一发会在组件刚挂载、`useLoad` 已经发出请求之后
   * 到达 —— 不拦就是首屏同一批接口各请求两次。`booted` 用一个微任务把「首屏
   * 那一发」让过去：挂载同步完成后立刻置真，之后的才是真·切页。
   *
   * ── 为什么不做定时轮询 ──────────────────────────────────────
   * 同步状态的变化都是「用户刚才做了什么」（点了立即同步、改了凭据、别的设备
   * 传了包）引起的。定时拉只会让静止的页面每 N 秒闪一次 loading。别的设备上传
   * 这件事本机本来也不知道，轮询也补不上。
   */
  const booted = React.useRef(false)
  React.useEffect(() => {
    booted.current = true
  }, [])

  React.useEffect(() => {
    const onPage = (event: Event) => {
      if ((event as CustomEvent<unknown>).detail !== 'webdav-sync') return
      if (!booted.current) return
      notifyEnter()
    }
    const onVisible = () => {
      if (document.hidden) return
      const current = (window as unknown as { wbApp?: { currentPage?: string } }).wbApp?.currentPage
      // `currentPage` 缺失（老外壳没有这个字段）时按「就在这一页」处理：
      // 宁可多刷一次，也不要因为读不到字段就退化成「永不刷新」。
      if (current && current !== 'webdav-sync') return
      if (!booted.current) return
      notifyEnter()
    }
    window.addEventListener('wb:page', onPage)
    document.addEventListener('visibilitychange', onVisible)
    return () => {
      window.removeEventListener('wb:page', onPage)
      document.removeEventListener('visibilitychange', onVisible)
    }
  }, [])

  return (
    <div className='mm-page'>
      <WebdavSync />
    </div>
  )
}

/* ─── 挂载 ─────────────────────────────────── */

const PAGE_SELECTOR = '.page[data-page="webdav-sync"]'

let mounted = false

function mount(): void {
  if (mounted) return
  const section = document.querySelector<HTMLElement>(PAGE_SELECTOR)
  if (!section) return
  mounted = true
  section.replaceChildren()
  createRoot(section).render(<WebdavSyncPage />)
}

mountOnPage('webdav-sync', PAGE_SELECTOR, mount)

declare global {
  interface Window {
    /** WebDAV 同步（壳侧接口，与 `wbMemory` / `wbSkillsHub` 同一套约定）。 */
    wbWebdavSync?: {
      load(): Promise<void>
      /** 从别处跳过来（目前只有记忆中枢仪表盘的「去裁决」与「同步设置」用）。 */
      open(): void
    }
  }
}

window.wbWebdavSync = {
  load: async () => { /* 页面自己首屏拉数据，这里只保留接口形状 */ },
  open: () => {
    (window as unknown as { wbApp?: { showPage?: (name: string) => void } })
      .wbApp?.showPage?.('webdav-sync')
  },
}