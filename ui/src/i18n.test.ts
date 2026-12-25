import { afterEach, describe, expect, it } from 'vitest';
import i18n from './i18n';

describe('i18n', () => {
  afterEach(async () => { await i18n.changeLanguage('zh-CN'); });

  it('switches core navigation and privacy copy between Chinese and English', async () => {
    await i18n.changeLanguage('en');
    expect(i18n.t('本地用量总览')).toBe('Local usage overview');
    expect(i18n.t('匿名路径')).toBe('Anonymous paths');
    expect(i18n.t('平均 TPS')).toBe('Average TPS');
    expect(i18n.t('平均首字延迟')).toBe('Average TTFT');
    expect(i18n.t('有效样本：{{count}}', { count: 2 })).toBe('Valid samples: 2');
    expect(i18n.t('TPS = 已计时的输出 Token（含推理）÷ 对应请求的累计响应秒数，按时长加权。包含首字等待，排除可识别的工具执行和用户等待。')).toContain('including reasoning');
    expect(i18n.t('覆盖率按已计时输出占全部输出的比例计算。')).toContain('Coverage');
    expect(i18n.t('进行中轮次按最新日志估算活跃时长，结束后更新为正式计时。')).toContain('latest log event');
    expect(i18n.t('已扣除可识别的用户答复等待。')).toBe('Identifiable pauses for user answers are excluded.');
    await i18n.changeLanguage('zh-CN');
    expect(i18n.t('本地用量总览')).toBe('本地用量总览');
    expect(i18n.t('平均 TPS')).toBe('平均 TPS');
  });
});
