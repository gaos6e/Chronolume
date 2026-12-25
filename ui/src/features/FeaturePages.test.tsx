import { QueryClient, QueryClientProvider } from '@tanstack/react-query';
import { fireEvent, render, screen, waitFor, within } from '@testing-library/react';
import { beforeEach, describe, expect, it, vi } from 'vitest';
import i18n from '../i18n';
import { TpsValue } from '../components/TpsValue';
import type { UsageFilters } from '../types';
import { ActivityPage } from './activity/ActivityPage';
import { DataPage } from './data/DataPage';
import { ModelsPage } from './models/ModelsPage';
import { ProjectsPage } from './projects/ProjectsPage';
import { SessionsPage } from './sessions/SessionsPage';
import { SourceConnections } from './data/SourceConnections';

const api = vi.hoisted(() => ({
  getBootstrapStatus: vi.fn(),
  getSourceSettings: vi.fn(),
  saveSourceSettings: vi.fn(),
  getWorkspaces: vi.fn(),
  updateWorkspaceSettings: vi.fn(),
  getSessions: vi.fn(),
  getSessionDetail: vi.fn(),
  getUsageEvents: vi.fn(),
  getModels: vi.fn(),
  listModelPrices: vi.fn(),
  saveModelPrice: vi.fn(),
  deleteModelPrice: vi.fn(),
  restoreBuiltinPrice: vi.fn(),
  previewPriceUpdate: vi.fn(),
  applyPriceUpdate: vi.fn(),
  getHeatmap: vi.fn(),
  getTools: vi.fn(),
  getDiagnostics: vi.fn(),
  startSync: vi.fn(),
  getSyncStatus: vi.fn(),
  clearAnalysis: vi.fn(),
}));

vi.mock('../api', () => ({
  ...api,
  isTauriRuntime: () => true,
}));

const filters: UsageFilters = {
  range: { preset: 'last30_days', liveEnd: false },
  archived: 'all',
};

function renderPage(node: React.ReactNode) {
  const client = new QueryClient({
    defaultOptions: { queries: { retry: false }, mutations: { retry: false } },
  });
  return render(<QueryClientProvider client={client}>{node}</QueryClientProvider>);
}

describe('feature pages', () => {
  it('distinguishes untimed output from no output and identifies mixed timing', () => {
    const timing = { measuredOutput: 0, totalOutput: 800, durationMs: 0, sampleCount: 0, estimatedCount: 0, coverage: 0 };
    const view = render(<TpsValue value={null} timing={timing} description="TPS" />);
    expect(screen.getByText('—')).toHaveAttribute('title', expect.stringContaining('缺少可匹配的请求计时'));
    expect(screen.getByText('覆盖 0%')).toBeInTheDocument();
    view.rerender(<TpsValue value={null} timing={{ ...timing, totalOutput: 0, coverage: null }} description="TPS" />);
    expect(screen.queryByText(/覆盖/)).not.toBeInTheDocument();
    view.rerender(<TpsValue value={40} description="TPS" timing={{
      measuredOutput: 400, totalOutput: 800, durationMs: 10000, sampleCount: 3, estimatedCount: 1, coverage: 0.5,
    }} />);
    expect(screen.getByText('覆盖 50% · 含估算')).toHaveAttribute('title', expect.stringContaining('有效请求 3 次，其中估算 1 次'));
  });

  it('saves all three Antigravity roots independently and restores automatic discovery', async () => {
    const roots = [
      { settingKey: 'antigravity', label: 'Antigravity App' },
      { settingKey: 'antigravityCli', label: 'Antigravity CLI' },
      { settingKey: 'antigravityIde', label: 'Antigravity IDE' },
    ].map(root => ({ ...root, available: true, path: 'D:/' + root.settingKey }));
    const sources = [{ agent: 'antigravity', available: true, roots }];
    api.getSourceSettings.mockResolvedValue(sources);
    api.saveSourceSettings.mockResolvedValue([{ ...sources[0], roots: roots.map(root => ({ ...root, customPath: root.path })) }]);
    const onSaved = vi.fn();
    renderPage(<SourceConnections syncing={false} onSaved={onSaved} />);
    const card = screen.getByRole('heading', { name: 'Google Antigravity' }).closest('article') as HTMLElement;
    await within(card).findByText('Antigravity CLI');
    const configure = within(card).getByRole('button', { name: '配置目录' });
    fireEvent.click(configure);
    for (const root of roots) {
      fireEvent.change(screen.getByLabelText(root.label + ' · 数据目录'), { target: { value: root.path } });
    }
    fireEvent.click(screen.getByRole('button', { name: '保存并同步' }));
    await waitFor(() => expect(onSaved).toHaveBeenCalledOnce());
    expect(api.saveSourceSettings).toHaveBeenLastCalledWith(Object.fromEntries(roots.map(root => [root.settingKey, root.path])));
    fireEvent.click(configure);
    expect(screen.getByLabelText('Antigravity IDE · 数据目录')).toHaveValue('D:/antigravityIde');
    fireEvent.click(screen.getByRole('button', { name: '恢复自动发现' }));
    fireEvent.click(screen.getByRole('button', { name: '保存并同步' }));
    await waitFor(() => expect(api.saveSourceSettings).toHaveBeenLastCalledWith({ antigravity: null, antigravityCli: null, antigravityIde: null }));
  });

  it('configures the WorkBuddy CLI root and preserves it while editing another agent', async () => {
    const sources = [
      { agent: 'codex', path: 'C:/default/codex', customPath: 'D:/codex', available: true },
      { agent: 'workbuddy', path: 'C:/default/workbuddy', available: true, roots: [
        { settingKey: 'workbuddy', label: 'WorkBuddy', path: 'C:/default/workbuddy', available: false },
        { settingKey: 'workbuddyAi', label: 'WorkBuddy AI', path: 'D:/wb-ai', customPath: 'D:/wb-ai', available: true },
        { settingKey: 'workbuddyCli', label: 'CodeBuddy Code CLI', path: 'C:/default/.codebuddy', available: false },
      ] },
      { agent: 'zcode', path: 'C:/default/.zcode', customPath: 'D:/zcode', available: true },
    ];
    api.getSourceSettings.mockResolvedValue(sources);
    const savedRoots = sources[1].roots?.map((root) => ({ ...root, customPath: `E:/${root.settingKey}` }));
    api.saveSourceSettings.mockResolvedValue([sources[0], { ...sources[1], roots: savedRoots }, sources[2]]);
    const onSaved = vi.fn();
    renderPage(<SourceConnections syncing={false} onSaved={onSaved} />);
    await screen.findByText('D:/wb-ai');
    const card = screen.getByRole('heading', { name: 'WorkBuddy' }).closest('article') as HTMLElement;
    expect(within(card).getByText('CodeBuddy Code CLI')).toBeInTheDocument();
    fireEvent.click(within(card).getByRole('button', { name: '配置目录' }));
    fireEvent.change(screen.getByLabelText('WorkBuddy · 数据目录'), { target: { value: 'E:/workbuddy' } });
    fireEvent.change(screen.getByLabelText('WorkBuddy AI · 数据目录'), { target: { value: 'E:/workbuddyAi' } });
    fireEvent.change(screen.getByLabelText('CodeBuddy Code CLI · 数据目录'), { target: { value: 'E:/workbuddyCli' } });
    fireEvent.click(screen.getByRole('button', { name: '保存并同步' }));
    await waitFor(() => expect(api.saveSourceSettings).toHaveBeenCalledWith(expect.objectContaining({ codex: 'D:/codex', workbuddy: 'E:/workbuddy', workbuddyAi: 'E:/workbuddyAi', workbuddyCli: 'E:/workbuddyCli' })));
    await waitFor(() => expect(onSaved).toHaveBeenCalledOnce());
    const codex = screen.getByRole('heading', { name: 'Codex' }).closest('article') as HTMLElement;
    fireEvent.click(within(codex).getByRole('button', { name: '配置目录' }));
    fireEvent.click(screen.getByRole('button', { name: '保存并同步' }));
    await waitFor(() => expect(api.saveSourceSettings).toHaveBeenLastCalledWith(expect.objectContaining({ workbuddyCli: 'E:/workbuddyCli' })));
    const zcode = screen.getByRole('heading', { name: 'Z Code' }).closest('article') as HTMLElement;
    fireEvent.click(within(zcode).getByRole('button', { name: '配置目录' }));
    expect(screen.getByLabelText('Z Code · 数据目录')).toHaveValue('D:/zcode');
    fireEvent.change(screen.getByLabelText('Z Code · 数据目录'), { target: { value: 'E:/zcode/cli/db/db.sqlite' } });
    fireEvent.click(screen.getByRole('button', { name: '保存并同步' }));
    await waitFor(() => expect(api.saveSourceSettings).toHaveBeenLastCalledWith(expect.objectContaining({ zcode: 'E:/zcode/cli/db/db.sqlite', workbuddyCli: 'E:/workbuddyCli' })));
  });
  it('labels the estimate on the shared Hydrogen usage and price row', async () => {
    const id = 'gemini-4-hydrogen';
    api.getModels.mockResolvedValue({ total: 1, page: 0, pageSize: 30, items: [{
      model: id, pricingModelId: id, sessionCount: 1, inputTokens: 20, freshInputTokens: 20,
      cachedInputTokens: 0, outputTokens: 0, totalTokens: 20, reasoningTokens: 0,
      estimatedCostMicrousd: 30, unpricedEventCount: 0, firstTokenLatencySampleCount: 0,
    }] });
    api.listModelPrices.mockResolvedValue([{
      provider: 'google', pricingId: id, displayName: id, inputPerMillionUsd: '1.50',
      outputPerMillionUsd: '7.50', cacheReadPerMillionUsd: '0.075',
      isBuiltin: true, isDeleted: false, isOverridden: false, revision: 1,
      sourceUrl: 'https://aistudio.google.com/docs/pricing#gemini-4-hydrogen',
      pricingNote: 'Antigravity 的用量按 Hydrogen 标准价估算。2027-01-12 起缓存写入按输入价的 1.25 倍计费。',
    }]);
    renderPage(<ModelsPage filters={filters} />);
    expect(await screen.findByText('按 Hydrogen 标准价估算')).toBeInTheDocument();
    expect(screen.getByText(id)).toBeInTheDocument();
    fireEvent.click(screen.getByRole('tab', { name: '价格表' }));
    expect(await screen.findByRole('link', { name: '官网价格' })).toHaveAttribute('href', 'https://aistudio.google.com/docs/pricing#gemini-4-hydrogen');
    expect(screen.queryByText(/hydrogen-tiered/i)).not.toBeInTheDocument();
    expect(screen.getByText('Antigravity 的用量按 Hydrogen 标准价估算。2027-01-12 起缓存写入按输入价的 1.25 倍计费。')).toBeInTheDocument();
  });

  it('lists each model once and filters, edits, and displays the selected price tier', async () => {
    const peak = {
      provider: 'deepseek', pricingId: 'deepseek-v4-pro', displayName: 'DeepSeek V4 Pro',
      inputPerMillionUsd: '1.32', outputPerMillionUsd: '3.96', cacheReadPerMillionUsd: '0.044',
      isBuiltin: true, isDeleted: false, isOverridden: false, revision: 1,
      sourceUrl: 'https://api-docs.deepseek.com/quick_start/pricing/', pricingNote: '高峰价',
    };
    const offPeak = {
      ...peak, pricingId: 'deepseek-v4-pro@offpeak', displayName: 'deepseek-v4-pro · offpeak',
      inputPerMillionUsd: '0.66', outputPerMillionUsd: '1.98', pricingNote: '非高峰时段',
    };
    api.getModels.mockResolvedValue({ total: 1, page: 0, pageSize: 30, items: [{
      model: peak.pricingId, pricingModelId: offPeak.pricingId, sessionCount: 1,
      inputTokens: 20, freshInputTokens: 20, cachedInputTokens: 0, outputTokens: 0,
      totalTokens: 20, reasoningTokens: 0, estimatedCostMicrousd: 20, unpricedEventCount: 0,
      firstTokenLatencySampleCount: 0,
    }] });
    api.listModelPrices.mockResolvedValue([
      offPeak, peak,
      {provider:'zai',pricingId:'glm-4.7-flash',displayName:'GLM-4.7-Flash',inputPerMillionUsd:'0',outputPerMillionUsd:'0',cacheReadPerMillionUsd:'0',isBuiltin:true,isDeleted:false,isOverridden:false,revision:1,sourceUrl:'https://docs.z.ai/guides/overview/pricing'},
    ]);
    renderPage(<ModelsPage filters={filters} />);
    expect(await screen.findByText(peak.pricingId)).toBeInTheDocument();
    expect(screen.queryByText(/@offpeak/)).not.toBeInTheDocument();
    fireEvent.click(screen.getByRole('tab', { name: '价格表' }));
    const row = within(await screen.findByRole('row', { name: /DeepSeek V4 Pro/ }));
    expect(screen.getAllByRole('row')).toHaveLength(3); // Two models and the header.
    expect(screen.getByText('2 / 2')).toBeInTheDocument();
    expect(row.getByText('$1.32')).toBeInTheDocument();
    expect(row.getByRole('link', { name: '官网价格' })).toHaveAttribute('href', peak.sourceUrl);
    const search = screen.getByRole('searchbox', { name: '查找模型' });
    fireEvent.change(search, { target: { value: '@offpeak' } });
    expect(screen.getByText('1 / 2')).toBeInTheDocument();
    expect(row.getByText('$0.66')).toBeInTheDocument();
    fireEvent.change(search, { target: { value: '' } });
    fireEvent.change(row.getByRole('combobox', { name: 'DeepSeek V4 Pro 的计价档位' }), { target: { value: offPeak.pricingId } });
    expect(row.getByText('非高峰时段')).toBeInTheDocument();
    fireEvent.click(row.getByRole('button', { name: '编辑价格' }));
    expect(screen.getByLabelText('计价 ID')).toHaveValue(offPeak.pricingId);
    fireEvent.change(screen.getByLabelText('输出'), { target: { value: '2' } });
    fireEvent.click(screen.getByRole('button', { name: '保存并重算' }));
    await waitFor(() => expect(api.saveModelPrice).toHaveBeenCalledWith(expect.objectContaining({ pricingId: offPeak.pricingId, outputPerMillionUsd: '2' })));
    fireEvent.change(screen.getByRole('combobox',{name:'价格来源'}),{target:{value:'zai'}});
    expect(screen.queryByText('DeepSeek V4 Pro')).not.toBeInTheDocument();
    expect(screen.getByText('GLM-4.7-Flash')).toBeInTheDocument();
    expect(screen.getAllByText('$0')).toHaveLength(3);
    fireEvent.change(search,{target:{value:'unlisted'}});
    expect(screen.getByText('没有匹配的价格。')).toBeInTheDocument();
  });
  beforeEach(async () => {
    vi.clearAllMocks();
    await i18n.changeLanguage('zh-CN');
    api.updateWorkspaceSettings.mockResolvedValue(undefined);
    api.getSourceSettings.mockResolvedValue([
      { agent: 'codex', path: 'C:/Users/test/.codex', available: true },
      { agent: 'claude', path: 'C:/Users/test/.claude', available: false },
      { agent: 'opencode', path: 'C:/Users/test/.local/share/opencode', available: false },
      { agent: 'dsh', path: 'C:/Users/test/.dsh', customPath: 'D:/Profiles/dsh', available: true },
    ]);
    api.getBootstrapStatus.mockResolvedValue({
      appVersion: '2.1.0', platform: 'windows',
      dataDirectory: 'C:\\Users\\tester\\AppData\\Local\\Chronolume\\v2',
      databasePath: 'C:\\Users\\tester\\AppData\\Local\\Chronolume\\v2\\chronolume-v2.sqlite3',
      schemaVersion: 1, databaseSizeBytes: 1024,
    });
    api.saveModelPrice.mockResolvedValue({ prices: [], reprice: {} });
    api.deleteModelPrice.mockResolvedValue({ prices: [], reprice: {} });
    api.restoreBuiltinPrice.mockResolvedValue({ prices: [], reprice: {} });
    api.startSync.mockResolvedValue({ phase: 'completed' });
    api.getSyncStatus.mockResolvedValue({ phase: 'idle' });
    api.clearAnalysis.mockResolvedValue(undefined);
  });

  it('lists, edits, and opens workspace analytics', async () => {
    api.getWorkspaces.mockResolvedValue({
      page: 0, pageSize: 25, total: 1,
      items: [{
        id: 'workspace-1', agent: 'codex', label: 'Codex-Alpha', alias: 'Alpha', normalizedPath: 'D:/work/alpha', ignored: false,
        sessionCount: 4, totalTokens: 12_000, estimatedCostMicrousd: 750_000,
        unpricedEventCount: 0, activeMs: 60_000, activeDays: 2, lastActivityAtMs: 1_788_000_000_000,
      }],
    });
    const open = vi.fn();
    renderPage(<ProjectsPage filters={filters} onOpenWorkspace={open} />);

    expect(await screen.findByText('Codex-Alpha')).toBeInTheDocument();
    fireEvent.click(screen.getByRole('button', { name: '打开工作区统计' }));
    expect(open).toHaveBeenCalledWith('workspace-1');
    fireEvent.click(screen.getByRole('button', { name: '编辑工作区' }));
    expect(screen.getByLabelText('别名')).toHaveValue('Alpha');
    fireEvent.change(screen.getByLabelText('别名'), { target: { value: 'Alpha alias' } });
    fireEvent.click(screen.getByRole('button', { name: '保存' }));
    await waitFor(() => expect(api.updateWorkspaceSettings).toHaveBeenCalledWith('workspace-1', 'Alpha alias', false));
  });

  it('opens structured session details and server-paged token events', async () => {
    const session = {
      id: 'session-1', title: '2026-07-10 · abc123', workspaceId: 'workspace-1', workspaceLabel: 'Alpha',
      startedAtMs: 1_788_000_000_000, endedAtMs: 1_788_000_060_000,
      activeMs: 60_000, activeMethod: 'lifecycle', activeIsEstimate: false,
      modelProvider: 'custom', modelVendor: 'openai', latestModel: 'gpt-5.6-sol', totalTokens: 120,
      inputTokens: 90, freshInputTokens: 70, cachedInputTokens: 20, outputTokens: 30,
      averageFirstTokenLatencyMs: 1250, firstTokenLatencySampleCount: 2,
      tpsTiming: { measuredOutput: 15, totalOutput: 30, durationMs: 30000, sampleCount: 2, estimatedCount: 2, coverage: 0.5 },
      reasoningTokens: 10, tokensPerSecond: 0.5, estimatedCostMicrousd: 5_000, unpricedEventCount: 0,
      archived: false, integrityStatus: 'complete',
    };
    api.getSessions.mockResolvedValue({ page: 0, pageSize: 30, total: 1, items: [session] });
    api.getSessionDetail.mockResolvedValue({
      session,
      parsing: { sourceKind: 'session', sourceStatus: 'ready', parserVersion: 3, warningCount: 0 },
      modelSegments: [{
        segmentIndex: 0, startedAtMs: session.startedAtMs, provider: 'openai', model: 'gpt-5.6-sol',
        inputTokens: 90, cachedInputTokens: 20, outputTokens: 30, reasoningTokens: 10,
        estimatedCostMicrousd: 5_000, unpricedEventCount: 0,
      }],
      activitySegments: [{
        segmentIndex: 0, startedAtMs: session.startedAtMs, endedAtMs: session.endedAtMs,
        activeMs: 60_000, method: 'lifecycle', isEstimate: false,
      }],
      tools: [{ toolName: 'apply_patch', category: 'edit', operationKind: 'mutating', callCount: 2, sessionCount: 1 }],
      recentUsageEvents: [], retainedEventCount: 1,
    });
    api.getUsageEvents.mockResolvedValue({
      page: 0, pageSize: 100, total: 1,
      items: [{
        id: 1, occurredAtMs: session.startedAtMs, provider: 'custom', modelVendor: 'openai', model: 'gpt-5.6-sol',
        inputTokens: 90, cachedInputTokens: 20, outputTokens: 30, reasoningTokens: 10,
        totalTokens: 120, estimatedCostMicrousd: 5_000, integrityStatus: 'complete',
      }],
    });
    const modelVendors = ['anthropic', 'openai'];
    renderPage(<SessionsPage filters={{ ...filters, modelVendors }} />);

    expect(await screen.findByText('0.5 token/s')).toHaveAttribute('title', expect.stringContaining('计时输出 15 / 30 Token'));
    expect(screen.getByText('覆盖 50% · 估算')).toBeInTheDocument();
    expect(screen.getByText('1.25 s')).toHaveAttribute('title', expect.stringContaining('有效样本：2'));
    expect(screen.getByRole('columnheader', { name: 'TPS' })).toHaveAttribute('title', expect.stringContaining('含推理'));
    fireEvent.change(screen.getByRole('combobox', { name: '排序' }), { target: { value: 'tps' } });
    await waitFor(() => expect(api.getSessions).toHaveBeenLastCalledWith(expect.objectContaining({
      filters: { ...filters, modelVendors }, sort: 'tps', descending: true,
    })));
    fireEvent.click(screen.getByRole('button', { name: '降序' }));
    await waitFor(() => expect(api.getSessions).toHaveBeenLastCalledWith(expect.objectContaining({ sort: 'tps', descending: false })));
    fireEvent.change(screen.getByRole('combobox', { name: '排序' }), { target: { value: 'ttft' } });
    await waitFor(() => expect(api.getSessions).toHaveBeenLastCalledWith(expect.objectContaining({ sort: 'ttft', descending: false })));
    fireEvent.click(await screen.findByRole('button', { name: '查看会话详情' }));
    expect(await screen.findByText('仅显示结构化统计；不读取或显示对话正文。')).toBeInTheDocument();
    expect(screen.getByText('apply_patch · edit')).toBeInTheDocument();
    expect(within(screen.getByLabelText('会话结构化详情')).getByText(/生命周期/)).toBeInTheDocument();
    expect(within(screen.getByLabelText('会话结构化详情')).getByText('0.5 token/s')).toBeInTheDocument();
    expect(within(screen.getByLabelText('会话结构化详情')).getByText('覆盖 50% · 估算')).toBeInTheDocument();
    expect(within(screen.getByLabelText('会话结构化详情')).getByText('1.25 s')).toBeInTheDocument();
    expect(api.getUsageEvents).toHaveBeenCalledWith('session-1', 0, 100, modelVendors);
  });

  it('shows unpriced usage and supports price add, edit, delete, and restore', async () => {
    api.getModels.mockResolvedValue({
      page: 0, pageSize: 30, total: 1,
      items: [{
        model: 'gpt-5.6-custom', sessionCount: 1,
        inputTokens: 100, freshInputTokens: 80, cachedInputTokens: 20, outputTokens: 10,
        reasoningTokens: 5, totalTokens: 115, cacheHitRate: .2, averageTokensPerSecond: 12.34,
        tpsTiming: { measuredOutput: 10, totalOutput: 10, durationMs: 810, sampleCount: 1, estimatedCount: 0, coverage: 1 },
        averageFirstTokenLatencyMs: 0, firstTokenLatencySampleCount: 1,
        estimatedCostMicrousd: undefined, unpricedEventCount: 1,
      }],
    });
    api.listModelPrices.mockResolvedValue([{
      provider: 'openai', pricingId: 'gpt-5.6-sol', displayName: 'GPT-5.6 Sol',
      inputPerMillionUsd: '1.25', outputPerMillionUsd: '10', cacheReadPerMillionUsd: '0.125',
      isBuiltin: true, isOverridden: true, isDeleted: false, revision: 2,
    }]);
    renderPage(<ModelsPage filters={filters} />);

    expect((await screen.findAllByText('未定价')).length).toBeGreaterThan(0);
    expect(api.getModels).toHaveBeenCalledWith(expect.objectContaining({ sort: 'name', descending: true }));
    expect(screen.getByRole('columnheader', { name: '平均每百万 Token 成本' })).toBeInTheDocument();
    expect(screen.getByText('12.3 token/s')).toHaveAttribute('title', expect.stringContaining('累计响应 0.810 秒'));
    expect(screen.getByText('覆盖 100%')).toBeInTheDocument();
    expect(screen.getByText('0 ms')).toHaveAttribute('title', expect.stringContaining('有效样本：1'));
    expect(screen.getByRole('columnheader', { name: '平均 TPS' })).toHaveAttribute('title', expect.stringContaining('按时长加权'));
    fireEvent.change(screen.getByRole('combobox', { name: '排序' }), { target: { value: 'tps' } });
    await waitFor(() => expect(api.getModels).toHaveBeenLastCalledWith(expect.objectContaining({ sort: 'tps', descending: true })));
    fireEvent.click(screen.getByRole('button', { name: '降序' }));
    await waitFor(() => expect(api.getModels).toHaveBeenLastCalledWith(expect.objectContaining({ sort: 'tps', descending: false })));
    fireEvent.change(screen.getByRole('combobox', { name: '排序' }), { target: { value: 'ttft' } });
    await waitFor(() => expect(api.getModels).toHaveBeenLastCalledWith(expect.objectContaining({ sort: 'ttft', descending: false })));
    expect(screen.queryByText('$0.00')).not.toBeInTheDocument();
    fireEvent.click(screen.getByRole('tab', { name: '价格表' }));
    expect(await screen.findByText('GPT-5.6 Sol')).toBeInTheDocument();

    fireEvent.click(screen.getByRole('button', { name: '编辑价格' }));
    fireEvent.change(screen.getByLabelText('输出'), { target: { value: '11' } });
    fireEvent.click(screen.getByRole('button', { name: '保存并重算' }));
    await waitFor(() => expect(api.saveModelPrice).toHaveBeenCalledWith(expect.objectContaining({ pricingId: 'gpt-5.6-sol', outputPerMillionUsd: '11' })));

    fireEvent.click(screen.getByRole('button', { name: '删除价格' }));
    fireEvent.click(screen.getByRole('button', { name: '恢复内置价格' }));
    await waitFor(() => {
      expect(api.deleteModelPrice).toHaveBeenCalledWith('openai', 'gpt-5.6-sol');
      expect(api.restoreBuiltinPrice).toHaveBeenCalledWith('openai', 'gpt-5.6-sol');
    });

    fireEvent.click(screen.getByRole('button', { name: '添加价格' }));
    fireEvent.change(screen.getByLabelText('计价 ID'), { target: { value: 'gpt-custom' } });
    fireEvent.change(screen.getByLabelText('显示名称'), { target: { value: 'Custom' } });
    fireEvent.change(screen.getByLabelText('输入'), { target: { value: '1' } });
    fireEvent.change(screen.getByLabelText('缓存读取'), { target: { value: '.1' } });
    fireEvent.change(screen.getByLabelText('输出'), { target: { value: '8' } });
    fireEvent.click(screen.getByRole('button', { name: '保存并重算' }));
    await waitFor(() => expect(api.saveModelPrice).toHaveBeenCalledWith(expect.objectContaining({ pricingId: 'gpt-custom', cacheWritePerMillionUsd: undefined })));
  });

  it('renders heatmap/tool analytics and exposes repair index', async () => {
    api.getHeatmap.mockResolvedValue({
      metric: 'sessions', span: 'year', startDate: '2026-07-09', endDate: '2026-07-10', maxValue: 2,
      points: [{ date: '2026-07-10', value: 2, sessionCount: 2, totalTokens: 500, activeMs: 60_000 }],
    });
    api.getTools.mockResolvedValue({
      totalCalls: 3, uniqueTools: 2,
      topTools: [{ toolName: 'apply_patch', category: 'edit', operationKind: 'mutating', callCount: 2, sessionCount: 1 }],
      categories: [{ category: 'edit', callCount: 2 }], trend: [{ date: '2026-07-10', callCount: 3 }],
    });
    api.getDiagnostics.mockResolvedValue({
      databaseSizeBytes: 1024, databaseIntegrityOk: true, schemaVersion: 1, parserVersion: 3,
      indexedSessions: 1, retainedUsageEvents: 1, retainedToolEvents: 1, sources: [], recentRuns: [], generatedAtMs: Date.now(),
    });

    const { unmount } = renderPage(<ActivityPage filters={filters} />);
    expect(await screen.findByText('apply_patch')).toBeInTheDocument();
    expect(screen.getByText('工具调用', { selector: '.stat-card span' }).parentElement).toHaveTextContent('3');
    unmount();

    renderPage(<DataPage />);
    const repair = await screen.findByRole('button', { name: '修复索引' });
    await waitFor(() => expect(repair).toBeEnabled());
    fireEvent.click(repair);
    await waitFor(() => expect(api.startSync).toHaveBeenCalledWith('repair'));
  });

  it('keeps maintenance disabled while indexing and never reports missing diagnostics as an error', async () => {
    api.getDiagnostics.mockImplementation(() => new Promise(() => undefined));
    api.getSyncStatus.mockResolvedValue({ phase: 'importing' });
    renderPage(<DataPage />);
    expect(screen.queryByText('异常')).not.toBeInTheDocument();
    expect(await screen.findByText('索引正在运行。请等待完成，或在上方取消后再执行维护操作。')).toBeInTheDocument();
    expect(screen.getByRole('button', { name: '清空分析库' })).toBeDisabled();
    expect(screen.getByRole('button', { name: '重新索引' })).toBeDisabled();
  });

  it('requires confirmation before clearing and preserves a retryable failure in the dialog', async () => {
    api.getDiagnostics.mockResolvedValue({ sources: [], recentRuns: [], databaseIntegrityOk: true, databaseSizeBytes: 0, indexedSessions: 0, retainedUsageEvents: 0, retainedToolEvents: 0 });
    api.clearAnalysis.mockRejectedValueOnce({ code: 'database_backup_failed', message: '数据库备份失败，未执行重新索引或清空' });
    renderPage(<DataPage />);
    const clear = screen.getByRole('button', { name: '清空分析库' });
    await waitFor(() => expect(clear).toBeEnabled());
    fireEvent.click(clear);
    const dialog = screen.getByRole('dialog', { name: '清空分析库' });
    expect(api.clearAnalysis).not.toHaveBeenCalled();
    fireEvent.click(within(dialog).getByRole('button', { name: '确认清空' }));
    expect(await within(dialog).findByRole('alert')).toHaveTextContent('数据库备份失败，未执行重新索引或清空');
    expect(dialog).toBeInTheDocument();
    fireEvent.click(within(dialog).getByRole('button', { name: '确认清空' }));
    await waitFor(() => expect(screen.queryByRole('dialog')).not.toBeInTheDocument());
    expect(api.clearAnalysis).toHaveBeenCalledTimes(2);
    expect(screen.getByRole('status')).toHaveTextContent('分析库已清空');
  });

  it('renders the backend-provided analytics directory for Windows and macOS', async () => {
    api.getDiagnostics.mockResolvedValue({
      databaseSizeBytes: 1024, databaseIntegrityOk: true, schemaVersion: 1, parserVersion: 3,
      indexedSessions: 1, retainedUsageEvents: 1, retainedToolEvents: 1, sources: [], recentRuns: [], generatedAtMs: Date.now(),
    });
    const { unmount } = renderPage(<DataPage />);
    expect(await screen.findByText('C:\\Users\\tester\\AppData\\Local\\Chronolume\\v2')).toBeInTheDocument();
    unmount();

    api.getBootstrapStatus.mockResolvedValue({
      appVersion: '2.1.0', platform: 'macos',
      dataDirectory: '/Users/tester/Library/Application Support/Chronolume/v2',
      databasePath: '/Users/tester/Library/Application Support/Chronolume/v2/chronolume-v2.sqlite3',
      schemaVersion: 1, databaseSizeBytes: 1024,
    });
    renderPage(<DataPage />);
    expect(await screen.findByText('/Users/tester/Library/Application Support/Chronolume/v2')).toBeInTheDocument();
    expect(screen.queryByText(/LOCALAPPDATA/)).not.toBeInTheDocument();
  });

  it('configures one agent directory while preserving the other source settings and syncing', async () => {
    api.getDiagnostics.mockResolvedValue({
      databaseSizeBytes: 1024, databaseIntegrityOk: true, schemaVersion: 5, parserVersion: 11,
      indexedSessions: 1, retainedUsageEvents: 1, retainedToolEvents: 1, sources: [], recentRuns: [], generatedAtMs: Date.now(),
    });
    api.saveSourceSettings.mockResolvedValue([
      { agent: 'codex', path: 'C:/Users/test/.codex', available: true },
      { agent: 'claude', path: 'D:/Profiles/claude', customPath: 'D:/Profiles/claude', available: true },
      { agent: 'opencode', path: 'C:/Users/test/.local/share/opencode', available: false },
      { agent: 'dsh', path: 'C:/Users/test/.dsh', customPath: 'D:/Profiles/dsh', available: true },
    ]);
    renderPage(<DataPage />);
    expect(await screen.findByText('C:/Users/test/.claude')).toBeInTheDocument();
    fireEvent.click(screen.getAllByRole('button', { name: '配置目录' })[1]);
    fireEvent.change(screen.getByLabelText('Claude Code · 数据目录'), { target: { value: 'D:/Profiles/claude' } });
    fireEvent.click(screen.getByRole('button', { name: '保存并同步' }));
    await waitFor(() => expect(api.saveSourceSettings).toHaveBeenCalledWith({ codex: null, claude: 'D:/Profiles/claude', opencode: null, dsh: 'D:/Profiles/dsh' }));
    expect(api.startSync).toHaveBeenCalledWith('incremental');
    await waitFor(() => expect(screen.queryByLabelText('Claude Code · 数据目录')).not.toBeInTheDocument());
  });
});
