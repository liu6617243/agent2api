import * as React from 'react'
import { Button, MetricCard, MetricGrid, MetricLabel, MetricValue } from '@ui'
import { t } from '../i18n'
import * as m from './memory-api'
import { num, Section, stamp } from './memory-shared'

/** 存量治理的第一步：只读体检。没有清理按钮，也不隐式创建治理计划。 */
export function GovernancePanel(): React.ReactElement {
  const [report, setReport] = React.useState<m.GovernanceReport | null>(null)
  const [busy, setBusy] = React.useState(false)
  const [error, setError] = React.useState('')

  const run = async (): Promise<void> => {
    if (busy) return
    setBusy(true)
    setError('')
    try {
      setReport(await m.governanceReport())
    } catch (cause) {
      setError(cause instanceof Error ? cause.message : String(cause))
    } finally {
      setBusy(false)
    }
  }

  return (
    <Section
      title={t('存量记忆体检')}
      hint={t('只读报告：检查重复、工具回显噪声、90 天前短日志、待确认积压与证据异常；不自动归档或删除。')}
      action={(
        <Button type='button' size='sm' variant='outline' disabled={busy} onClick={() => void run()}>
          {busy ? t('体检中…') : report ? t('重新体检') : t('开始只读体检')}
        </Button>
      )}
    >
      {error ? <div className='mm-error'>{error}</div> : null}
      {report ? (
        <>
          <MetricGrid>
            <MetricCard><MetricLabel>{t('完全重复组')}</MetricLabel><MetricValue>{num(report.exactDuplicates.groups)}</MetricValue></MetricCard>
            <MetricCard><MetricLabel>{t('近似标题对')}</MetricLabel><MetricValue>{num(report.titleNearDuplicates.pairs)}</MetricValue></MetricCard>
            <MetricCard><MetricLabel>{t('噪声候选')}</MetricLabel><MetricValue>{num(report.noise.count)}</MetricValue></MetricCard>
            <MetricCard><MetricLabel>{t('冷存候选')}</MetricLabel><MetricValue>{num(report.coldCandidates.count)}</MetricValue></MetricCard>
            <MetricCard><MetricLabel>{t('待确认积压')}</MetricLabel><MetricValue>{num(report.pending.count)}</MetricValue></MetricCard>
            <MetricCard><MetricLabel>{t('异常证据引用')}</MetricLabel><MetricValue>{num(report.evidence.missing + report.evidence.inactive)}</MetricValue></MetricCard>
          </MetricGrid>
          <p className='mm-import-sub'>
            {t('扫描 {total} 条有效记忆 · {time}。重复与冷存只列候选，请先在「浏览」或「待确认」中核对。', {
              total: num(report.total),
              time: stamp(report.generatedAt),
            })}
          </p>
        </>
      ) : null}
    </Section>
  )
}
