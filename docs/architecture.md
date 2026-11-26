# Chronolume 2.1 架构

2.0 使用 Tauri 2、Rust、React、TypeScript 和 Vite，面向 Codex、Claude Code、OpenCode、DeepSeek Harness、WorkBuddy、Z Code 与 Google Antigravity 本地数据，离线优先且不实现代理、账号或在线配额。

核心架构决策见 [ADR 0001](adr/0001-tauri-v2-offline-usage-architecture.md) 与 [多 agent ADR 0002](adr/0002-multi-agent-local-sources.md)。实现遵循“深 Module、小 Interface、调用方与测试共用同一 Seam”：

```text
Codex / Claude Code / OpenCode / DeepSeek Harness / WorkBuddy / Z Code / Google Antigravity (只读)
       │
  MultiAgentSource · UsageSource
       │ stream(change)
  UsageIndexer ── Activity / Pricing
       │ transaction
   UsageStore (v2 SQLite)
       │
   UsageQuery
       │ validated DTO
 Tauri Commands
       │
 React + TanStack Query
```

窗口打开后，前端通过 `get_bootstrap_status` 在后台初始化分析库。启动失败时，窗口显示失败阶段、错误码和重试按钮。初始化成功后，界面读取现有 SQLite 快照，索引器开始后台同步。

`usage-sync-completed` 会失效 `dashboard`、`workspaces`、`sessions`、`session-detail`、`usage-events`、`models`、`heatmap`、`tools` 和 `diagnostics` Query key；失败事件只刷新同步状态。首次导入同样不阻塞 UI，并提供真实文件/字节进度、速度、取消、断点续传和错误恢复。Bootstrap 同时返回 `platform`、实际分析目录与数据库路径，前端不推断 Windows/macOS 文件系统布局。

Tauri command 仅校验 DTO、调用对应 Module 并序列化结果。文件读取、SQLite、聚合、定价和活动分类均不在 UI 线程执行；前端只接收聚合点、分页行和脱敏诊断码。
