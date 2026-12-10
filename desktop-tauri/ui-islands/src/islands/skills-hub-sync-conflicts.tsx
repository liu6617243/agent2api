import * as React from 'react'
import { Badge, Button } from '@ui'
import { t } from '../i18n'
import * as m from './memory-api'
import { Empty, Panel, Section, errorText, num, timeText, toast, useLoad } from './skills-hub-shared'

/**
 * 技能仓库 · 跨设备同步冲突（`sync_conflict WHERE module='skills'`）。
 *
 * ── 为什么这块从 WebDAV 同步页搬到这里（2026-12-10）───────────
 * 用户原话：「同步后技能的冲突不应在 webdav 同步界面，应该在技能仓库」。
 * 判断是对的，而且理由不只是「看起来更顺」：
 *
 *   * **裁决要看的上下文在技能仓库里**。一条冲突的 `path` 是
 *     `渠道/技能名/SKILL.md`，判「保留哪边」得知道那个技能是什么、本机装在哪、
 *     上游有没有改动。这些信息全在技能仓库页，WebDAV 页一条都没有 —— 那里
 *     只有哈希和路径，用户等于在对着一串十六进制做决定。
 *   * **同步页的职责是「配通道」**，不是「处理数据」。同一页里既有服务器地址
 *     密码、又有逐文件裁决，读的人分不清「这一页是我的同步设置，还是待办」。
 *   * WebDAV 页那张卡把四个模块混在一起列（技能 312 + 记忆 0 + 用量 0 + 号池 0），
 *     而技能占 99% —— 一栏里 312 条技能冲突和 0 条记忆冲突并排，数字完全是
 *     技能一家撑起来的，却挂在「四模块共用」的标题下。
 *
 * ── 为什么和「同名不同内容」分两张卡，不并成一张列表 ──────────
 * 两者语义完全不同，裁决动作也不同：
 *
 * | 项 | 数据源 | 问题的意思 | 动作 |
 * |---|---|---|---|
 * | 本页「同步冲突」 | `sync_conflict` 表 | **两台机器**各改了一份同一个文件 | 保留本地 / 保留远端 / 忽略 |
 * | 去重页「同名不同内容」 | `skills_hub` 扫本机磁盘 | **这台机器上**有两份同名技能 | 保留中央版 / 保留工具版 / 双保留 |
 *
 * 并成一张表会让人以为「保留本地」也能解决本机的同名重复 —— 那个动作只往
 * 基线里写一侧的哈希，磁盘上那两份内容一份都不会动。数字合并更是灾难：
 * 截图里同步页说 312 条、去重页说 0 条，用户第一反应是「哪个坏了」，其实
 * 两边数的是两件事，从来就不该相等。
 *
 * ── 为什么「忽略」不是「删除」 ───────────────────────────────
 * 冲突队列是**提醒**，不是任务清单。忽略只是把这条的 `status` 从 `pending`
 * 改成 `resolved`（`resolution='ignore'`），下一轮同步时那条路径照旧参与三方
 * 比对 —— 它不是永久黑名单（永久跳过名单是另一张表，在同步页的「跳过」里）。
 */

type Props = {
  /** 裁决或刷新后通知外层重算统计（仪表盘的「需要你裁决」数字会变）。 */
  onChanged: () => void
  /** 每次切入本页 +1：保活后首次挂载的数据会一直是上次的快照。 */
  enterKey: number
}

function SkillsSyncConflicts({ onChanged, enterKey }: Props): React.ReactElement {
  // 只要 `skills`：技能仓库页不该看到记忆中枢的日志冲突 —— 它连「保留本地」
  // 该写进哪个目录都不知道。过滤在后端（见 `loadSyncConflicts` 的注释），
  // 前端取全量再筛会被 `LIMIT 200` 静默截断。
  const conflicts = useLoad(() => m.loadSyncConflicts('skills'), [enterKey], { refreshOnEnter: true })
  const [busy, setBusy] = React.useState('')

  const act = async (id: number, resolution: 'local' | 'remote' | 'ignore') => {
    setBusy(`c${id}`)
    try {
      await m.resolveSyncConflict(id, resolution, 'skills')
      conflicts.reload()
      onChanged()
    } catch (error) {
      toast(t('裁决失败：{error}', { error: errorText(error) }), 'err')
    } finally {
      setBusy('')
    }
  }

  // 后端把待裁决排在前面但**没有过滤掉已裁决的**（那张表是历史留痕）。
  // 这一栏说的是「要你处理的」，所以必须按 status 过一遍 —— 否则点完
  // 「保留本地」，那一条还挂在原位，用户会以为没生效、再点一次。
  const rows = (conflicts.data?.conflicts ?? []).filter(row => row.status === 'pending')
  // 报数用后端总数：`conflict_list(200)` 截断到 200，用行数报会在第 201 条起
  // 永久少报，且没有任何提示。
  const total = conflicts.data?.count ?? rows.length

  return (
    <Section
      title={t('同步冲突（{n}）', { n: num(total) })}
      hint={
        t('两台设备各改过同一个文件、内容不同时进这个队列 —— 程序不自动挑边，因为挑错一侧就丢掉另一侧的工作。') +
        (total > rows.length
          ? t(' 只列最近 {shown} 条，其余请先在同步页跑一轮（按路径去重后大部分会合并）。', { shown: num(rows.length) })
          : '')
      }
      action={
        <Button
          type='button'
          size='sm'
          variant='ghost'
          disabled={conflicts.loading}
          onClick={conflicts.reload}
        >
          {t('刷新')}
        </Button>
      }
    >
      {conflicts.error ? (
        <Panel loading={false} error={conflicts.error} onRetry={conflicts.reload}>{null}</Panel>
      ) : conflicts.loading && !conflicts.data ? (
        <Panel loading error=''>{null}</Panel>
      ) : rows.length === 0 ? (
        <Empty>{t('没有待裁决的同步冲突。两台设备改过同一批技能时会出现在这里。')}</Empty>
      ) : (
        <div className='sk-conflict-list'>
          {rows.map(row => (
            <div key={row.id} className='sk-conflict'>
              <div className='sk-conflict-head'>
                <span className='sk-conflict-title'>
                  <Badge variant='warning' shape='tag'>{t('两边都改过')}</Badge>
                  <span className='sk-conflict-path' title={row.path}>{row.path}</span>
                </span>
                <span className='sk-row-actions'>
                  <span className='sk-muted'>{t('来自 {device}', { device: row.device })}</span>
                  <span className='sk-muted'>{timeText(row.createdAt)}</span>
                </span>
              </div>

              {/* `detail` 是后端写进来的原因（「本地已删、远端改了」这类）。它本身
                  就是一句中文，按「中文即键」的规矩过一遍 `t()`：词典里有就翻译、
                  没有就原样显示 —— 它恰恰是用户判断「该留哪边」的唯一依据。 */}
              {row.detail ? <div className='sk-conflict-detail'>{t(row.detail)}</div> : null}

              {/* 三侧哈希。`null` = 这一侧**没有这个文件**（删了），必须显示成
                  「已删除」而不是「—」：用户要选的正是「删除还是改动说了算」。 */}
              <div className='sk-conflict-hashes'>
                <span>{t('本地')} <code>{row.localHash?.slice(0, 12) ?? t('已删除')}</code></span>
                <span>{t('远端')} <code>{row.remoteHash?.slice(0, 12) ?? t('已删除')}</code></span>
                <span>{t('基线')} <code>{row.baseHash?.slice(0, 12) ?? '—'}</code></span>
                {/* 体积只在远端有文件时才有意义：0 是「没有」，不是「0 字节文件」。 */}
                {row.remoteHash && row.remoteSize ? (
                  <span>{t('远端体积')} <code>{row.remoteSize}</code></span>
                ) : null}
              </div>

              <div className='sk-conflict-actions'>
                <Button
                  type='button'
                  size='sm'
                  variant='outline'
                  disabled={busy === `c${row.id}`}
                  onClick={() => void act(row.id, 'local')}
                >
                  {t('保留本地')}
                </Button>
                <Button
                  type='button'
                  size='sm'
                  variant='outline'
                  disabled={busy === `c${row.id}`}
                  onClick={() => void act(row.id, 'remote')}
                >
                  {t('保留远端（覆盖本地）')}
                </Button>
                <Button
                  type='button'
                  size='sm'
                  variant='ghost'
                  disabled={busy === `c${row.id}`}
                  onClick={() => void act(row.id, 'ignore')}
                >
                  {t('忽略（这条不再提示，照常同步）')}
                </Button>
              </div>
            </div>
          ))}
        </div>
      )}
    </Section>
  )
}

export { SkillsSyncConflicts }
