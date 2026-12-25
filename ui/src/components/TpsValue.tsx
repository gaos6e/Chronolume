import { useTranslation } from 'react-i18next';
import { formatExact, formatTps } from '../lib/format';
import type { TpsTiming } from '../types';

function coverageLabel(fraction: number) {
  if (fraction > 0 && fraction < 0.001) return '<0.1%';
  if (fraction < 1 && fraction > 0.999) return '>99.9%';
  return `${Number((fraction * 100).toFixed(1))}%`;
}

export function TpsValue({ value, timing, description }: {
  value: number | null;
  timing?: TpsTiming;
  description: string;
}) {
  const { t } = useTranslation();
  const coverage = timing?.coverage == null ? null : t('覆盖 {{rate}}', { rate: coverageLabel(timing.coverage) });
  const estimate = timing?.estimatedCount
    ? t(timing.estimatedCount === timing.sampleCount ? '估算' : '含估算') : null;
  const details = timing && [
    t('计时输出 {{measured}} / {{total}} Token', {
      measured: formatExact(timing.measuredOutput), total: formatExact(timing.totalOutput),
    }),
    t('有效请求 {{samples}} 次，其中估算 {{estimates}} 次', {
      samples: formatExact(timing.sampleCount), estimates: formatExact(timing.estimatedCount),
    }),
    t('累计响应 {{seconds}} 秒', { seconds: (timing.durationMs / 1000).toFixed(3) }),
    timing.sampleCount === 0 && t('缺少可匹配的请求计时。'),
  ].filter(Boolean).join('\n');
  return <>
    <strong title={[description, details].filter(Boolean).join('\n')}>{formatTps(value)}</strong>
    {coverage && <small title={details}>{[coverage, estimate].filter(Boolean).join(' · ')}</small>}
  </>;
}
