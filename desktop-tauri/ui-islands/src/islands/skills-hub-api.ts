/**
 * 技能仓库 · 数据层（接口调用与类型）。
 *
 * ── 为什么单独一层 ──────────────────────────────────────────
 * 五个视图共用同一批数据（仪表盘 / 技能库 / 收纳 / 去重 / 配置），把 `api()`
 * 与字段名散在组件里，改一个字段要翻五处。这里收口：**接口形状只在这个文件里
 * 出现一次**，组件只认类型。
 *
 * ── 类型为什么必须与 Rust 那边逐字对齐 ──────────────────────
 * 这些类型是手写的（没有生成器），所以它们是一份**需要人工维护的契约**。
 * 每个形状后面标了它来自哪个 Rust 函数（`core::skills_hub::*`），改后端时
 * 按注释去对一眼，比在浏览器里猜「为什么这个字段是 undefined」快得多。
 *
 * ── 请求走哪个通道 ──────────────────────────────────────────
 * 与记忆中枢一致：桌面壳的 `api_request` command（`api()` 封装见
 * `plugins-shared.ts`）。网页端由壳自己带面板会话，浏览器直连时由网关的
 * protected 中间件挡 —— 这个模块的端点全部要求鉴权，它会动用户的磁盘。
 */

import { api } from './plugins-shared'

/* ─── 通用 ──────────────────────────────────────────────────── */

/** 体检结论：`bad` 必须处理（缺 SKILL.md / 缺 description），`warn` 可以不管。 */
export type Health = { level: string; text: string }

/** 一条挂载记录（台账 `skills.<name>.mounts[]`，经 `mount::verify` 补上实检字段）。 */
export type MountRecord = {
  tool: string
  name: string
  path: string
  type: string
  enabled: boolean
  /** 链接存在 且 指向中央真身 且 中央真身还在 */
  valid?: boolean
  /** 链接存在、目标是活技能目录、但不指向本机中央 —— 别的中枢在管，本程序不接管 */
  external?: boolean
  linkExists?: boolean
  pointsCentral?: boolean
  centralExists?: boolean
}

/** 一条来源：这个技能是从哪个渠道的哪个目录收进来的（`store::merge_sources`）。 */
export type SkillSource = {
  tool: string
  name?: string
  originalName?: string
  dir?: string
  firstSeen?: string
}

/* ─── 总览（`skills_hub::overview`）──────────────────────────── */

export type ToolRow = {
  id: string
  name: string
  builtin: boolean
  enabled: boolean
  dir: string | null
  candidatePaths: string[]
  skillCount: number
  mountCount: number
}

export type Overview = {
  hubDir: string
  skillsDir: string
  /**
   * 仓库根 = 技能真身目录的上一层。页头芯片显示它。
   *
   * 非共用时等于 `hubDir`（`skills/` 是它的子目录）；共用 AgentHub 真身时等于
   * `~/.agent_skills` —— 与 AgentHub 芯片显示的路径一致。不要拿 `hubDir` 顶替：
   * 共用时那个目录里没有技能。
   */
  repoRoot: string
  /** 台账里登记了几个技能 */
  manifestCount: number
  /** 中央真身目录里有几个（只数 `skills/` 下的真实目录，不含链接；没收纳过就是 0） */
  skillCount: number
  /** 本机可见的技能总数（扫描到的含链接挂载 + 台账），页头「N 个技能」用它 */
  visibleSkills: number
  /**
   * 参与去重收纳的**真实目录**份数（不含 system / link 行）。
   * 与 AgentHub 的 `scanned.skills.length` 同口径 —— junction 只算挂载，不算副本。
   */
  sourceCount: number
  /** 本轮扫描里被 L1 合并掉的冗余副本对数（= AgentHub 的 `l1Merged`） */
  l1Merged: number
  brokenMounts: number
  mountHealth: (MountRecord & { skill: string })[]
  pendingConflicts: ConflictItem[]
  /**
   * 跨设备同步冲突条数（`sync_conflict WHERE module='skills'`）。
   *
   * 与 `pendingConflicts`（本机扫盘的「同名不同内容 / 链接异常 / 疑似同一」）
   * 是**两件事**：一个讲「这台机器有两份」，一个讲「两台机器各改了一份」。
   * 分别显示、不合并成一个数 —— 合并之后用户看到「314 条冲突」，点进去发现
   * 第一张卡 2 条、第二张卡 312 条，根本对不上。
   *
   * 老后端没有这个字段（`undefined`），按 0 处理，不因此让整页报错。
   */
  syncConflicts?: number
  orphans: OrphanItem[]
  hubExtra: HubExtraItem[]
  tools: ToolRow[]
  recentReports: ReportRow[]
  counts: PlanCounts
  mode: string
  trash: number
}

export type PlanCounts = {
  import?: number
  replace?: number
  publish?: number
  skip?: number
  conflict?: number
  error?: number
}

/* ─── 技能库（`skills_hub::library`）────────────────────────── */

export type LibraryRow = {
  name: string
  /** 台账里有没有这一条 */
  inManifest: boolean
  /** `channel` 扫描到待收纳 / `hub` 已收纳 / `hub-extra` 中央未登记 / `system` 客户端自带 / `link` 外部链接技能 */
  origin: string
  skillName?: string | null
  description?: string
  version?: string
  treeHash?: string
  health?: Health[]
  mtimeMs?: number
  tool?: string | null
  dir?: string
  sources?: SkillSource[]
  mounts?: MountRecord[]
  isLink?: boolean
  /** `origin === 'link'` 时，链接指向的真身目录 */
  linkTarget?: string
}

export type Library = {
  items: LibraryRow[]
  total: number
  counts: PlanCounts
}

/* ─── 技能详情（`skills_hub::skill`）────────────────────────── */

export type SkillDetail = {
  name: string
  manifest: Record<string, unknown> | null
  inManifest: boolean
  dir: string
  centralExists?: boolean
  tool?: string | null
  description: string
  version: string
  treeHash: string
  health: Health[]
  skillMd: string
  body: string
  children: { name: string; dir: boolean; size: number }[]
  fileCount?: number
  mounts: MountRecord[]
}

/* ─── 冲突（`skills_hub::conflicts`）────────────────────────── */

export type ConflictKind = 'content' | 'diff-link' | 'norm' | 'missing' | string

export type ConflictItem = {
  id: string
  kind: ConflictKind
  /** 技能目录名 */
  skill?: string
  /** `norm` 类是归一后的键 */
  key?: string
  toolId?: string
  dir?: string
  title: string
  detail: string
  /** `norm` 类的左右两个名字 */
  a?: string
  b?: string
  /** 现场（`conflicts()` 才补，`preview` 里没有） */
  linkPath?: string
  linkTarget?: string
  centralPath?: string
  centralExists?: boolean
  toolExists?: boolean
  toolSkillMd?: string
  centralSkillMd?: string
}

export type ConflictView = {
  items: ConflictItem[]
  duplicates: DuplicateItem[]
  hints: { a: string; b: string; sim: number }[]
  conflictCount: number
}

export type DuplicateItem = {
  kept: { name: string; tool: string }
  removed: { name: string; tool: string }
  rule: string
  basis: string
}

export type OrphanItem = {
  name: string
  tool: string
  dir: string
  mtimeMs: number
  /**
   * 这个孤儿是「先前删掉、之后又被别的客户端装回来」的。
   *
   * 它照样进待收纳队列（`import_skill` 收纳时会顺手清墓碑），但界面上必须说
   * 清来由 —— 否则用户刚把它删掉，下一秒又看见同名的东西排队待收，会以为
   * 删除没生效。老后端没有这个字段，缺失按 `false` 处理。
   */
  revived?: boolean
}
export type HubExtraItem = {
  name: string
  path: string
  isLink: boolean
  size?: number
  /** 中央真身比墓碑更晚 = 删掉之后又被写回来了（判据见 `OrphanItem.revived`）。 */
  revived?: boolean
}

/* ─── 预览 / 执行（`plan::plan` / `plan::execute`）──────────── */

export type PlanAction = {
  kind: string
  skill: string
  tool: string
  note: string
  mountName: string
  dir: string
  /** 原位转挂载（true）还是发布到工具（false）。仅 kind === 'mount' 时有意义。 */
  replaceReal?: boolean
  sources: string[]
}

export type Plan = {
  mode: string
  actions: PlanAction[]
  counts: PlanCounts
  conflicts: ConflictItem[]
  conflictsStored: ConflictItem[]
  orphans: OrphanItem[]
  duplicates: DuplicateItem[]
  hints: { a: string; b: string; sim: number }[]
  targets: { id: string; name: string; dir: string; custom: boolean }[]
  mountHealth: (MountRecord & { skill: string })[]
  hubExtra: HubExtraItem[]
}

export type SyncResult = {
  summary: { imported: number; mounted: number; merged: number; skipped: number; conflicts: number; cleaned: number }
  imports: { skill: string; tool: string; dir: string; outcome?: string }[]
  merges: { skill: string; action: string }[]
  mounts: { skill: string; dir: string; action: string; outcome: string; message?: string | null }[]
  conflicts: ConflictItem[]
  manifestDiff: string[]
  reportFile: string
  mode: string
  /** 本次执行的范围：`adopt` 只收纳 / `publish` 只分发 / `all` 两者都做 */
  scope?: 'adopt' | 'publish' | 'all'
}

/* ─── 报告（`store::list_reports` / `store::read_report`）───── */

export type ReportRow = { file: string; mtimeMs: number; size: number }

/* ─── 配置（`tools::load_config` / `save_config`）───────────── */

export type HubConfig = {
  /** `junction`：建目录链接；`copy`：复制一份（链接建不起来时的兜底，需手动选） */
  mountMode: 'junction' | 'copy'
  /** 回收站保留天数 */
  trashDays: number
  /** L3 文本相似度提示（默认关：0.85 在「把 X 转成 Y」这类描述上误报率高） */
  l3Enabled: boolean
  l3Threshold: number
  /**
   * 中央仓库根目录（台账 / 回收站 / 报告）。空串 = 默认 `<数据目录>/skills-hub`。
   */
  hubDir: string
  /**
   * 技能真身目录。空串 = `<hubDir>/skills`。
   *
   * 可指到**现成的仓库**（典型：AgentHub 的 `~\.agent_skills\skills`）：
   * 两边共用同一批真身，谁都能往里新增技能，只有台账各管各的。
   */
  skillsDir: string
  /**
   * 实际生效的真身目录（只读，后端算出来的）。
   *
   * `skillsDir` 留空时后端会自动采用本机现成的带台账仓库，所以这个字段才是
   * 「现在到底在用哪一份」的答案 —— 输入框空白不代表没生效。
   */
  effectiveSkillsDir?: string
  /** 真身是否来自外部共用仓库（只读）。 */
  sharedDir?: boolean
  /** 只存用户改过的覆盖：`{ [toolId]: { enabled?, name?, paths?[] } }` */
  tools: Record<string, { enabled?: boolean; name?: string; paths?: string[] }>
  customDirs: string[]
  /** 每日自动巡检（后端 `skills_hub::schedule` 据此起调度） */
  schedule: {
    /** 每日全自动健康检测开关 */
    dailyCheck: boolean
    /** 执行时刻，`HH:MM` 24 小时制 */
    dailyCheckTime: string
    /** 巡检时顺手重建失效挂载 / 纳管无冲突孤儿 */
    dailyCheckAutoMount: boolean
    /**
     * 自动分发：中央库出现「台账未登记」的技能并稳定两拍后，自动纳管并挂载到各渠道。
     *
     * 它补的是「WebDAV 同步完不会自动挂载」那道缺口 —— 每日巡检管「修失效」，
     * 这条管「收新货」。默认开。
     */
    autoDispatch: boolean
    /** 自动分发的判定间隔（秒，5~600，默认 15） */
    autoDispatchInterval: number
  }
}

/* ─── 回收站（`skills_hub::trash`）─────────────────────────── */

export type TrashRow = {
  file: string
  name: string
  path: string
  mtimeMs: number
  size: number
  ageDays: number
  daysLeft: number
}

export type TrashView = { items: TrashRow[]; trashDays: number; dir: string }

/* ─── 每日检测（`skills_hub::daily_check_status`）───────────── */

export type DailyCheck = {
  ok: boolean
  checkedAt: number
  summary: string
  toolsHit: number
  toolsTotal: number
  channelDetails?: Array<{
    id: string
    name: string
    enabled: boolean
    hit: boolean
    dir: string | null
    skillCount: number
    brokenMounts: number
  }>
  brokenMounts: number
  repaired: number
  conflicts: number
  orphans: number
  hubExtra: number
}

export type ProbeRow = {
  suggestId: string
  name: string
  hitDirs: string[]
  skillCount: number
  firstDir: string
}

/** 本机现成的技能仓库（带 `manifest.json` 的那种），供「共用真身」一键填入。 */
export type RepoRow = {
  /** 路径比较键（去重用，不显示） */
  key: string
  /** 仓库根目录（`manifest.json` 所在层） */
  path: string
  /** 真身目录（`<path>/skills`），直接填进 `skillsDir` */
  skillsDir: string
  /** 真身目录里的技能数 */
  count: number
}

/* ─── 调用 ──────────────────────────────────────────────────── */

const BASE = '/api/skills-hub'

/**
 * 同一接口的并发请求合并成一次。
 *
 * ── 为什么要这一层 ──────────────────────────────────────────
 * 打开一页会同时发生几件事：壳侧拉 `overview` 算徽标、页签自己拉 `library`、
 * 两者又都要 `daily-check`。它们发出的时刻几乎相同，而服务端每个请求都要扫
 * 一遍磁盘 —— 同一份数据被算两三遍。
 *
 * 所以这里按「请求路径」把**进行中**的请求合并：后来的调用直接复用前一个
 * 的 Promise。请求一落地就把条目删掉，不会把结果缓存成「过时数据」—— 那是
 * 服务端缓存该管的事，前端只管「同时在飞的别重复发」。
 *
 * 键只用路径、不带方法，是因为这里只包装 GET（写请求绝不能合并，见下面
 * `loadConfig` 处的说明）。
 */
const inflight = new Map<string, Promise<unknown>>()

function once<T>(key: string, run: () => Promise<T>): Promise<T> {
  const hit = inflight.get(key)
  if (hit) return hit as Promise<T>
  const task = run().finally(() => { inflight.delete(key) })
  inflight.set(key, task)
  return task
}

export function loadOverview(): Promise<Overview> {
  return once(`${BASE}/overview`, () => api('GET', `${BASE}/overview`))
}

export function loadLibrary(): Promise<Library> {
  return once(`${BASE}/library`, () => api('GET', `${BASE}/library`))
}

export function loadSkill(name: string): Promise<SkillDetail> {
  return api('GET', `${BASE}/skill?name=${encodeURIComponent(name)}`)
}

export function loadConflicts(): Promise<ConflictView> {
  return once(`${BASE}/conflicts`, () => api('GET', `${BASE}/conflicts`))
}

export function loadPreview(): Promise<Plan> {
  return once(`${BASE}/preview`, () => api('GET', `${BASE}/preview`))
}

/**
 * 执行同步。
 *
 * `scope` 决定做哪一半 —— 与界面上「收纳」「分发到工具」两节对应：
 *   - `adopt`  ：只做收纳（收进中央 + 原位转挂载）
 *   - `publish`：只做分发（把中央已有的铺到缺它的工具）
 *   - `all`    ：两者都做（缺省，旧行为）
 */
export function runSync(scope: 'adopt' | 'publish' | 'all' = 'all'): Promise<SyncResult> {
  const query = scope === 'all' ? '' : `?scope=${scope}`
  return api('POST', `${BASE}/sync${query}`, {})
}

export function resolveConflict(id: string, choice: string): Promise<{ resolved: boolean; message: string }> {
  return api('POST', `${BASE}/resolve`, { id, choice })
}

/**
 * 只对**真正重且纯读**的接口去重，判断标准是「服务端要不要扫一遍磁盘」。
 *
 * 走 `plan()` 的四个（overview / library / conflicts / preview）每次都是一次
 * 全量扫描，页签切换时命中最狠，所以合并。而 `config` / `daily-check` /
 * `trash` / `tools` 这些是读 kv 与 `read_dir`，本来就便宜，更重要的是它们
 * **与写操作耦合**（保存后立刻 reload）：若写之前发出的那个 GET 还在飞，
 * 去重会把写前的旧值直接喂给写后的 reload —— 便宜的接口不值得换这个风险。
 */
export function loadConfig(): Promise<{ values: HubConfig }> {
  return api('GET', `${BASE}/config`)
}

export function saveConfig(patch: Partial<HubConfig>): Promise<{ values: HubConfig }> {
  return api('PUT', `${BASE}/config`, { values: patch })
}

export function resetConfig(keys?: string[]): Promise<{ values: HubConfig }> {
  const query = keys && keys.length ? `?keys=${encodeURIComponent(keys.join(','))}` : ''
  return api('POST', `${BASE}/config/reset${query}`, {})
}

export function loadTools(): Promise<{ items: ToolRow[] }> {
  return api('GET', `${BASE}/tools`)
}

export function loadProbe(): Promise<{ items: ProbeRow[] }> {
  return api('GET', `${BASE}/probe`)
}

/** 本机现成的技能仓库（带台账），配置页「一键填入真身目录」用。 */
export function loadRepos(): Promise<{ items: RepoRow[] }> {
  return api('GET', `${BASE}/repos`)
}

export function addCustomDir(path: string): Promise<{ values: HubConfig }> {
  return api('POST', `${BASE}/custom-dir`, { path })
}

export function removeCustomDir(path: string): Promise<{ values: HubConfig }> {
  return api('DELETE', `${BASE}/custom-dir`, { path })
}

export function loadDailyCheck(): Promise<{ last: DailyCheck | null }> {
  return api('GET', `${BASE}/daily-check`)
}

export function runDailyCheck(autoMount: boolean): Promise<DailyCheck> {
  return api('POST', `${BASE}/daily-check/run${autoMount ? '?autoMount=1' : ''}`, {})
}

export function repairMounts(): Promise<{ repaired: number; failed: RepairFailure[] }> {
  return api('POST', `${BASE}/repair`, {})
}

export function loadTrash(): Promise<TrashView> {
  return api('GET', `${BASE}/trash`)
}

export function restoreTrash(file: string): Promise<{ name: string }> {
  return api('POST', `${BASE}/trash/restore`, { file })
}

export function purgeTrash(): Promise<{ removed: number }> {
  return api('POST', `${BASE}/trash/purge`, {})
}

/** 清空回收站（全部，不看保留天数）。设置页「危险区」用。 */
export function emptyTrash(): Promise<{ removed: number }> {
  return api('POST', `${BASE}/trash/empty`, {})
}

export function adoptSkill(name: string): Promise<{ ok: boolean; action: string; name: string }> {
  return api('POST', `${BASE}/adopt`, { name })
}

export function removeSkill(name: string): Promise<{ name: string; trash: string; mounts: number; shared?: boolean }> {
  return api('POST', `${BASE}/remove`, { name })
}

export function toggleMount(name: string, tool: string, enabled: boolean): Promise<{ ok: boolean; enabled: boolean }> {
  return api('POST', `${BASE}/mount/toggle`, { name, tool, enabled })
}

/**
 * 新增挂载：把中央技能挂到一个还没挂过的渠道（详情页「挂到渠道」）。
 *
 * 与 `toggleMount` 的区别：toggle 只能切换台账里已有记录的开关，而这个技能在该
 * 渠道从没挂过时详情表格里根本没有那一行 —— 这个入口才真正建链接 + 补台账。
 * 返回 `toolName` 供界面直接显示渠道显示名，`action` 是后端 `mount` 的结果。
 */
export function addMount(name: string, tool: string): Promise<{
  ok: boolean
  name: string
  tool: string
  toolName: string
  path: string
  action: string
}> {
  return api('POST', `${BASE}/mount/add`, { name, tool })
}

/** 一条修复失败明细（`mount::repair` 的 failed 数组）。 */
export type RepairFailure = {
  skill: string
  path: string
  message: string
  tool?: string
}

/** 解除登记：只删台账记录，不动磁盘链接（用于其他中枢管理的链接位）。 */
export function unregisterMount(name: string, tool: string): Promise<{ ok: boolean; name: string; tool: string; message: string }> {
  return api('POST', `${BASE}/mount/unregister`, { name, tool })
}

/** 批量解除登记：清掉所有外部链接的台账记录（不动磁盘链接）。 */
export function unregisterAllMounts(): Promise<{ removed: number; items: { name: string; tool: string; path: string }[] }> {
  return api('POST', `${BASE}/mount/unregister-all`, {})
}

/**
 * 批量纳管：中央里所有未登记的真实目录一次收进台账。
 *
 * 当前没有页面调用它 —— §71 按 AgentHub 拆分后，「中央未登记」改成仪表盘逐条
 * 「纳管」（`adoptSkill`），不再提供跨类批处理。保留包装是因为后端路由
 * `/adopt-all` 仍在（脚本与将来的批量场景可用），且删掉它会让这条路由失去
 * 唯一的前端声明。
 */
export function adoptAllSkills(): Promise<{ adopted: number; names: string[]; skipped: { name: string; reason: string }[] }> {
  return api('POST', `${BASE}/adopt-all`, {})
}

/**
 * 一键处理：解除外部登记 + 重建真失效挂载 + 纳管中央未登记，一次做完。冲突与孤儿不在此列。
 * **仪表盘已不调用**（2026-11-28 按 AgentHub 去掉跨类「一键处理」总按钮：分类
 * 不同，动作也不该挤在一个按钮里）。现在走的是「失效挂载 → 卡上的一键修复」
 * +「外链 / 未登记 → 逐条动作」。包装保留原因同 `adoptAllSkills`。
 */
export function resolveAll(): Promise<{ unregistered: { removed: number }; repair: { repaired: number; failed: RepairFailure[] }; adopt: { adopted: number; skipped: { name: string; reason: string }[] }; message: string }> {
  return api('POST', `${BASE}/resolve-all`, {})
}

/**
 * 在文件管理器里打开仓库目录（仪表盘页头那个路径芯片）。
 *
 * `which` 只认 `root` / `skills` / `hub`，不收任意路径 —— 与后端
 * `skills_hub::reveal` 同一条理由：这个端点是「替用户起一个进程」，不能变成
 * 通用入口。`root` 是仓库根（芯片显示的就是它），`skills` 是真身目录本身。
 */
export function revealDir(
  which: 'root' | 'skills' | 'hub',
): Promise<{ which: string; opened: string }> {
  return api('POST', `${BASE}/reveal`, { which })
}

export function loadReports(limit = 20): Promise<{ items: ReportRow[] }> {
  return api('GET', `${BASE}/reports?limit=${limit}`)
}

export function loadReport(file: string): Promise<{ file: string; body: string }> {
  return api('GET', `${BASE}/report?file=${encodeURIComponent(file)}`)
}