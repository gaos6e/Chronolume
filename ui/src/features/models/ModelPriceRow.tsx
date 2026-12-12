import { useState } from 'react';
import { Pencil, RotateCcw, Trash2 } from 'lucide-react';
import { useTranslation } from 'react-i18next';
import type { ModelPriceInput, ModelPriceRecord } from '../../types';

export function pricingModelId(pricingId: string) {
  return pricingId.split('@', 1)[0];
}

export function groupModelPrices(prices: ModelPriceRecord[]) {
  const groups = new Map<string, ModelPriceRecord[]>();
  for (const price of prices) {
    const modelId = pricingModelId(price.pricingId);
    const rates = groups.get(modelId);
    if (!rates) groups.set(modelId, [price]);
    else if (price.pricingId === modelId) rates.unshift(price);
    else rates.push(price);
  }
  return Array.from(groups, ([modelId, rates]) => ({
    modelId, name: rates[0].pricingId === modelId ? rates[0].displayName : modelId, rates,
  }));
}

const tierLabels: Record<string, string> = {
  long: '长上下文价', offpeak: '非高峰价', regular: '常规价', 'cache-write': '缓存写入新价',
  '32k-128k': '32K < 输入 ≤ 128K', '128k-256k': '128K < 输入 ≤ 256K', '32k-256k': '32K < 输入 ≤ 256K',
};

export function ModelPriceRow({ modelId, name, rates, busy, onEdit, onDelete, onRestore }: {
  modelId: string; name: string; rates: ModelPriceRecord[]; busy: boolean;
  onEdit: (price: ModelPriceInput) => void;
  onDelete: (price: ModelPriceRecord) => void;
  onRestore: (price: ModelPriceRecord) => void;
}) {
  const { t } = useTranslation();
  const [selectedId, setSelectedId] = useState<string>();
  const price = rates.find((rate) => rate.pricingId === selectedId) ?? rates[0];
  function tierName(rate: ModelPriceRecord) {
    if (rate.pricingId === modelId) return t('基础价');
    const suffix = rate.pricingId.slice(modelId.length + 1);
    return t(tierLabels[suffix] ?? suffix);
  }

  return <tr className={price.isDeleted ? 'deleted-row' : ''}>
    <td>
      <strong>{name}</strong><small>{price.provider} / {modelId}</small>
      {rates.length > 1
        ? <select className="price-tier" aria-label={t('{{model}} 的计价档位', { model: name })}
            value={price.pricingId} onChange={(event) => setSelectedId(event.target.value)}>
            {rates.map((rate) => <option key={rate.pricingId} value={rate.pricingId}>{tierName(rate)}</option>)}
          </select>
        : price.pricingId !== modelId && <small>{tierName(price)}</small>}
    </td>
    <td>${price.inputPerMillionUsd}</td><td>{price.cacheReadPerMillionUsd == null ? '—' : `$${price.cacheReadPerMillionUsd}`}</td>
    <td>{price.cacheWritePerMillionUsd ? `$${price.cacheWritePerMillionUsd}` : 'N/A'}</td><td>${price.outputPerMillionUsd}</td>
    <td className="price-provenance">
      {price.sourceUrl && price.isBuiltin ? <a href={price.sourceUrl} target="_blank" rel="noreferrer">{t('官网价格')}</a> : price.isBuiltin ? t('内置官方快照') : t('用户价格')}
      {price.sourceUpdatedAtMs && <small>{new Date(price.sourceUpdatedAtMs).toLocaleDateString(undefined, { timeZone: 'UTC' })}</small>}
      {price.pricingNote && !price.isOverridden && <small>{t(price.pricingNote)}</small>}
      {price.isDeleted && <small className="warning-copy">{t('已删除')}</small>}
      {price.isOverridden && <small>{t('已覆盖')}</small>}
      {price.pricingId === 'gpt-5.5' && <small>{t('标准价适用于不超过 272K 输入')}</small>}
    </td>
    <td><div className="row-actions">
      {!price.isDeleted && <button type="button" className="icon-button" disabled={busy} aria-label={t('编辑价格')} onClick={() => onEdit({
        provider: price.provider, pricingId: price.pricingId, displayName: price.displayName,
        inputPerMillionUsd: price.inputPerMillionUsd, outputPerMillionUsd: price.outputPerMillionUsd,
        cacheReadPerMillionUsd: price.cacheReadPerMillionUsd ?? '', cacheWritePerMillionUsd: price.cacheWritePerMillionUsd,
      })}><Pencil /></button>}
      {!price.isDeleted && <button type="button" className="icon-button danger" disabled={busy} aria-label={t('删除价格')} onClick={() => onDelete(price)}><Trash2 /></button>}
      {price.isBuiltin && (price.isDeleted || price.isOverridden) && <button type="button" className="icon-button" disabled={busy} aria-label={t('恢复内置价格')} onClick={() => onRestore(price)}><RotateCcw /></button>}
    </div></td>
  </tr>;
}
