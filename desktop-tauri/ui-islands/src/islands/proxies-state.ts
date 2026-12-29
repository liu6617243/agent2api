import { t } from '../i18n'
import { isPortlessSubscription } from './accounts-shared'
import { acceptProxyPool } from './proxy-pool-cache'
import type { ProxyUsage } from '../../../ui-shared/proxy-usage'
import { proxyServiceLabels } from '../../../ui-shared/proxy-usage'
import type { ClashProxySnapshot } from '../../../ui-shared/clash-proxy'
import { clashProviderLabel, rememberClashProvider } from '../../../ui-shared/clash-proxy'

/* ─── 后端形态 ───────────────────────────────── */

export type ProxyPoolItem = ProxyUsage & {
  id: string
  name: string
  source: string
  enabled: boolean
  sourceEnabled?: boolean
  localDisabled?: boolean
  deletable?: boolean
  listenerUid?: string
  protocol: string
  host: string
  port: number | null
  username: string
  password: string
  nonDirect?: boolean
  createdAt: number
  updatedAt: number
  lastTest: {
    success?: boolean
    ip?: string
    durationMs?: number
    at?: number
    error?: string | null
  } | null
  resolved: { protocol?: string; host?: string; port?: number | null; label?: string } | null
  resolveError: string | null
  /** 订阅节点的归属订阅（`subscriptions` 里的 id）；手动 / Clash 条目为空串 */
  providerId?: string
  /** 订阅节点在机场清单里的原始节点名（池条目的展示名可能被改过） */
  node?: string
  /** 孤儿订阅节点：所属订阅已不存在（后端标注），只读镜像的**唯一例外** —— 可手动删除 */
  orphan?: boolean
}

export type ProxyPoolPayload = {
  items?: ProxyPoolItem[]
  removed?: string
  updateProxyReset?: boolean
  updateProxyResetSaved?: boolean
  clash?: ClashProxySnapshot
  changes?: number
  syncError?: string | null
  /** 内核装没装（见 accounts-shared 的 portlessSubscriptionLabel） */
  kernelInstalled?: boolean
  /** 本地隐藏的订阅节点数（页头「恢复隐藏」按钮） */
  hiddenCount?: number
  /** 恢复隐藏时实际清掉的墓碑数 */
  restored?: number
  /**
   * 启用 / 禁用响应里的监听器联动（`none` / `closing` / `opening`）：
   * 订阅节点的端口要等内核重建完才落地，页面按它决定要不要盯一会儿列表
   * （见 `settleListener`）。manual / clash 条目恒 `none`。
   */
  listener?: 'none' | 'closing' | 'opening'
  imported?: import('../../../ui-shared/proxy-import').ProxyImportReport
}

export type ProxyTestResult = {
  success?: boolean
  status?: unknown
  ip?: string
  durationMs?: unknown
  error?: string
  /** 结果没能落库时的原因（测试结论仍然有效） */
  saveError?: string
  items?: ProxyPoolItem[]
  /** 批量测速（`fast`）只回这一条落盘的 lastTest，前端自己合并 */
  lastTest?: ProxyPoolItem['lastTest']
}

export type ProxySettings = {
  listenerPortBase?: number
  listenerPortEnd?: number
  testUrl?: string
  /** 订阅同步后自动测速新节点（默认开；后端 kv `proxySettings.autoTestAfterSync`） */
  autoTestAfterSync?: boolean
  defaults?: {
    listenerPortBase?: number
    listenerPortEnd?: number
    testUrl?: string
    autoTestAfterSync?: boolean
  }
}

/* ─── 桥（只声明本页用到的成员；不 declare global，理由见 accounts-shared）─── */

export type ProxyPoolBridge = {
  getProxyPool?: () => Promise<ProxyPoolPayload | null | undefined>
  createProxyPoolItem?: (payload: Record<string, unknown>) => Promise<ProxyPoolPayload | null | undefined>
  updateProxyPoolItem?: (payload: Record<string, unknown>) => Promise<ProxyPoolPayload | null | undefined>
  setProxyPoolItemEnabled?: (payload: { id: string; enabled: boolean }) => Promise<ProxyPoolPayload | null | undefined>
  removeProxyPoolItem?: (id: string, options?: { resetUpdateProxy?: boolean }) => Promise<ProxyPoolPayload | null | undefined>
  /** 恢复本地隐藏的订阅节点（清墓碑 + 内核重建） */
  restoreHiddenSubscriptionNodes?: () => Promise<ProxyPoolPayload | null | undefined>
  /**
   * `fast` = 批量测速：订阅节点直问内核 delay 接口（不切策略组 → 可并发、
   * 不回出口 IP），手动 / Clash 节点 5 秒超时且不查 IP。
   */
  testProxyPoolItem?: (id: string, fast?: boolean) => Promise<ProxyTestResult | null | undefined>
  syncClashToProxyPool?: () => Promise<ProxyPoolPayload | null | undefined>
  /** 测**未保存**的表单内容（弹窗里的「测试出口」，payload 是 `{proxy}`） */
  testProxy?: (payload: { proxy: unknown }) => Promise<ProxyTestResult | null | undefined>
  /** 连通性测试目标网址 */
  getProxySettings?: () => Promise<ProxySettings | null | undefined>
  saveProxySettings?: (payload: Record<string, unknown>) => Promise<ProxySettings | null | undefined>
}

export type ProxySharedWindow = {
  workbuddyDesktop?: ProxyPoolBridge
  wbApp?: {
    toast?: (message: string, kind?: 'err' | 'ok') => void
    formatTime?: (value: unknown) => string
    /** 当前页标识：首屏只在用户正看着本页时才自拉一次 */
    readonly currentPage?: string
  }
  /** 确认框（删除前问一句；与账号页同一个全局桥） */
  wbConfirm?: {
    ask?: (options: { title?: string; html?: string; okText?: string; okClass?: string }) => Promise<boolean>
  }
}

export function wb(): ProxySharedWindow {
  return window as unknown as ProxySharedWindow
}

export function toast(message: string, kind?: 'err' | 'ok'): void {
  wb().wbApp?.toast?.(message, kind)
}

export function errorMessage(error: unknown): string {
  return error instanceof Error ? error.message : String(error)
}

export function formatTime(value: unknown): string {
  return wb().wbApp?.formatTime?.(value) || ''
}

/** 耗时文案：`2300` → `2.3s`，`230` → `230ms`（与账号弹窗的出口测试同一口径） */
export function durationText(value: unknown): string {
  const ms = Number(value)
  if (!Number.isFinite(ms) || ms < 0) return ''
  return ms < 1000 ? `${Math.round(ms)}ms` : `${(ms / 1000).toFixed(1)}s`
}

/** 延迟档位（列名 2026-12-05 由「连接速度」改来）：与代理客户端节点面板同一语义 —— 绿快 / 黄中 / 红慢或超时 / 灰未测 */
export type SpeedTone = 'success' | 'warning' | 'destructive' | 'muted'

/**
 * 一次测试算不算成功 —— **「延迟」列与「最近检测」列的唯一判据**。
 *
 * 这两列原来各写各的：延迟列用 `last.success === false`（`undefined` 当成功），
 * 最近检测列用 `last.success ? '可用' : '失败'`（`undefined` 当失败）。后端
 * `record_test` 每次都写 `success`，所以缺字段只可能是**这个字段加上之前**落盘
 * 的历史记录 —— 那批数据上两列给出的是相反结论（一边「可用」一边「超时」）。
 *
 * 兜底看 `error`：旧写入器成功时也写 `durationMs`、失败才写 `error`，所以
 * 「有错误文案＝失败、没有＝成功」能覆盖没有 `success` 的记录。
 */
export function testPassed(last: ProxyPoolItem['lastTest'] | null | undefined): boolean {
  if (!last) return false
  if (typeof last.success === 'boolean') return last.success
  return !last.error
}

/**
 * 把一条的最近测试结果压成「一个数字 + 一档颜色」。
 * 数据源只有 `lastTest`（后端测试后写回），不额外发请求 —— 与"最近检测"列同源。
 */
export function speedInfo(item: ProxyPoolItem): { text: string; tone: SpeedTone; title: string } {
  const last = item.lastTest
  if (!last?.at) return { text: t('未测'), tone: 'muted', title: t('还没测过这个节点') }
  if (!testPassed(last)) {
    return { text: t('超时'), tone: 'destructive', title: last.error || t('连接失败') }
  }
  const ms = Number(last.durationMs)
  if (!Number.isFinite(ms) || ms < 0) {
    return { text: t('未测'), tone: 'muted', title: t('还没有耗时读数') }
  }
  const text = durationText(ms)
  /* 没有端口的订阅节点（lazy listeners 下的正常中间态）不参与快慢判断：
     它的耗时来自内核统一测试口，不代表绑定端口之后的表现，而「最近检测」列
     对这批节点显示的是「未分配端口」—— 同一份 `lastTest`，一列说「没测过」、
     一列挂一片红，整列扫下来像出了事故（2026-12-05 截图 218 行全红）。
     耗时照旧显示（信息不丢），但不上色、不给状态点。 */
  if (isPortlessSubscription(item)) {
    return { text, tone: 'muted', title: t('该节点还没分配端口，这个耗时来自内核统一测试口') }
  }
  // 阈值照代理客户端节点面板的观感：<0.5s 绿、<1s 黄、≥1s 红
  const tone: SpeedTone = ms < 500 ? 'success' : ms < 1000 ? 'warning' : 'destructive'
  // 批量测速走内核 delay 接口，拿不到出口 IP —— 没有就不显示「出口 未知」，
  // 单条「测试」仍然带 IP，照旧展示
  return {
    text,
    tone,
    title: last.ip ? t('出口 {ip} · {took}', { ip: last.ip, took: text }) : text,
  }
}

/** 确认框 / 提示里的 HTML 转义（值来自用户输入的名称） */
export function escapeHtml(value: string): string {
  return value.replace(/[&<>"']/g, char => (
    { '&': '&amp;', '<': '&lt;', '>': '&gt;', '"': '&quot;', "'": '&#39;' }[char] || char
  ))
}

export function itemName(item: ProxyPoolItem | null | undefined): string {
  return String(item?.name || item?.id || '')
}

/**
 * 能不能从本页移除。
 *
 * 2026-12-05 起三种来源都能移除：manual 真删，Clash / 订阅只删本地显示
 * （后端写墓碑，同步不再重建）。所以直接看后端给的 `deletable`；
 * 字段缺失时也不再用来源当闸门（后端才是唯一裁判，前端不该自作主张禁用）。
 */
export function canRemoveItem(item: ProxyPoolItem): boolean {
  return typeof item.deletable === 'boolean' ? item.deletable : true
}

/* ─── 三种来源的只读语义 ─────────────────────── */

/** lazy listeners：条目是否「还没有监听端口」（订阅节点的 port 为 null） */
export function isUnprovisionedItem(item: ProxyPoolItem): boolean {
  return item.source === 'subscription' && (item.port === null || item.port === undefined)
}

/**
 * 是否 Clash 同步来的只读镜像。
 *
 * 判定只认 `source`：视图侧据此禁用**编辑 / 删除**（名称与端口必须跟随 Clash），
 * 但**测试与批量测试照常可用**，**启用列也能开关** —— 那条开关写的是本地
 * 禁用位（本端用不用它），不是 Clash 侧的东西（见 ProxyPoolItem.localDisabled）。
 */
export function isClashItem(item: ProxyPoolItem): boolean {
  return item.source === 'clash'
}

/**
 * 是否订阅节点镜像（内核同步进来的只读条目，见 `core::proxy_pool`）。
 * 与 Clash 条目同一只读语义：禁用编辑 / 删除，测试与启停照常。
 */
export function isSubscriptionItem(item: ProxyPoolItem): boolean {
  return item.source === 'subscription'
}

/** 只读条目的统一判定（Clash 同步 / 订阅镜像都不给编辑与删除入口） */
export function isReadonlyPoolItem(item: ProxyPoolItem): boolean {
  return isClashItem(item) || isSubscriptionItem(item)
}

/**
 * 本地禁用中的条目（本页开关关掉的那一类）。
 *
 * 三种来源都有 `enabled`，但只有镜像条目会带 `localDisabled`：manual 条目的
 * 开关就是它自己的 `enabled`，所以判定要看**两处**而不是只看 `enabled === false`
 * —— 镜像条目的 `enabled` 是来源侧的值（Clash 里这条监听器开没开），
 * 它与本地那位是两条独立的轴。
 */
function isDisabledItem(item: ProxyPoolItem): boolean {
  return item.localDisabled === true || item.enabled === false
}

/**
 * 来源侧本身就关着的镜像条目（Clash 里这条监听器是停用的）。
 *
 * 这种 off **本页改不动**（本地开关改不了来源侧），所以开关要禁用并说明
 * 去哪儿改 —— 否则用户点一下、开关又弹回原位，只会以为是界面坏了。
 *
 * 只对 Clash 条目成立：订阅节点没有节点级来源开关（订阅停用会整条从池里
 * 摘掉），本页禁用写的是 `localDisabled`，不存在「来源侧关着」这一态。
 * 2026-12-29：旧逻辑曾把订阅禁用写成 `enabled: false`，这里再按订阅命中
 * 就会把开关锁死（点不回来）。
 */
export function isMirrorOffItem(item: ProxyPoolItem): boolean {
  return isClashItem(item) && item.enabled === false && item.localDisabled !== true
}

/**
 * 禁用中的订阅节点（它的监听端口已被关闭流程收掉）。
 *
 * **测试照常可用**：测试走统一测试口（切组即换节点，不开端口，见后端
 * `pool_test`），禁用挡的是「专用监听器与账号取用」，不挡测试 ——「先关着、
 * 偶尔测一下看机场修好没有」是合理用法。这里只用于地址列：禁用中又没有端口
 * 的条目，地址格要说明「为什么没有地址」。
 */
export function isDisabledSubscriptionItem(item: ProxyPoolItem): boolean {
  return isSubscriptionItem(item) && isDisabledItem(item)
}

/**
 * 孤儿订阅节点：所属订阅已不存在（后端标注 `orphan`）。
 *
 * 只读镜像的唯一例外 —— 归属订阅已删，任何同步都不会再碰它，允许手动删除
 * 清理（正常路径下订阅删除 / 禁用后条目会随同步自动摘掉，孤儿只出现在
 * 数据被外部工具清掉的场景）。仍不给编辑 / 启停（删除是唯一出路）。
 */
export function isOrphanSubscriptionItem(item: ProxyPoolItem): boolean {
  return isSubscriptionItem(item) && item.orphan === true
}

/** 写操作（删除 / 本地隐藏）是否放行：Clash 镜像不放，订阅节点可本地隐藏 */
export function isWritablePoolItem(item: ProxyPoolItem): boolean {
  return !isClashItem(item)
}

/**
 * 只读条目的统一说明（与后端同口径；岛在词典注入之后才求值）。
 *
 * 2026-12-04：后端改成「Clash Verge 优先、EasyClash 兜底」，客户端名不再是常量 ——
 * 这几条提示改成**按当前快照取客户端名**的函数。写成 `const` 常量的后果是：装着
 * Verge 的机器上，说明里会写「来自 EasyClash 同步」，跟页头按钮说的名字打架。
 */
export function clashReadonlyHint(provider: string): string {
  return t('来自 {provider} 同步（名称、端口跟随 {provider}），请到 {provider} 中修改；本页可启停、测试，也能从本地列表移除',
    { provider })
}

/** 订阅节点的只读说明（与后端 SUBSCRIPTION_READONLY_HINT 同口径；入口是「订阅管理」弹窗） */
export const SUBSCRIPTION_READONLY_HINT = t(
  '该节点来自订阅（名称、端口跟随订阅与内核），请在「订阅管理」里修改；启用可在本页关闭',
)

/** 订阅节点的删除提示：本地移除、不碰订阅，且不会自己回来 */
export const SUBSCRIPTION_DELETE_HINT = t(
  '从本页删除只会移除本地显示（订阅内容与内核配置不变，下次同步也不会恢复）；可用页头「恢复隐藏节点」找回',
)

/** 孤儿订阅节点的提示（可删除；与其它只读条目的说明区分开） */
export const ORPHAN_SUBSCRIPTION_HINT = t(
  '该节点所属订阅已删除，不会再被同步更新，可手动删除清理',
)

export function readonlyHint(item: ProxyPoolItem, provider: string): string {
  // 订阅节点可以删：删的只是本机列表 + 一条墓碑（下次同步不再重建），
  // 订阅内容与内核配置一概不动，所以提示要讲清「可删、且删了会怎样」
  if (isSubscriptionItem(item)) return SUBSCRIPTION_DELETE_HINT
  return clashReadonlyHint(provider)
}

/** Clash 条目开着的提示：讲清禁用改的是**哪一侧**（Clash 侧的端口不受影响） */
function clashEnableHint(provider: string): string {
  return t('禁用后本端不再用它（引用它的账号回退直连）；端口在 {provider} 侧，不受影响', { provider })
}

/** 订阅节点开着的提示（端口是本机内核起的，禁用会把它关掉） */
const SUB_ENABLE_HINT = t('禁用后本端不再用它（引用它的账号回退直连），并会关掉它的本地监听端口')

/** 本页禁用中的镜像条目：开着开关就恢复 */
const LOCAL_DISABLED_HINT = t('已在本页禁用（打开开关即恢复）')

/** 来源侧关着的条目（实践中只有 Clash 条目会这样）：本地开关改不动它 */
function mirrorOffHint(provider: string): string {
  return t('这条在 {provider} 里是停用的，本页启用不生效 —— 到 {provider} 里打开它', { provider })
}

/**
 * 启用列开关的悬浮提示：按「这条现在是什么状态、点在改哪一侧」选一句话。
 *
 * 四种状态各说各的，是因为它们对用户的意义完全不同：开着（可关，说清关了会
 * 发生什么）、本页关着（点一下就回来）、来源侧关着（本页改不了，得去哪儿改）、
 * 孤儿订阅节点（删了拉倒）。提示不写「已启用」这种同义反复 —— 开关的样子
 * 已经说明状态了。
 */
export function enableHint(item: ProxyPoolItem, provider: string): string | undefined {
  if (isOrphanSubscriptionItem(item)) return ORPHAN_SUBSCRIPTION_HINT
  if (item.localDisabled === true) return LOCAL_DISABLED_HINT
  if (isMirrorOffItem(item)) return mirrorOffHint(provider)
  // 订阅节点 `enabled: false` = 旧逻辑写下的本页禁用（见 isMirrorOffItem），
  // 提示按「本页禁用、点开即恢复」说；开着时说明禁用会关掉本地监听端口
  if (isSubscriptionItem(item)) return item.enabled === false ? LOCAL_DISABLED_HINT : SUB_ENABLE_HINT
  if (isClashItem(item)) return clashEnableHint(provider)
  return undefined
}

/* ─── store ─────────────────────────────────── */

type PoolState = {
  data: ProxyPoolPayload | null
  loading: boolean
  syncing: boolean
  error: string
  /** 正在测试的条目 id（行内按钮的文案与去重闸；批量测试时是「当前那一条」） */
  testing: string | null
  /** 写操作 / 单条同步在途的条目 id（该行的开关与按钮禁用，防连点） */
  pending: ReadonlySet<string>
  /** 批量操作在途（批量按钮的禁用与进度文案） */
  batchBusy: boolean
  /** 批量测试的进度 `{done, total}`；null = 没在跑 */
  batchProgress: { done: number; total: number } | null
  /**
   * 在跑的批量操作种类：`test` = 测试（一键 / 批量），`remove` = 删除。
   *
   * 两种操作共用 `batchBusy` / `batchProgress`（互斥执行），但按钮文案要分开 ——
   * 没有这个字段时，「批量删除」跑到一半会让「一键测速」按钮显示「测速中 3/12」。
   */
  batchKind: 'test' | 'remove' | null
  /** 本地隐藏的订阅节点数（页头「恢复隐藏」按钮） */
  hiddenCount: number
  /** 勾选的条目 id（只作用于当前勾选，不随列表刷新自动增减 —— 消失的会被剔除） */
  selected: ReadonlySet<string>
}

let state: PoolState = {
  data: null,
  loading: false,
  syncing: false,
  error: '',
  testing: null,
  pending: new Set<string>(),
  batchBusy: false,
  batchProgress: null,
  batchKind: null,
  hiddenCount: 0,
  selected: new Set<string>(),
}

const listeners = new Set<() => void>()

export function subscribe(listener: () => void): () => void {
  listeners.add(listener)
  return () => { listeners.delete(listener) }
}

export function getSnapshot(): PoolState {
  return state
}

function patch(partial: Partial<PoolState>): void {
  state = { ...state, ...partial }
  listeners.forEach(listener => listener())
}

/** 当前列表（`[]` = 还没读到或一条都没有，用 `state.data` 区分） */
export function items(): ProxyPoolItem[] {
  return state.data?.items ?? []
}

/** 「全选」的作用域：当前列表里的全部条目 id（顺序与表格一致） */
export function pickableIds(): string[] {
  return items().map(item => item.id)
}

/* ─── 勾选 ───────────────────────────────────── */

export function isPicked(id: string): boolean {
  return state.selected.has(id)
}

export function togglePick(id: string, picked: boolean): void {
  const next = new Set(state.selected)
  if (picked) next.add(id)
  else next.delete(id)
  patch({ selected: next })
}

export function setAllPicked(ids: string[], picked: boolean): void {
  const next = new Set(state.selected)
  for (const id of ids) {
    if (picked) next.add(id)
    else next.delete(id)
  }
  patch({ selected: next })
}

export function clearSelection(): void {
  patch({ selected: new Set<string>() })
}

export function accept(payload: ProxyPoolPayload | null | undefined): void {
  if (!payload || typeof payload !== 'object' || !Array.isArray(payload.items)) return
  const alive = new Set(payload.items.map(item => item.id))
  const selected = new Set([...state.selected].filter(id => alive.has(id)))
  patch({
    data: { ...state.data, ...payload },
    error: '',
    selected,
    hiddenCount: payload.hiddenCount ?? state.hiddenCount,
  })
  // 客户端名记一笔：账号页 / 更新设置那些「只有池条目、没有快照」的地方，
  // 靠它把「EasyClash 出口」念成实际装着的那个（见 clash-proxy 的 rememberClashProvider）
  rememberClashProvider(payload.clash ?? state.data?.clash)
  // 内核安装状态一起写进共享缓存：账号页下拉与这一页的地址列都按它区分
  // 「未被使用」与「内核未安装」（见 accounts-shared 的 portlessSubscriptionLabel）
  acceptProxyPool(payload.items, payload.kernelInstalled)
}

/* ─── 取数与单条动作 ─────────────────────────── */

export async function loadPanel(silent = false): Promise<void> {
  const bridge = wb().workbuddyDesktop
  if (typeof bridge?.getProxyPool !== 'function') {
    patch({ error: t('当前环境不支持代理池（桥接方法缺失）') })
    return
  }
  if (!silent) patch({ loading: true })
  try {
    const data = await bridge.getProxyPool()
    if (!data || !Array.isArray(data.items)) throw new Error(t('代理列表响应异常'))
    accept(data)
  } catch (error) {
    patch({ error: errorMessage(error) })
    if (!silent) toast(t('代理列表加载失败：{reason}', { reason: errorMessage(error) }), 'err')
  } finally {
    patch({ loading: false })
  }
}

export async function syncClash(): Promise<void> {
  const bridge = wb().workbuddyDesktop
  if (typeof bridge?.syncClashToProxyPool !== 'function') {
    toast(t('当前环境不支持同步（桥接方法缺失）'), 'err')
    return
  }
  if (state.syncing || state.batchBusy || state.testing || state.pending.size) return
  patch({ syncing: true })
  try {
    const data = await bridge.syncClashToProxyPool()
    if (!data || !Array.isArray(data.items)) throw new Error(t('代理列表响应异常'))
    accept(data)
    if (data.syncError) toast(t('没能同步：{reason}', { reason: data.syncError }), 'err')
    else toast(data.changes
      ? t('✅ 已同步 {provider} 出口（{n} 项变更）', { provider: clashProviderLabel(data.clash), n: data.changes })
      : t('已是最新，没有需要同步的变更'), 'ok')
  } catch (error) {
    toast(t('同步失败：{reason}', { reason: errorMessage(error) }), 'err')
  } finally {
    patch({ syncing: false })
  }
}

/** 恢复本地隐藏的订阅节点：只清本机墓碑，内核重建后节点会重新出现在池里 */
export async function restoreHidden(): Promise<void> {
  const bridge = wb().workbuddyDesktop
  if (typeof bridge?.restoreHiddenSubscriptionNodes !== 'function') {
    toast(t('当前环境不支持恢复隐藏节点（桥接方法缺失）'), 'err')
    return
  }
  try {
    const data = await bridge.restoreHiddenSubscriptionNodes()
    if (!data || !Array.isArray(data.items)) throw new Error(t('代理列表响应异常'))
    accept(data)
      toast(t('已恢复 {n} 个隐藏节点（同步完成后会重新出现）', {
        n: data.restored ?? 0,
      }), 'ok')
  } catch (error) {
    toast(t('恢复失败：{reason}', { reason: errorMessage(error) }), 'err')
  }
}

export async function testItem(item: ProxyPoolItem): Promise<void> {
  const bridge = wb().workbuddyDesktop
  if (typeof bridge?.testProxyPoolItem !== 'function') {
    toast(t('当前环境不支持代理测试（桥接方法缺失）'), 'err')
    return
  }
  if (state.testing) return
  patch({ testing: item.id })
  try {
    const data = await bridge.testProxyPoolItem(item.id)
    if (data?.items) accept({ items: data.items })
    if (data?.success) {
      const suffix = durationText(data.durationMs)
      // 出口 IP / 耗时是附带读数：IP 是后端数据、耗时只有数字，各自做形参不做键
      toast(t('✅ 「{name}」出口可用{ip}{took}', {
        name: itemName(item),
        ip: data.ip ? t('　出口 IP {ip}', { ip: data.ip }) : '',
        took: suffix ? `　${suffix}` : '',
      }))
    } else {
      toast(t('❌ 「{name}」{error}', { name: itemName(item), error: data?.error || t('连接失败') }), 'err')
    }
    if (data?.saveError) toast(t('测试结果没能记下：{reason}', { reason: data.saveError }), 'err')
  } catch (error) {
    toast(t('测试失败：{reason}', { reason: errorMessage(error) }), 'err')
  } finally {
    patch({ testing: null })
  }
}

export async function toggleItem(item: ProxyPoolItem, enabled: boolean): Promise<void> {
  const bridge = wb().workbuddyDesktop
  if (typeof bridge?.setProxyPoolItemEnabled !== 'function') {
    toast(t('当前环境不支持启停（桥接方法缺失）'), 'err')
    return
  }
  const pending = new Set(state.pending)
  pending.add(item.id)
  patch({ pending })
  try {
    const data = await bridge.setProxyPoolItemEnabled({ id: item.id, enabled })
    accept(data)
    const name = itemName(item)
    // 订阅节点的端口要等内核重建完才落地（见 settleListener）：后端不在请求里等，
    // 只回一句 listener，这里据此把文案说准，并悄悄盯几轮列表
    const listener = data?.listener ?? 'none'
    if (enabled) {
      toast(listener === 'opening'
        ? t('已启用「{name}」，正在补建监听端口（内核重建中）', { name })
        : t('已启用「{name}」', { name }))
    } else {
      toast(listener === 'closing'
        ? t('已禁用「{name}」，监听端口正在关闭（内核重建中）', { name })
        : t('已禁用「{name}」', { name }))
    }
    if (listener === 'closing' || listener === 'opening') void settleListener(item.id, listener)
  } catch (error) {
    toast(t('保存失败：{reason}', { reason: errorMessage(error) }), 'err')
  } finally {
    const next = new Set(state.pending)
    next.delete(item.id)
    patch({ pending: next })
  }
}

/**
 * 内核重建期间盯几轮列表，等这条的监听端口落到期望形态（禁用 → 清空、
 * 启用 → 有值）就收手。
 *
 * 与订阅增删后的 `pollSectionAfterChange` 同一手法（都是「后端命令是异步的、
 * 界面的最终状态要轮几轮才齐」），只是判据窄得多：只关心**这一条**的端口，
 * 所以收手条件是确定的，不必靠「刷够几轮就停」糊过去。上限 12 轮 × 1.5s：
 * 内核重建 + 节点同步的常见路径在一两秒内，慢路径（首次拉订阅）会走到上限，
 * 那时界面停在「端口待定」上也不假 —— 下一轮刷新（用户点刷新 / 切页）自然
 * 会把它拉到最终值。
 */
async function settleListener(id: string, listener: 'closing' | 'opening'): Promise<void> {
  for (let round = 0; round < 12; round += 1) {
    await new Promise(resolve => setTimeout(resolve, 1500))
    await loadPanel(true)
    const item = items().find(entry => entry.id === id)
    if (!item) return // 条目被删了（切订阅 / 手工删）—— 没什么可等的
    const open = item.port !== null && item.port !== undefined
    if (listener === 'closing' ? !open : open) return
  }
}

export async function executeRemoveItem(
  item: ProxyPoolItem,
  options?: { resetUpdateProxy?: boolean },
): Promise<boolean> {
  if (!canRemoveItem(item)) {
    toast(readonlyHint(item, clashProviderLabel()), 'err')
    return false
  }
  const bridge = wb().workbuddyDesktop
  if (typeof bridge?.removeProxyPoolItem !== 'function') return false
  const pending = new Set(state.pending)
  pending.add(item.id)
  patch({ pending })
  try {
    const data = await bridge.removeProxyPoolItem(item.id, options)
    accept(data)
    if (data?.updateProxyReset && data.updateProxyResetSaved === false) {
      toast(t('已删除「{name}」；更新出网线路已切回默认线路，但写入磁盘失败', { name: itemName(item) }), 'err')
    } else if (data?.updateProxyReset) {
      toast(t('已删除「{name}」，更新出网线路已恢复为默认线路', { name: itemName(item) }))
    } else if (isSubscriptionItem(item)) {
      toast(t('已从本地列表移除「{name}」（不影响订阅；页头可恢复）', { name: itemName(item) }))
    } else {
      toast(t('已删除「{name}」', { name: itemName(item) }))
    }
    return true
  } catch (error) {
    toast(t('删除失败：{reason}', { reason: errorMessage(error) }), 'err')
    return false
  } finally {
    const next = new Set(state.pending)
    next.delete(item.id)
    patch({ pending: next })
  }
}

/* ─── 单条删除（确认框 + 走上面那条通道）───────── */

/**
 * 删除一条（行内删除按钮）。确认框把「几个账号在用」「用于哪些线路」说清楚 ——
 * 只说「删除代理」用户没法判断代价。
 *
 * 真正的写走 `executeRemoveItem`：只读判定、在途禁用、`updateProxyReset` 的
 * 播报都在那边，这里只负责问一句。
 */
export async function removeItem(item: ProxyPoolItem): Promise<void> {
  const bridge = wb().workbuddyDesktop
  if (typeof bridge?.removeProxyPoolItem !== 'function') return
  // 只读镜像不放行，孤儿订阅节点例外（后端同样按这个口径路由，见 pool_remove）
  if (!isWritablePoolItem(item)) {
    toast(readonlyHint(item, clashProviderLabel()), 'err')
    return
  }
  const used = item.usedBy || []
  const usedHtml = used.length
    ? `<p style="margin-top:6px">${t('有 <strong>{n}</strong> 个账号正在使用它（{names}）—— 删除后这些账号会回退直连。', {
        n: used.length,
        names: used.map(entry => escapeHtml(String(entry.name || entry.id || ''))).join(t('、')),
      })}</p>`
    : ''
  const services = proxyServiceLabels(item, t)
  const serviceHtml = services.length
    ? `<p style="margin-top:6px">${t('此代理用于{services}；删除后这些线路将不可用，不会自动回退直连。', { services: services.map(escapeHtml).join(t('、')) })}</p>`
    : ''
  const ok = await wb().wbConfirm?.ask?.({
    title: t('删除代理'),
    html: t('确定删除「<strong>{name}</strong>」？{used}', {
      name: escapeHtml(itemName(item)),
      used: usedHtml + serviceHtml,
    }),
    okText: t('删除'),
    okClass: 'danger',
  })
  if (!ok) return
  await executeRemoveItem(item)
}

/* ─── 批量 ───────────────────────────────────── */

/**
 * 批量测速的并发度。
 *
 * 内核 delay 接口本身能同时跑几十条（Clash Verge 就是一次性全发），限到 8
 * 只为别把控制器和同一出口挤成一团；比串行快一个数量级已经足够。
 */
const TEST_CONCURRENCY = 8

/**
 * 批量删除时 UI 的最小刷新间隔（毫秒）。
 *
 * 删除本身**必须串行**：每条都整份重写池（kv 一个键），并发写会互相覆盖，
 * 后一条的读发生在先一条写之前时，先一条的删除就被吞掉了（丢更新）。
 * 但「串行删除」不等于「串行刷新界面」—— 218 条如果每条都 accept 一次整份
 * payload，就是 218 次整表重渲染，主线程被占满，用户看着就是卡死。
 *
 * 120ms 是「进度条看起来是连续的」与「别把主线程占住」之间的折中：
 * 218 条最多刷几十次，而不是两百多次。
 */
const REMOVE_PAINT_MS = 120

/**
 * 把一条测试结果合进本地条目。
 *
 * 并发批量**不能**走 `accept({ items })`：那条路会用响应里的整份 items 覆盖
 * 本地列表，而并发返回是无序的 —— 后回来的旧快照会把先回来的新结果盖掉
 * （表现就是"测完还有一片未测"）。这里只替换这一条的 `lastTest`。
 */
function mergeLastTest(id: string, lastTest: ProxyTestResult['lastTest']): void {
  if (!lastTest) return
  const current = state.data
  if (!current?.items?.length) return
  let hit = false
  const next = current.items.map(item => {
    if (item.id !== id) return item
    hit = true
    return { ...item, lastTest }
  })
  if (hit) patch({ data: { ...current, items: next } })
}

/**
 * 跑一批测试并汇总。传入的目标已被调用方定好（勾选集 / 当前可见集），
 * 这里只管**并发**跑完 + 进度 + 汇总，两个入口共用同一条语义。
 */
async function runBatchTest(targets: ProxyPoolItem[], summaryKey: 'batch' | 'all'): Promise<void> {
  const bridge = wb().workbuddyDesktop
  if (typeof bridge?.testProxyPoolItem !== 'function') {
    toast(t('当前环境不支持代理测试（桥接方法缺失）'), 'err')
    return
  }
  if (state.batchBusy || state.testing) {
    /* 静默 return 是「点了没反应」最典型的来源：上一轮还在跑时再点一次，界面
       什么都不说，用户会以为按钮坏了（2026-12-09 排查「测速后仍显示未检测」
       时就撞在这类无反馈分支上）。 */
    toast(t('正在测试中，等这一轮跑完再点'), 'err')
    return
  }
  if (!targets.length) {
    /* 同理：一键测速只测**当前筛选出的条目**，筛选到空集时（比如搜索框里还
       留着上一次的关键字）原来直接 return，看上去就是「一键测速不生效」。 */
    toast(t('当前筛选条件下没有可测试的节点'), 'err')
    return
  }
  const total = targets.length
  patch({ batchBusy: true, batchProgress: { done: 0, total }, batchKind: 'test' })
  let done = 0
  let ok = 0
  let failed = 0
  let saveError = ''
  const queue = [...targets]
  // 固定几条 worker 从队列里取：并发度恒定、进度单调，也不会一次把几百条
  // 请求堆到内核上
  const worker = async (): Promise<void> => {
    for (;;) {
      const item = queue.shift()
      if (!item) return
      try {
        const data = await bridge.testProxyPoolItem?.(item.id, true)
        if (data?.success) ok += 1
        else failed += 1
        if (data?.saveError && !saveError) saveError = data.saveError
        // 单条「测试」仍会回整份 items（它本来就要刷端口/状态），批量只合 lastTest
        if (data?.lastTest) mergeLastTest(item.id, data.lastTest)
        else if (data?.items) accept({ items: data.items })
      } catch {
        failed += 1
      } finally {
        done += 1
        patch({ batchProgress: { done, total } })
      }
    }
  }
  await Promise.all(Array.from({ length: Math.min(TEST_CONCURRENCY, total) }, worker))
  patch({ testing: null, batchBusy: false, batchProgress: null, batchKind: null })
  const summary = failed
    ? t('批量测试完成：{ok} 个可用、{failed} 个失败（共 {total} 个）', { ok, failed, total })
    : t('批量测试完成：{ok} 个可用（共 {total} 个）', { ok, total })
  toast(summaryKey === 'all' ? `⚡ ${summary}` : (failed ? summary : `✅ ${summary}`), failed ? 'err' : 'ok')
  if (saveError) toast(t('部分测试结果没能记下：{reason}', { reason: saveError }), 'err')
}

/** 批量测试：只测勾选的条目 */
export async function batchTest(): Promise<void> {
  await runBatchTest(items().filter(item => state.selected.has(item.id)), 'batch')
}

/**
 * 一键测速：测传入的整批（页面把当前筛选出的可见条目传进来）。
 * 与批量测试共用并发 + 进度 + 汇总，区别只在目标集合与汇总前缀。
 */
export async function testAll(ids: readonly string[]): Promise<void> {
  const byId = new Map(items().map(item => [item.id, item]))
  await runBatchTest(ids.map(id => byId.get(id)).filter((item): item is ProxyPoolItem => Boolean(item)), 'all')
}

/**
 * 按**给定条目**准备批量删除：过滤出可删的（Clash 同步的跳过），返回跳过数。
 *
 * 抽出来是为了让「批量删除（勾选）」与「清理失败节点（不勾选）」共用同一条
 * 删除链路 —— 判据在视图侧（`stateOf`），这里只负责可删性与互斥。
 */
export function prepareRemoveItems(picked: ProxyPoolItem[]): { deletable: ProxyPoolItem[]; skipped: number } | null {
  const bridge = wb().workbuddyDesktop
  if (typeof bridge?.removeProxyPoolItem !== 'function') return null
  // 与批量测试互斥（一条在测时删它，测试结果回来会报「条目不存在」）；
  // 行内启停 / 单条测试同理 —— 视图侧按钮也按同一组条件禁用
  if (state.batchBusy || state.testing) return null
  const deletable = picked.filter(canRemoveItem)
  const skipped = picked.length - deletable.length
  if (!deletable.length) {
    if (skipped) toast(t('选中的 {n} 条来自 Clash 同步，不能删除（请到客户端里删）', { n: skipped }), 'err')
    return null
  }
  return { deletable, skipped }
}

export function prepareBatchRemove(): { deletable: ProxyPoolItem[]; skipped: number } | null {
  return prepareRemoveItems(items().filter(item => state.selected.has(item.id)))
}

export async function executeBatchRemove(
  deletable: ProxyPoolItem[],
  skipped: number,
  options?: { resetUpdateProxy?: boolean },
): Promise<void> {
  const bridge = wb().workbuddyDesktop
  if (typeof bridge?.removeProxyPoolItem !== 'function') return
  if (state.batchBusy || state.testing || !deletable.length) return
  const total = deletable.length
  patch({ batchBusy: true, batchProgress: { done: 0, total }, batchKind: 'remove' })
  let done = 0
  let failed = 0
  let firstError = ''
  let updateProxyReset = false
  let updateProxyResetSaveFailed = false
  /* 每条都 `accept()` 是几百次整表重渲染（每次 payload 都是整份几千条），
     主线程会被占满 —— 弹窗虽然关了，界面照样点不动，「后台运行」就只是句空话。
     改成按时间节流：进度与列表每 `REMOVE_PAINT_MS` 最多刷一次，收尾强刷终态。
     计数（`done` / `failed`）不参与节流，汇总数字永远是准的。 */
  let lastPaint = 0
  let pendingData: ProxyPoolPayload | null = null
  const paint = (force = false): void => {
    const now = Date.now()
    if (!force && now - lastPaint < REMOVE_PAINT_MS) return
    lastPaint = now
    // 先合列表再报进度：`accept` 会裁掉已删条目的勾选，进度条与行数因此同步
    if (pendingData) {
      accept(pendingData)
      pendingData = null
    }
    patch({ batchProgress: { done, total } })
  }
  for (const item of deletable) {
    try {
      const data = await bridge.removeProxyPoolItem(item.id, options)
      done += 1
      if (data) pendingData = data
      if (data?.updateProxyReset) {
        updateProxyReset = true
        if (data.updateProxyResetSaved === false) updateProxyResetSaveFailed = true
      }
    } catch (error) {
      failed += 1
      if (!firstError) firstError = errorMessage(error)
    }
    paint()
  }
  paint(true)
  patch({ batchBusy: false, batchProgress: null, batchKind: null })
  const parts = [t('已删除 {n} 个代理', { n: done })]
  if (updateProxyReset) parts.push(t('更新出网线路已恢复为默认线路'))
  if (skipped) parts.push(t('跳过 {n} 个（同步只读条目）', { n: skipped }))
  if (failed) parts.push(t('失败 {n} 个（{reason}）', { n: failed, reason: firstError }))
  toast(failed ? parts.join(t('，')) : `✅ ${parts.join(t('，'))}`, failed ? 'err' : 'ok')
  if (updateProxyResetSaveFailed) {
    toast(t('更新出网线路已切回默认线路，但写入磁盘失败（重启后会恢复原线路）'), 'err')
  }
}

/**
 * 批量删除（批量条上的按钮）：先问一句，再走 `prepareBatchRemove` /
 * `executeBatchRemove`。
 *
 * 逐条而不是并发：每条删除都会整份重写池（kv 一个键），并发写会互相覆盖 ——
 * 后一条的读发生在先一条写之前时，先一条的删除就被吞掉了（丢更新）。
 */
export async function batchRemove(): Promise<void> {
  const bridge = wb().workbuddyDesktop
  if (typeof bridge?.removeProxyPoolItem !== 'function') return
  const plan = prepareBatchRemove()
  if (!plan) return
  const { deletable, skipped } = plan
  const names = deletable.slice(0, 8).map(item => escapeHtml(itemName(item))).join(t('、'))
  const namesText = deletable.length > 8
    ? t('{names} 等 {n} 条', { names, n: deletable.length })
    : names
  const usedCount = deletable.filter(item => (item.usedBy || []).length).length
  const usedHtml = usedCount
    ? `<p style="margin-top:6px">${t('其中 <strong>{n}</strong> 条正被账号使用 —— 删除后那些账号会回退直连。', { n: usedCount })}</p>`
    : ''
  const services = [...new Set(deletable.flatMap(item => proxyServiceLabels(item, t)))]
  const serviceHtml = services.length
    ? `<p style="margin-top:6px">${t('选中的代理用于{services}；删除后这些线路将不可用，不会自动回退直连。', { services: services.map(escapeHtml).join(t('、')) })}</p>`
    : ''
  const skipHtml = skipped
    ? `<p style="margin-top:6px">${t('另有 {n} 条是同步来的只读条目（Clash / 订阅），将跳过。', { n: skipped })}</p>`
    : ''
  const ok = await wb().wbConfirm?.ask?.({
    title: t('批量删除代理'),
    html: `${t('确定删除选中的 <strong>{n}</strong> 个代理？', { n: deletable.length })}<p style="margin-top:6px">${namesText}</p>${usedHtml}${serviceHtml}${skipHtml}`,
    okText: t('删除'),
    okClass: 'danger',
  })
  if (!ok) return
  await executeBatchRemove(deletable, skipped)
}

/** 新建 / 编辑提交（表单已在弹窗里校验过形状） */
export async function saveItem(
  editing: ProxyPoolItem | null,
  payload: Record<string, unknown>,
): Promise<ProxyPoolPayload | null | undefined> {
  const bridge = wb().workbuddyDesktop
  const body = editing ? { ...payload, id: editing.id } : payload
  const data = editing
    ? await bridge?.updateProxyPoolItem?.(body)
    : await bridge?.createProxyPoolItem?.(body)
  if (!data || !Array.isArray(data.items)) throw new Error(t('代理列表响应异常'))
  accept(data)
  return data
}

/* ─── 代理设置（设置弹窗）────────────────────── */

/** 读代理设置（设置弹窗打开时调一次；拿不到返回 null，弹窗显示读取失败） */
export async function loadSettings(): Promise<ProxySettings | null> {
  const bridge = wb().workbuddyDesktop
  if (typeof bridge?.getProxySettings !== 'function') {
    throw new Error(t('当前环境不支持代理设置（桥接方法缺失）'))
  }
  const data = await bridge.getProxySettings()
  if (!data || typeof data !== 'object') {
    throw new Error(t('代理设置响应异常'))
  }
  return data
}

export async function saveSettings(payload: {
  testUrl: string
  /** 只提交改动的字段也行（后端按键合并，缺的取存量） */
  autoTestAfterSync?: boolean
}): Promise<ProxySettings> {
  const bridge = wb().workbuddyDesktop
  if (typeof bridge?.saveProxySettings !== 'function') {
    throw new Error(t('当前环境不支持代理设置（桥接方法缺失）'))
  }
  const data = await bridge.saveProxySettings(payload)
  if (!data || typeof data !== 'object') {
    throw new Error(t('代理设置响应异常'))
  }
  return data
}
