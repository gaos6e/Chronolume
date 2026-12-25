import { useState } from 'react';
import { keepPreviousData, useMutation, useQuery, useQueryClient } from '@tanstack/react-query';
import { CircleDollarSign, CloudDownload, Save } from 'lucide-react';
import { useTranslation } from 'react-i18next';
import {
  applyPriceUpdate,
  deleteModelPrice,
  getModels,
  isTauriRuntime,
  listModelPrices,
  previewPriceUpdate,
  restoreBuiltinPrice,
  saveModelPrice,
} from '../../api';
import { TpsValue } from '../../components/TpsValue';
import { PageControls } from '../../components/PageControls';
import { QueryStatus } from '../../components/QueryStatus';
import { ActionFeedback } from '../../components/ActionFeedback';
import { Dialog } from '../../components/Dialog';
import { useListState } from '../../lib/useListState';
import { invalidateUsageData } from '../../lib/queries';
import { modelVendorLabel } from '../../lib/modelVendors';
import { formatCost, formatLatency, formatTokens } from '../../lib/format';
import { groupModelPrices, ModelPriceRow, pricingModelId } from './ModelPriceRow';
import type { ModelPriceInput, UsageFilters } from '../../types';

const EMPTY_PRICE: ModelPriceInput = {
  provider: 'openai', pricingId: '', displayName: '', inputPerMillionUsd: '',
  outputPerMillionUsd: '', cacheReadPerMillionUsd: '', cacheWritePerMillionUsd: undefined,
};
export function ModelsPage({ filters }: { filters: UsageFilters }) {
  const { t } = useTranslation();
  const tpsDescription = `${t('TPS = 已计时的输出 Token（含推理）÷ 对应请求的累计响应秒数，按时长加权。包含首字等待，排除可识别的工具执行和用户等待。')} ${t('覆盖率按已计时输出占全部输出的比例计算。')} ${t('模型显示当前筛选范围内的统计。')}`;
  const latencyDescription = t('平均首字延迟取原生计时样本的算术平均值。Antigravity 按模型生成请求取样。');
  const latencyTitle = (count: number) => `${latencyDescription} ${t('有效样本：{{count}}', { count })} ${t('模型显示当前筛选范围内的统计。')}`;
  const queryClient = useQueryClient();
  const [tab, setTab] = useState<'usage' | 'prices'>('usage');
  const [priceProvider, setPriceProvider] = useState('');
  const [priceSearch, setPriceSearch] = useState('');
  const list = useListState(filters, 'name');
  const [editing, setEditing] = useState<ModelPriceInput>();
  const [updatePreview, setUpdatePreview] = useState<Awaited<ReturnType<typeof previewPriceUpdate>>>();
  const request = { filters, search: list.querySearch, sort: list.sort, descending: list.descending, page: list.page, pageSize: 30 };
  const models = useQuery({ queryKey: ['models', request], queryFn: () => getModels(request), placeholderData: keepPreviousData });
  const hydrogenId = 'gemini-4-hydrogen';
  const hasHydrogen = models.data?.items.some((model) => model.model === hydrogenId) ?? false;
  const prices = useQuery({ queryKey: ['model-prices'], queryFn: () => listModelPrices(true), enabled: tab === 'prices' || hasHydrogen });
  const hydrogenEstimate = prices.data?.some((price) => price.pricingId === hydrogenId && price.isBuiltin && !price.isOverridden && !price.isDeleted);
  const priceProviders = [...new Set(prices.data?.map((price) => price.provider) ?? [])].sort();
  const priceGroups = groupModelPrices(prices.data ?? []);
  const needle = priceSearch.trim().toLowerCase();
  const visibleGroups = priceGroups.map((group) => ({
    ...group,
    rates: group.rates.filter((price) => (!priceProvider || price.provider === priceProvider)
      && `${group.name} ${price.provider} ${price.pricingId} ${price.displayName}`.toLowerCase().includes(needle)),
  })).filter((group) => group.rates.length > 0);
  const finishMutation = () => {
    setEditing(undefined);
    void queryClient.invalidateQueries({ queryKey: ['model-prices'] });
    invalidateUsageData(queryClient);
  };
  const save = useMutation({ mutationFn: (input: ModelPriceInput) => saveModelPrice(input), onSuccess: finishMutation });
  const remove = useMutation({ mutationFn: ({ provider, pricingId }: { provider: string; pricingId: string }) => deleteModelPrice(provider, pricingId), onSuccess: finishMutation });
  const restore = useMutation({ mutationFn: ({ provider, pricingId }: { provider: string; pricingId: string }) => restoreBuiltinPrice(provider, pricingId), onSuccess: finishMutation });
  const checkUpdate = useMutation({ mutationFn: previewPriceUpdate, onSuccess: setUpdatePreview });
  const applyUpdate = useMutation({
    mutationFn: (previewId: string) => applyPriceUpdate(previewId),
    onSuccess: () => { setUpdatePreview(undefined); finishMutation(); },
  });
  const busy = save.isPending || remove.isPending || restore.isPending || applyUpdate.isPending;
  const resetFeedback = () => { save.reset(); remove.reset(); restore.reset(); applyUpdate.reset(); };
  const openEditor = (value: ModelPriceInput) => { resetFeedback(); setEditing(value); };

  return (
    <section className="feature-page">
      <div className="tabs" role="tablist" aria-label={t('模型与成本')} onKeyDown={(event) => {
        if (!['ArrowLeft', 'ArrowRight', 'Home', 'End'].includes(event.key)) return;
        event.preventDefault();
        const next = event.key === 'Home' ? 'usage' : event.key === 'End' ? 'prices' : tab === 'usage' ? 'prices' : 'usage';
        setTab(next);
        event.currentTarget.querySelector<HTMLButtonElement>(`#${next}-tab`)?.focus();
      }}>
        <button id="usage-tab" aria-controls="models-panel" tabIndex={tab === 'usage' ? 0 : -1} type="button" role="tab" aria-selected={tab === 'usage'} className={tab === 'usage' ? 'active' : ''} onClick={() => setTab('usage')}>{t('模型用量')}</button>
        <button id="prices-tab" aria-controls="models-panel" tabIndex={tab === 'prices' ? 0 : -1} type="button" role="tab" aria-selected={tab === 'prices'} className={tab === 'prices' ? 'active' : ''} onClick={() => setTab('prices')}>{t('价格表')}</button>
      </div>
      <div id="models-panel" role="tabpanel" aria-labelledby={`${tab}-tab`} className="tab-panel">
      {tab === 'usage' ? <>
        <PageControls
          {...list} onPage={list.setPage} loading={models.isFetching} pageSize={30}
          total={models.data?.total ?? 0}
          sortOptions={[{ value: 'tokens', label: 'Token' }, { value: 'tps', label: t('平均 TPS') }, { value: 'ttft', label: t('平均首字延迟') }, { value: 'cost', label: t('成本') }, { value: 'sessions', label: t('会话') }, { value: 'recent', label: t('最近使用') }, { value: 'name', label: t('名称') }]}
        />
        <QueryStatus loading={models.isLoading && !models.data} refreshing={models.isFetching && Boolean(models.data)} error={models.error} onRetry={() => void models.refetch()} />
        {models.data && (
        <div className="data-table-wrap" role="region" aria-label={t('模型用量')} tabIndex={0} aria-busy={models.isFetching}><table className="data-table models-usage-table">
          <thead><tr><th>{t('模型')}</th><th>{t('会话')}</th><th>{t('输入')}</th><th>{t('缓存')}</th><th>{t('输出')}</th><th>{t('推理')}</th><th title={tpsDescription}>{t('平均 TPS')}</th><th title={latencyDescription}>{t('平均首字延迟')}</th><th title={t('缓存命中率按 Token 计算：缓存读取总量 ÷ 对应的输入总量（含缓存读取和写入）。')}>{t('命中率')}</th><th>{t('成本')}</th><th>{t('平均每百万 Token 成本')}</th><th>{t('最近使用')}</th></tr></thead>
          <tbody>{models.data.items.map((model) => {
            const priceModel = model.pricingModelId && pricingModelId(model.pricingModelId);
            return <tr key={model.model}>
              <td><strong>{model.model}</strong>{priceModel !== model.model && <small>{priceModel ? `${t('计价')} ${priceModel}` : t('未匹配价格')}</small>}
                {priceModel === hydrogenId && hydrogenEstimate && <small>{t('按 Hydrogen 标准价估算')}</small>}</td>
              <td>{model.sessionCount.toLocaleString()}</td><td>{formatTokens(model.freshInputTokens)}</td>
              <td>{formatTokens(model.cachedInputTokens)}{(model.cacheWriteTokens ?? 0) > 0 && <small>{t('写入')} {formatTokens(model.cacheWriteTokens ?? 0)}</small>}</td><td>{formatTokens(model.outputTokens)}</td>
              <td>{formatTokens(model.reasoningTokens)}</td>
              <td className="tps-value"><TpsValue value={model.averageTokensPerSecond} timing={model.tpsTiming} description={tpsDescription} /></td>
              <td className="tps-value" title={latencyTitle(model.firstTokenLatencySampleCount)}>{formatLatency(model.averageFirstTokenLatencyMs)}</td>
              <td>{model.cacheHitRate == null ? '—' : `${(model.cacheHitRate * 100).toFixed(1)}%`}</td>
              <td>{formatCost(model.estimatedCostMicrousd)}{model.unpricedEventCount > 0 && <small className="warning-copy">{t('部分未定价')}</small>}</td>
              <td>{formatCost(model.averageCostMicrousdPerMillionTokens)}</td>
              <td>{model.lastUsedAtMs ? new Date(model.lastUsedAtMs).toLocaleString() : '—'}</td>
            </tr>;
          })}</tbody>
        </table>{!models.isLoading && models.data?.items.length === 0 && <div className="table-empty">{t('没有匹配的模型。')}</div>}</div>
        )}
      </> : <>
        <div className="pricing-toolbar">
          <div><p>{t('价格单位为 USD / 1M Token。修改后只重算本地汇总，不重新读取 JSONL。')}</p><p className="form-hint">{t('同一模型在各平台采用供应商的官方 API 参考价。自定义价格也对所有平台生效。')}</p><p className="form-hint">{t('DeepSeek 按请求时间区分峰谷；带区间的型号按单次输入选择价格。同一模型的历史别名统一合并统计。')}</p></div>
          <div className="toolbar-actions">
            <button type="button" className="quiet-button" disabled={busy || checkUpdate.isPending || !isTauriRuntime()} onClick={() => { resetFeedback(); checkUpdate.mutate(); }}><CloudDownload />{checkUpdate.isPending ? t('正在检查') : t('检查 OpenAI 更新')}</button>
            <button type="button" className="primary-button" disabled={busy || !isTauriRuntime()} onClick={() => openEditor(EMPTY_PRICE)}><CircleDollarSign />{t('添加价格')}</button>
          </div>
        </div>
        <ActionFeedback error={checkUpdate.error ?? remove.error ?? restore.error} pending={checkUpdate.isPending || remove.isPending || restore.isPending} />
        <ActionFeedback success={(save.isSuccess || remove.isSuccess || restore.isSuccess || applyUpdate.isSuccess) && '价格已更新，本地统计已重算。'} />
        <QueryStatus loading={prices.isLoading && !prices.data} refreshing={prices.isFetching && Boolean(prices.data)} error={prices.error} onRetry={() => void prices.refetch()} />
        {prices.data && <div className="price-catalog-filters">
          <label><span>{t('价格来源')}</span><select value={priceProvider} onChange={(event) => setPriceProvider(event.target.value)}><option value="">{t('全部供应商')}</option>{priceProviders.map((provider) => <option key={provider} value={provider}>{modelVendorLabel(provider)}</option>)}</select></label>
          <label><span>{t('查找模型')}</span><input type="search" value={priceSearch} onChange={(event) => setPriceSearch(event.target.value)} placeholder={t('搜索名称或计价 ID')} /></label>
          <small>{visibleGroups.length} / {priceGroups.length}</small>
        </div>}
        {prices.data && (
        <div className="data-table-wrap" role="region" aria-label={t('价格表')} tabIndex={0}><table className="data-table">
          <thead><tr><th>{t('模型')}</th><th>{t('输入')}</th><th>{t('缓存读')}</th><th>{t('缓存写')}</th><th>{t('输出')}</th><th>{t('来源')}</th><th><span className="sr-only">{t('操作')}</span></th></tr></thead>
          <tbody>{visibleGroups.map((group) => <ModelPriceRow key={group.modelId} {...group} busy={busy} onEdit={openEditor}
            onDelete={(price) => { resetFeedback(); remove.mutate(price); }}
            onRestore={(price) => { resetFeedback(); restore.mutate(price); }} />)}</tbody>
        </table>{!prices.isLoading && visibleGroups.length === 0 && <div className="table-empty">{t('没有匹配的价格。')}</div>}</div>
        )}
      </>}
      </div>
      {editing && <PriceEditor value={editing} busy={save.isPending} error={save.error} onChange={setEditing} onCancel={() => setEditing(undefined)} onSave={() => save.mutate(editing)} />}
      {updatePreview && <Dialog className="price-preview" label={t('价格更新预览')} busy={applyUpdate.isPending} onClose={() => setUpdatePreview(undefined)}>
        <div><strong>{t('OpenAI 官方价格差异')}</strong><small>{new Date(updatePreview.fetchedAtMs).toLocaleString()} · {updatePreview.unchangedCount} {t('项未变化')}</small><a href={updatePreview.sourceUrl} target="_blank" rel="noreferrer">{t('查看固定可信来源')}</a></div>
        <div className="price-change-list">{updatePreview.changes.length === 0 ? <p>{t('本地内置价格已是最新。')}</p> : updatePreview.changes.map((change) => <div key={change.pricingId}><span>{change.kind === 'added' ? t('新增') : t('更新')} · {change.pricingId}</span><strong>{change.before ? `$${change.before.inputPerMillionUsd} → ` : ''}${change.after.inputPerMillionUsd} {t('输入')} / ${change.after.outputPerMillionUsd} {t('输出')}</strong></div>)}</div>
        <ActionFeedback pending={applyUpdate.isPending} error={applyUpdate.error} />
        <button type="button" className="primary-button" disabled={applyUpdate.isPending || updatePreview.changes.length === 0} onClick={() => applyUpdate.mutate(updatePreview.previewId)}>{t('确认应用并重算')}</button>
        <button type="button" className="quiet-button" disabled={applyUpdate.isPending} onClick={() => setUpdatePreview(undefined)}>{t('取消')}</button>
      </Dialog>}
    </section>
  );
}

function PriceEditor({ value, busy, error, onChange, onCancel, onSave }: {
  value: ModelPriceInput; busy: boolean; onChange: (value: ModelPriceInput) => void;
  onCancel: () => void; onSave: () => void;
  error: unknown;
}) {
  const { t } = useTranslation();
  const field = (key: keyof ModelPriceInput, label: string, required = true) => {
    const numeric = key.endsWith('PerMillionUsd');
    return <label><span>{t(label)}</span><input autoFocus={key === 'pricingId'} data-autofocus={key === 'pricingId' ? true : undefined} disabled={busy} type={numeric ? 'number' : 'text'} min={numeric ? '0' : undefined} step={numeric ? 'any' : undefined} required={required} value={value[key] ?? ''} onChange={(event) => onChange({ ...value, [key]: event.target.value || undefined })} /></label>;
  };
  return <Dialog className="editor-dialog price-editor-dialog" label={t('模型价格')} busy={busy} onClose={onCancel}><form className="inline-editor price-editor" onSubmit={(event) => { event.preventDefault(); if (!busy) onSave(); }}>
    <strong>{t('模型价格')}</strong>{field('provider', '提供方')}{field('pricingId', '计价 ID')}{field('displayName', '显示名称')}
    {field('inputPerMillionUsd', '输入')}{field('cacheReadPerMillionUsd', '缓存读取')}{field('cacheWritePerMillionUsd', '缓存写入（可选）', false)}{field('outputPerMillionUsd', '输出')}
    <p className="form-hint">{t('价格单位为 USD / 1M Token。')}</p>
    <ActionFeedback pending={busy} error={error} />
    <button type="submit" className="primary-button" disabled={busy}><Save />{t('保存并重算')}</button><button type="button" className="quiet-button" disabled={busy} onClick={onCancel}>{t('取消')}</button>
  </form></Dialog>;
}
