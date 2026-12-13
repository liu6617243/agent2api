import * as React from 'react'
import { Badge, Button, MetricCard, MetricGrid, MetricLabel, MetricValue, Tooltip, TooltipArrow, TooltipContent, TooltipProvider, TooltipTrigger, confirmDialog } from '@ui'
import { t } from '../i18n'
import * as s from './skills-hub-api'
import { Empty, Panel, Section, ago, errorText, num, sizeText, toast, useLoad } from './skills-hub-shared'

/**
 * 技能仓库 · 收纳。
 *
 * ── 这一页的形态是「预览 → 确认 → 结果」而不是一个「收纳」按钮 ──
 * 收纳会改用户的磁盘：把渠道目录里的副本收进中央、把目录原位换成指向中央的
 * 链接、把旧副本备份进回收站。一个按钮点下去就动几十个目录，用户连它要做什么
 * 都不知道 —— 这种「点一下看看」的代价太高。所以拆成两步：先给出**这一轮会做
 * 什么**的完整清单（一行不动），用户看清楚了再确认。
 *
 * ── 为什么执行后要显示 `manifestDiff` ───────────────────────
 * 三张统计卡说的是「几件事」，`diff` 说的是「哪些文件」。用户核对的是后者：
 * 「`+ mount taste @ ~/.codex/skills → skills/taste`」这种一行，能直接被拿去
 * 和自己的目录结构对一遍。统计卡只用来判断「要不要往下看」。
 *
 * ── 为什么报告要能翻历史 ────────────────────────────────────
 * 收纳是**可回看**的操作：出错时第一个问题是「上一次收纳到底动了什么」。
 * 每次收纳都落一份 Markdown（`reports/sync-<ts>.md`，文件名沿用旧格式以免读不到历史），这一页给最近几条入口。
 */

type Props = { onChanged: () => void; onGo: (tab: 'dedup') => void }

/** 收纳中心表格的一行（动作行或冲突行）。 */
type SyncRow = {
  key: string
  skill: string
  detail: string
  kind: string
  conflictId: string
  /** 原始技能名（不含 `@ 工具` 后缀）。判断「中央有没有」要用它，不能用展示名。 */
  rawSkill: string
}

function SyncTab({ onChanged, onGo }: Props): React.ReactElement {
  const preview = useLoad(() => s.loadPreview(), [], { refreshOnEnter: true })
  const reports = useLoad(() => s.loadReports(12), [])
  const [running, setRunning] = React.useState<'' | 'adopt' | 'publish'>('')
  const [result, setResult] = React.useState<s.SyncResult | null>(null)
  const [reportFile, setReportFile] = React.useState('')
  const [reportBody, setReportBody] = React.useState('')
  const [reportError, setReportError] = React.useState('')
  /** 正在纳管的技能名（单条，避免同一行被连点）。 */
  const [adopting, setAdopting] = React.useState('')

  // 收纳与分发是**两个方向**，必须能分开执行（2026-12-12 用户原话：「分开显示
  // 有啥意义啊？分开就是为了让我可以选择是只做收纳还是只做分发」）。原先一颗
  // 按钮 `runSync()` 跑全量 —— 想只收 1 个进中央，顺带把 110 个技能全铺到各工具
  // 目录，这不是用户点的。现在两颗按钮各带一个 scope，`?scope=` 传给后端过滤。
  const run = async (scope: 'adopt' | 'publish') => {
    // 执行前按方向说清影响面。收纳会动几十个目录；分发会一次性创建上百条挂载，
    // 更要说清「这次不做收纳」。两种都声明「覆盖/删除先进回收站，可还原」。
    //
    // ⚠️ 孤儿目录**不单列**：它本来就算在 `counts.import` 里（同一批 import 动作，
    // 界面上「收进中央 1」与「待确认的孤儿目录 1」常是同一个技能）。两边都报
    // 会让用户以为要做 2 件事。
    const planCounts = preview.data?.counts ?? {}
    const confirmed = scope === 'adopt'
      ? await confirmDialog(
          t('只执行收纳吗？\n收进中央 {i} 个 · 改为共用 {r} 处 · {c} 条冲突进入人工裁决。\n分发到工具的 {p} 处这次不做。\n所有覆盖/删除先进入回收站，可还原。', {
            i: planCounts.import ?? 0,
            r: planCounts.replace ?? 0,
            c: planCounts.conflict ?? 0,
            p: planCounts.publish ?? 0,
          }),
          { title: t('确认执行收纳'), confirmText: t('确认收纳') },
        )
      : await confirmDialog(
          t('只执行分发到工具吗？\n会把中央已有的技能铺到 {p} 处缺它的工具目录，创建对应挂载。\n收纳方向的 {i} 个动作这次不做。\n所有覆盖/删除先进入回收站，可还原。', {
            // 用「实际能分发的条数」而不是计划里的全部 publish：后者含还没收进
            // 中央的新技能，后端会跳过它们，报大数字会让用户以为漏做了。
            p: publishRows.length,
            i: planCounts.import ?? 0,
          }),
          { title: t('确认执行分发'), confirmText: t('确认分发') },
        )
    if (!confirmed) return
    setRunning(scope)
    try {
      const outcome = await s.runSync(scope)
      setResult(outcome)
      const summary = outcome.summary
      toast(
        t('收进中央 {imported} · 挂载 {mounted} · 合并 {merged} · 冲突 {conflicts}', {
          imported: summary.imported,
          mounted: summary.mounted,
          merged: summary.merged,
          conflicts: summary.conflicts,
        }),
        summary.conflicts > 0 ? 'err' : 'ok',
      )
      preview.reload()
      reports.reload()
      onChanged()
    } catch (error) {
      toast(t('收纳失败：{error}', { error: String(error instanceof Error ? error.message : error) }), 'err')
    } finally {
      setRunning('')
    }
  }

  const openReport = async (file: string) => {
    setReportFile(file)
    setReportBody('')
    setReportError('')
    try {
      const payload = await s.loadReport(file)
      setReportBody(payload.body)
    } catch (error) {
      setReportError(String(error instanceof Error ? error.message : error))
    }
  }

  const plan = preview.data
  const counts = plan?.counts ?? {}
  // 「两边已经一致」的技能数。AgentHub 的同步中心会在统计卡下面显式说
  // 「另有 N 个技能两边已经一致，无需处理。」—— 这一句的作用是把「没有
  // 动作」和「页面坏了」区分开：214 个技能一致是正常的稳态，不是没东西可做。
  // 后端 `counts.skip` 就是这个数（plan 里 skip 动作 = 挂载已指向中央真身）。
  const skippedCount = counts.skip ?? 0

  // ── 表格行（对齐 AgentHub `syncer` 页的行构造）─────────────
  //
  // AgentHub 的同步中心把**动作行和冲突行放进同一张表**：
  //   - 动作行：技能名 = `mountName @ 工具名`，副标题 = note，徽章 = 动作类型
  //   - 冲突行：技能名 = 冲突标题，副标题 = detail，徽章 = 「需要你裁决」，
  //     右侧带一个「去裁决」按钮跳到去重页
  // 分两张表的话，用户得自己在两个地方数「一共几件事要办」。
  //
  // `skip` 动作不列表：它表示「两边已经一致」，上面那句提示条已经概括了，
  // 逐条列出来只会把真正要做的动作淹掉。
  const rows = React.useMemo(() => {
    const list: SyncRow[] = []
    for (const action of plan?.actions ?? []) {
      if (action.kind === 'skip') continue
      // 挂载行的技能名要带上工具：`skills/taste @ codex`，
      // 否则同名技能在多个工具下的挂载分不清是哪一条。
      const isMount = action.kind === 'mount'
      const label = isMount && action.tool
        ? `${action.mountName || action.skill} @ ${action.tool}`
        : action.skill
      // 后端把「原位转挂载」和「发布到工具」都记成 kind=mount，
      // 靠 replaceReal 区分（口径同 AgentHub 的 replaceReal ? mount : publish）。
      const kind = isMount && action.replaceReal === false ? 'publish' : action.kind
      list.push({
        key: `${action.kind}-${action.skill}-${action.tool}-${action.mountName}`,
        skill: label || '—',
        detail: action.note,
        kind,
        conflictId: '',
        rawSkill: action.skill,
      })
    }
    for (const conflict of plan?.conflicts ?? []) {
      list.push({
        key: `conflict-${conflict.id}`,
        skill: conflict.skill || conflict.title,
        detail: conflict.detail,
        kind: 'conflict',
        conflictId: conflict.id,
        rawSkill: conflict.skill || '',
      })
    }
    return list
  }, [plan])

  // 收纳与分发是**两个方向**，必须分开列。
  //
  // `import` / `mount(replaceReal)` 是「把工具目录里的东西收进中央」；`publish`
  // 是「把中央已有的铺到还没有它的工具目录」。后者在一次计划里可能有上百条
  // （109 个中央技能 × 没装过它们的工具），混进同一张「这次收纳会做什么」时，
  // 真正要收纳的那一两行会被整屏的「分发到工具」淹掉 —— 用户看到的是
  // 「明明是收纳页，怎么全是分发」。
  //
  // 2026-12-12 用户原话：「收纳界面又将收纳与分发到工具混合在一起，很混乱」。
  const adoptRows = React.useMemo(() => rows.filter(row => row.kind !== 'publish'), [rows])

  // 本轮要收进中央的技能名（`import` 行的 rawSkill）。
  //
  // 这些技能此刻**中央还没有**，所以「只分发」时不该把它们列进分发清单 ——
  // 后端 `Scope::Publish` 会把它们过滤掉（硬挂只会报「中央真身不存在」）。
  // 列表若不跟着过滤，用户会看到 110 行、点下去只成了 109 个，以为漏了。
  const importing = React.useMemo(
    () => new Set(rows.filter(row => row.kind === 'import').map(row => row.rawSkill)),
    [rows],
  )
  const publishRows = React.useMemo(
    () => rows.filter(row => row.kind === 'publish' && !importing.has(row.rawSkill)),
    [rows, importing],
  )
  // 计划里全部 publish 条数（含等收纳后才能分发的那些），用于「还有 N 个要先收纳」
  // 的提示；实际能分发的是 publishRows.length。
  const publishPlanned = (plan?.counts.publish ?? 0)
  const publishDeferred = Math.max(0, publishPlanned - publishRows.length)
  const modeText = plan?.mode === 'copy' ? t('复制模式') : t('Junction 共用模式')

  // ── 「纳管」单条执行（2026-12-13）─────────────────────────────
  //
  // 这一页要能**逐条办掉** `hubExtra`。不放进上面那张「这次收纳会做什么」
  // 的表里，是因为纳管不属于收纳动作：它只补台账、不动磁盘，与 `import` /
  // `mount` 完全两回事，混进去会让「这次收纳会做什么」的语义变糊。
  //
  // 纳完必须 `preview.reload()`：台账变了、`hubExtra` 少一条，不重扫的话
  // 用户点完按钮看到列表纹丝不动，会以为没生效（这正是仪表盘那条「点了纳管
  // 没反应」的同一个观感问题）。
  const adoptOne = async (name: string) => {
    setAdopting(name)
    try {
      await s.adoptSkill(name)
      toast(t('已纳入台账：{name}', { name }), 'ok')
      preview.reload()
      onChanged()
    } catch (error) {
      toast(t('纳入失败：{error}', { error: errorText(error) }), 'err')
    } finally {
      setAdopting('')
    }
  }

  return (
    <Panel loading={preview.loading} error={preview.error} onRetry={preview.reload}>
      <div className='sk-sync'>
        <MetricGrid>
          <MetricCard>
            <MetricLabel>
              <MetricHint text={t('工具目录里有、中央仓库还没有的技能')}>{t('收进中央')}</MetricHint>
            </MetricLabel>
            <MetricValue>{num(counts.import ?? 0)}</MetricValue>
          </MetricCard>
          <MetricCard>
            <MetricLabel>{t('挂载变更')}</MetricLabel>
            <MetricValue>{num((counts.replace ?? 0) + (counts.publish ?? 0))}</MetricValue>
            <div className='sk-metric-sub'>
              {t('改为共用 {r} 处 · 分发到工具 {p} 处', { r: num(counts.replace ?? 0), p: num(counts.publish ?? 0) })}
            </div>
          </MetricCard>
          <MetricCard>
            <MetricLabel>
              <MetricHint text={t('同名技能但内容不一样，选保留哪个')}>{t('需要你裁决')}</MetricHint>
            </MetricLabel>
            <MetricValue className={counts.conflict ? 'is-warn' : undefined}>{num(counts.conflict ?? 0)}</MetricValue>
          </MetricCard>
        </MetricGrid>

        {/* ── 「两边已经一致」的显式说明 ──
            没有这一句时，「这次收纳会做什么」下面是空的，用户分不清是稳态
            还是页面没加载出来。AgentHub 也有这一句（`另有 N 个技能两边已经
            一致，无需处理。`），数字来自同一份 plan 的 skip 计数。 */}
        {skippedCount > 0 ? (
          <p className='sk-sync-skip'>{t('另有 {n} 个技能两边已经一致，无需处理。', { n: num(skippedCount) })}</p>
        ) : null}

        <Section
          title={t('这次收纳会做什么')}
          hint={t('（{mode}）确认收纳前不会改任何文件。', { mode: modeText })}
          action={
            <span className='sk-row-actions'>
              <Button type='button' size='sm' variant='ghost' disabled={running !== ''} onClick={preview.reload}>
                {t('重新扫描')}
              </Button>
              <Button type='button' size='sm' variant='default' disabled={running !== ''} onClick={() => void run('adopt')}>
                {running === 'adopt' ? t('收纳中…') : t('确认收纳')}
              </Button>
            </span>
          }
        >
          {rows.length === 0 ? (
            // 空状态用圆形勾（AgentHub 的 `sk-empty-state`）：「一切就绪」和
            // 「没有内容」是两种不同的视觉，纯文字分不出来。
            <div className='sk-empty-state'>
              <span className='sk-empty-state-glyph' aria-hidden='true'>
                <svg viewBox='0 0 24 24' fill='none' stroke='currentColor' strokeWidth='2' strokeLinecap='round' strokeLinejoin='round'>
                  <circle cx='12' cy='12' r='9' />
                  <path d='M8 12.5l2.6 2.5L16 9.5' />
                </svg>
              </span>
              <span className='sk-empty-state-title'>{t('一切就绪，没有需要执行的动作')}</span>
            </div>
          ) : adoptRows.length === 0 ? (
            // 只剩分发动作时，这一格不能说「一切就绪」—— 下面的分发列表还有
            // 上百条要办。它只该陈述「收纳方向没有待办」。
            <Empty>{t('收纳方向没有待办：工具目录里的技能都已在中央')}</Empty>
          ) : (
            <SyncTable rows={adoptRows} onGo={onGo} />
          )}
        </Section>

        {/* ── 孤儿目录 ──────────────────────────────────────────────
            这一块与「这次收纳会做什么」的关系要说清，否则两处并存时用户会
            以为要做两件事（它本来就算在 `counts.import` 里，见 run() 上方注释）。
            但也不能笼统写「点确认收纳就会收走」：如果某个孤儿的树哈希与已有
            技能完全相同，它会被去重并进 `duplicates` 而不产生 import 动作 ——
            那种孤儿点下去确实什么都不会发生。所以逐行标状态，两种都如实说。 */}
        {plan && plan.orphans.length > 0 ? (
          <Section
            title={t('孤儿目录（{n}）', { n: num(plan.orphans.length) })}
            hint={t('工具目录里有、台账里没有的陌生目录。程序只标记、不会删除它们。')}
          >
            <div className='sk-table'>
              <div className='sk-table-head'>
                <span>{t('目录名')}</span>
                <span>{t('所在工具')}</span>
                <span>{t('会不会被收纳')}</span>
                <span>{t('最后修改')}</span>
              </div>
              {plan.orphans.map(item => {
                const willImport = importing.has(item.name)
                return (
                  <div key={`${item.tool}-${item.name}`} className='sk-table-row'>
                    <span className='sk-cell-name' title={item.dir}>
                      <span className='sk-cell-name-text'>{item.name}</span>
                      {/* 「删过又装回来」必须写出来：用户上一秒刚删掉它，
                          下一秒又看见同名的排队待收，不说清会觉得删除没生效。 */}
                      {item.revived
                        ? <span className='sk-tag-revived'>{t('先前删除过')}</span>
                        : null}
                    </span>
                    <span className='sk-cell-tool'>{item.tool}</span>
                    <span>{willImport
                      ? t('会：点「确认收纳」收进中央')
                      : t('不会：与已有技能内容相同，会并入重复项')}</span>
                    <span>{ago(item.mtimeMs)}</span>
                  </div>
                )
              })}
            </div>
          </Section>
        ) : null}

        {/* ── 分发到工具：另一个方向，单独成节、单独一颗按钮 ──
            不折进上面那张表（会淹没收纳行），也不默认收起（收起就等于把
            「分发会创建上百条挂载」这件事藏起来）。它与收纳是**两个独立的
            执行入口**：想只收纳就点上面的「确认收纳」，想只分发就点这里的
            「确认分发」，各自只动自己方向的动作（后端用 `?scope=` 过滤）。 */}
        {publishRows.length > 0 || publishDeferred > 0 ? (
          <Section
            title={t('分发到工具')}
            hint={
              <>
                {t('中央仓库已有、这些工具目录里还没有的技能；点「确认分发」会按（{mode}）铺到各工具目录，不与收纳混合执行。', { mode: modeText })}
                {publishDeferred > 0
                  ? ` ${t('另有 {n} 个新技能要先收纳进中央才能分发，这次不计入。', { n: num(publishDeferred) })}`
                  : null}
              </>
            }
            action={
              publishRows.length > 0 ? (
                <span className='sk-row-actions'>
                  <Button type='button' size='sm' variant='default' disabled={running !== ''} onClick={() => void run('publish')}>
                    {running === 'publish' ? t('分发中…') : t('确认分发')}
                  </Button>
                </span>
              ) : null
            }
          >
            {publishRows.length > 0 ? (
              <SyncTable rows={publishRows} onGo={onGo} />
            ) : (
              // 只剩「等收纳后才能分发」的技能：没有可点的动作，说明白就行，
              // 不要给一颗点了什么都不会发生的按钮。
              <Empty>{t('暂时没有可立即分发的技能：先把上面列出的技能收纳进中央。')}</Empty>
            )}
          </Section>
        ) : null}

        {/* ── 中央未登记：中央库里有目录、台账里没有记录 ────────────
            ── 为什么这块必须有（2026-12-13 用户报障）─────────────────
            用户原话：「我删除了一个技能，仪表盘页有提示，但是按提示去收纳页
            又什么也看不到」。

            根因不止一处，但最直接的就是**这一页原先根本不渲染 `plan.hubExtra`**
            （全文 grep 命中 0）。而仪表盘把 `hubExtra` 算进待办、`hubTodo()`
            给出的去处正是 `sync`（本页）—— 于是「卡片上写 1 项待办 → 点进来
            一片空白」。这正是本文件反复强调的那条判据的反例：**卡片上的数字
            必须等于点进去能逐条办掉的事**，数字算进来了、办事的地方却没画出来。

            形态与仪表盘那张卡对齐：一行一个技能名 + 一个「纳管」按钮。
            `isLink` 的条目不能纳管（后端 `plan::adopt` 会拒绝「这是链接不是
            真身」），所以那类只显示「悬空链接」说明、不给按钮。 */}
        {plan && plan.hubExtra.length > 0 ? (
          <Section
            title={t('中央未登记（{n}）', { n: num(plan.hubExtra.length) })}
            hint={t('中央库里已经有这个技能的真身，台账里却没有记录；点「纳管」只补登记，不动任何文件。')}
          >
            <div className='sk-table'>
              <div className='sk-table-head'>
                <span>{t('技能名')}</span>
                <span>{t('状态')}</span>
                <span />
              </div>
              {plan.hubExtra.map(item => (
                <div key={item.name} className='sk-table-row'>
                  <span className='sk-cell-name' title={item.path}>
                    <span className='sk-cell-name-text'>{item.name}</span>
                    {item.revived
                      ? <span className='sk-tag-revived'>{t('先前删除过')}</span>
                      : null}
                  </span>
                  <span>
                    {item.isLink
                      ? t('悬空链接，指向的真身已不在')
                      : item.revived
                        ? t('删掉之后又被写回中央，点「纳管」恢复登记')
                        : t('中央有目录，台账里没有记录')}
                  </span>
                  <span>
                    {item.isLink ? null : (
                      <Button
                        type='button'
                        size='sm'
                        variant='ghost'
                        disabled={adopting === item.name}
                        onClick={() => void adoptOne(item.name)}
                      >
                        {adopting === item.name ? t('纳管中…') : t('纳管')}
                      </Button>
                    )}
                  </span>
                </div>
              ))}
            </div>
          </Section>
        ) : null}

        {result ? (
          <Section
            title={result.scope === 'publish'
              ? t('本次分发结果')
              : result.scope === 'adopt' ? t('本次收纳结果') : t('本次执行结果')}
            hint={resolvedReportHint(result)}
            action={
              result.reportFile ? (
                <Button type='button' size='sm' variant='ghost' onClick={() => void openReport(result.reportFile)}>
                  {t('查看报告')}
                </Button>
              ) : null
            }
          >
            {result.manifestDiff.length === 0 ? (
              <Empty>{t('这一次没有改动任何文件')}</Empty>
            ) : (
              <pre className='sk-diff'>{result.manifestDiff.join('\n')}</pre>
            )}
          </Section>
        ) : null}

        {/* ── 收纳报告（对齐 AgentHub：折叠在页面底部，标题带份数）────────
            AgentHub 把报告收成一行「同步报告（N 份）」的折叠项（本项目叫「收纳报告」），
            默认收起 —— 报告是回看用的，不该在「要做什么」旁边占一屏。 */}
        <details className='sk-report-fold' open={Boolean(reportBody)}>
          <summary>
            <span>{t('收纳报告（{n} 份）', { n: num(reports.data?.items?.length ?? 0) })}</span>
          </summary>
          {reports.loading && !reports.data ? (
            <Empty>{t('正在读取…')}</Empty>
          ) : (reports.data?.items ?? []).length === 0 ? (
            <Empty>{t('还没收纳过')}</Empty>
          ) : (
            <ul className='sk-report-list'>
              {(reports.data?.items ?? []).map(row => (
                <li key={row.file}>
                  <button
                    type='button'
                    className={`sk-report-link${reportFile === row.file ? ' is-active' : ''}`}
                    onClick={() => void openReport(row.file)}
                  >
                    {row.file}
                  </button>
                  <span className='sk-muted'>{ago(row.mtimeMs)} · {sizeText(row.size)}</span>
                </li>
              ))}
            </ul>
          )}

          {reportError ? <div className='sk-inline-error'>{reportError}</div> : null}
          {reportBody ? <pre className='sk-report-body'>{reportBody}</pre> : null}
        </details>
      </div>
    </Panel>
  )
}

/**
 * 动作徽标。文案在模块加载期取译文 —— 若在这里写 `t(map[kind].label)`，
 * i18n 扫描器只看到变量查表，提取不到「收纳 / 挂载 / 跳过 / 异常」四条键。
 */
/**
 * 动作徽章（对齐 AgentHub `f` 映射表）。
 *
 * AgentHub 的 kind → 文案：
 *   import  → 收进中央
 *   mount   → 改为共用      （原位转挂载）
 *   publish → 分发到工具    （工具目录里没有，发布一份）
 *   conflict→ 需要你裁决
 *   error   → 异常
 *
 * Agent2API 的后端只有 import / mount / skip / error 四种 kind，
 * `mount` 靠 `replace_real` 区分「原位转挂载」和「发布到工具」，
 * 前端拿不到这个字段，所以由后端在 note 里带上、这里按 note 判定。
 */
const ACTION_LABEL: Record<string, { label: string; variant: 'brand' | 'success' | 'info' | 'warning' | 'outline' | 'destructive' }> = {
  import: { label: t('收进中央'), variant: 'brand' },
  mount: { label: t('改为共用'), variant: 'success' },
  publish: { label: t('分发到工具'), variant: 'info' },
  conflict: { label: t('需要你裁决'), variant: 'warning' },
  error: { label: t('异常'), variant: 'destructive' },
}

function ActionBadge({ kind }: { kind: string }): React.ReactElement {
  const hit = ACTION_LABEL[kind] ?? { label: kind, variant: 'outline' as const }
  return <Badge variant={hit.variant} shape='tag'>{hit.label}</Badge>
}

/**
 * 计划行表格。收纳与分发两个方向各用一份，样式与列宽完全一致 ——
 * 分成两个 `Section` 之后如果各写一遍 markup，两边的列宽迟早会漂。
 */
function SyncTable({ rows, onGo }: { rows: SyncRow[]; onGo: (tab: 'dedup') => void }): React.ReactElement {
  return (
    <div className='sk-table sk-table-sync'>
      <div className='sk-table-head'>
        <span>{t('技能')}</span>
        <span>{t('将做什么')}</span>
        <span />
      </div>
      {rows.map(row => (
        <div key={row.key} className='sk-table-row'>
          <span className='sk-cell-skill'>
            <span className='sk-cell-name' title={row.skill}>{row.skill}</span>
            {row.detail ? <span className='sk-cell-detail'>{row.detail}</span> : null}
          </span>
          <span><ActionBadge kind={row.kind} /></span>
          <span>
            {row.conflictId ? (
              <Button type='button' size='sm' variant='ghost' onClick={() => onGo('dedup')}>
                {t('去裁决')}
              </Button>
            ) : null}
          </span>
        </div>
      ))}
    </div>
  )
}

/**
 * 指标卡标题上的 ⓘ 说明。
 *
 * AgentHub 的「收进中央」和「需要你裁决」两张卡，解释文字是挂在标题旁的
 * 问号气泡里，不是常驻副标题 —— 副标题位留给了真正需要一直可见的
 * 「改为共用 X 处 · 分发到工具 Y 处」（挂载变更卡）。
 */
function MetricHint({ text, children }: { text: string; children: React.ReactNode }): React.ReactElement {
  return (
    <span className='sk-metric-label-with-hint'>
      <span>{children}</span>
      <TooltipProvider delay={0}>
        <Tooltip>
          <TooltipTrigger render={<span className='sk-metric-hint' tabIndex={0} aria-label={text} />}>?</TooltipTrigger>
          <TooltipContent>
            <TooltipArrow />
            <div>{text}</div>
          </TooltipContent>
        </Tooltip>
      </TooltipProvider>
    </span>
  )
}

function resolvedReportHint(result: s.SyncResult): string {
  const s2 = result.summary
  return t('收进中央 {i} · 挂载 {m} · 合并 {g} · 跳过 {k} · 冲突 {c} · 清回收站 {d}', {
    i: s2.imported,
    m: s2.mounted,
    g: s2.merged,
    k: s2.skipped,
    c: s2.conflicts,
    d: s2.cleaned,
  })
}

export { SyncTab }