# Chronolume 2.1 数据模型

v2 分析数据库在 Windows 位于 `%LOCALAPPDATA%\Chronolume\v2\chronolume-v2.sqlite3`，在 macOS 位于 `~/Library/Application Support/Chronolume/v2/chronolume-v2.sqlite3`。数据库仅存结构化统计和恢复索引所需元数据，不存会话正文、工具参数、命令或代码。Windows 保留 2.0.1 的旧品牌数据库/WAL sidecar 迁移；macOS 从不探测或迁移 Windows 历史目录。

工作区按 agent 和路径独立标识，显示路径保留来源记录的可读形式。Windows 统一斜杠，按 ASCII 大小写不敏感的路径计算哈希。macOS 对现有路径只读调用 `canonicalize`，按实际卷的大小写规则解析符号链接。无法解析的路径保留原大小写。

| 表 | 保留期 | 主要职责 |
| --- | --- | --- |
| `schema_migrations` | 永久 | 事务性 Schema 版本 |
| `source_files` | 永久 | 安全字节偏移、解析状态和文件身份 |
| `sync_runs` | 永久/可压缩 | 导入进度、性能和错误计数 |
| `workspaces` | 永久 | 规范化、别名和忽略状态 |
| `sessions` | 永久 | 会话级 Token、成本、活跃时间和完整性摘要 |
| `usage_events` | 90 天 | Token delta 明细 |
| `tool_events` | 90 天 | 已脱敏工具名与类别明细 |
| `session_model_segments` | 永久 | 会话级模型切换摘要，不含正文 |
| `activity_segments` | 永久 | 会话级生命周期/估算摘要，不含事件参数 |
| `session_turn_latencies` | 永久 | 每轮原生首字延迟、模型与时间，不含正文 |
| `session_daily_usage` | 永久 | 会话/日期/模型中间汇总，支持精准筛选和改价 |
| `session_daily_responses` | 永久 | 来源、会话、日期和模型的响应计时汇总，独立于活跃时间和价格档位 |
| `session_daily_tool` | 永久 | 会话/日期/工具类别中间汇总 |
| `daily_usage_rollups` | 永久 | 工作区/提供方/模型/日聚合 |
| `daily_tool_rollups` | 永久 | 工具类别/工具名/日聚合 |
| `model_prices` | 永久 | 内置价格和用户覆盖 |
| `app_settings` | 永久 | 非敏感应用设置 |

Schema 5 增加独立 agent 维度、父会话关系、缓存写入 Token（含原生 1 小时子项）和日志报告成本。既有 Codex ID、工作区别名、用户价格和设置不变；每日全局汇总按 agent 分组。Schema 6 扩展 DeepSeek Harness 的 agent 生成列及全局汇总约束，保留既有三个来源的会话、工具和缓存摘要。新 adapter 的识别与事务重放见 [agent 接入说明](agents.md)。

`usage_events` 和 `tool_events` 是唯一用于事件分页的表，按本地日边界删除 90 天前记录；删除前先重建永久汇总。`session_model_segments` 与 `activity_segments` 属于会话摘要，只保存模型/时间/计数，不保存消息、工具参数、命令或文件路径。

会话 `tokensPerSecond` 和模型 `averageTokensPerSecond` 按同一批请求的 `measuredOutput × 1000 / durationMs` 计算。计时仅接受正输出和正时长。无有效样本时返回 `null`，排序时空值始终排在末尾。会话使用整个会话的摘要，模型按当前筛选范围汇总。详见[响应速度与计时覆盖率](agents.md#响应速度与计时覆盖率)。

会话与模型的 JSON 返回 `tpsTiming`，包含计时输出 `measuredOutput`、覆盖率分母 `totalOutput`、累计响应毫秒 `durationMs`、有效请求数 `sampleCount`、估算请求数 `estimatedCount` 和覆盖率 `coverage`。覆盖率为 0 到 1 的比例，总输出为零时返回 `null`。CSV 在末尾按此顺序追加 `tps_measured_output`、`tps_total_output`、`tps_duration_ms`、`tps_sample_count`、`tps_estimated_count` 和 `tps_coverage`。

Codex 的平均首字延迟（TTFT）读取轮次结束事件中的原生 `time_to_first_token_ms`，以有效轮次的延迟总和除以轮次数计算，不按会话平均值再次取平均。`SessionRow` 和 `ModelRow` 都返回 `averageFirstTokenLatencyMs`（毫秒，缺失为 `null`）及 `firstTokenLatencySampleCount`（无样本为 `0`）。会话列表与详情使用整个会话的有效轮次；模型使用当前日期、工作区、提供方、模型及归档筛选范围内的轮次，同名模型沿用现有合并规则。日期取结束事件日志时间对应的本地日期；模型取该轮首次生效的模型上下文。仅接受 SQLite 整数范围内的非负整数，真实 `0` 计入，缺失或非法值不计入，也不从消息间隔估算；带有效原生计时的完成或中断事件均可计入。

`0004_first_token_latency.sql` 新增永久 `session_turn_latencies` 表及来源模型上下文检查点。轮次按会话与 `turn_id` 去重，缺少 `turn_id` 时以来源文件与字节偏移识别；追加、重启、来源重放和归档迁移保持一致，90 天事件清理不会删除这些结构化计时。Schema 版本 4、解析器版本 11 会自动重放仍可访问的原始日志以补齐历史；日志没有原生计时字段或已不可访问时无法补齐。CSV 在末尾追加平均延迟毫秒与样本数列，JSON 使用同名 camelCase 字段。

已开始但未结束的轮次，按任务开始到最新已观察日志事件的区间补入活跃时长，扣除可识别的用户等待，并标记为 `span_estimate`。没有新日志时不会按当前墙钟时间外推。该估算随增量日志替换，轮次结束后由正式生命周期计时替换，不与旧快照或空闲间隔估算重复累加；会话只要仍包含估算区间，`activeIsEstimate` 就为 `true`。检查点保存的开始时间及脱敏计时状态支持重启和派生汇总重建；解析器版本 10 会自动重放仍可访问的旧日志以修正进行中轮次的统计。

活跃时长排除可识别的用户答复等待：同步 `request_user_input` 从提问到答复或任务中断之间扣时；普通模式的异步询问不直接扣除提问到答复的整个区间，只在问题待答期间出现明确的 `clock.sleep` 暂停时扣除暂停。同期有工具执行或结构化模型工作记录的区间保留，计划分析、编写和其他工具等待照常计时。仅凭事件间隔长或没有新输出不推断用户等待。

等待区间按实际时间从活跃区间中切除后再分配到每日汇总，避免跨日等待按比例分摊到工作日。缺少生命周期的旧日志仍沿用空闲间隔估算，但会先扣掉可识别等待。`0003_user_wait_timing.sql` 自动增加来源计时检查点，保存时间区间及未完成调用 ID，不保存问题、答案、推理或工具原文；增量同步、应用重启和汇总重建均复用该状态。解析器升级后自动重放仍可访问的原始日志并更新历史统计，无需用户清库；原始日志已不可用的历史数据不能补推缺失的等待信息。

`source_files` 保存来源相对路径、类型、大小、mtime 纳秒、前缀哈希、安全偏移、完整行偏移、日志 rowid 水位、当前模型/提供方、累计 Token、解析器版本和脱敏错误码。所有表使用严格约束、外键和面向时间/筛选/分页的索引；完整定义以 [0001_initial.sql](../src-tauri/migrations/0001_initial.sql) 为准。

Schema 7 将已确认的同一模型历史别名统一为 `gpt-6.1-sol`。迁移合并发生主键冲突的永久摘要，保留数量、成本、计时和缓存计数；会话数基于永久会话 ID 去重，已过期明细无需重读源日志。来源水位、首字延迟上下文和模型价格身份同步规范化，新入库记录经过同一规则。


Schema 9 为第五个 agent `workbuddy` 扩展生成列与日汇总约束，保留已有数据及设置。两个桌面版本共享原生会话命名空间，来源状态按合并会话管理；Token 从 transcript 原生请求读取，数据库的上下文占用和积分不进入费用。WorkBuddy 不创建估算活跃片段，查询响应使用 `activeTimingAvailable` 区分缺失计时；CSV 计时留空，JSON 导出将缺失的计时字段设为 `null`。

Schema 11 增加 `zcode` 的会话命名空间、生成列和日汇总约束，保留已有明细、永久汇总、价格与设置。Z Code 请求用量、工具调用及轮次首字延迟分别来自原生账本，不重复累加轮次 Token；活跃时间仅使用原生请求和工具区间，缺失计时沿用 `activeTimingAvailable` 与空值导出约定。

Schema 12 将 `antigravity:` 会话纳入来源生成列和日汇总约束。桌面版、CLI 和 IDE 使用同一来源与会话命名空间，三份目录设置独立保存。

Schema 13 将思考档位归到基础模型，迁移覆盖历史事件、会话、同步检查点和永久汇总。多个档位共享一个模型时，同一会话只计一次，缓存命中率由合并后的 Token 数计算。价格冲突优先保留最近的用户编辑。

Schema 14 按 agent 拆分历史工作区，依据会话、每日用量和工具摘要确定每条记录的归属。Codex 沿用原工作区 ID，其他来源在原 ID 前加上 agent 标识。拆分后的工作区继承原别名、忽略状态和显示选择，之后可以分别修改。没有任何会话或摘要可确定来源的旧工作区保留在 Codex 下。迁移使用本地分析库，无需重扫日志。

旧版 Schema 15 为 Antigravity 单独保存有原生计时的输出 Token，以及只能计入活跃时长的毫秒数。Schema 19 起，这两个旧字段不再参与 TPS 查询。永久汇总保留这两项数据，支持明细过期后的查询和重新计价。Antigravity 的首字延迟按模型生成记录取样，归入关联模型步骤所在的本地日期。

Schema 16 合并新增的平台别名，保留最近的用户价格设置、原生计时输出和排除计时的毫秒数。涉及新增长上下文档位或 DeepSeek Flash Ultra Fast 路由的会话，在下次同步时重新读取仍可访问的来源。只有汇总数据时沿用已存档位，缺少档位时按基础价估算。详见[官方参考价格](pricing.md)。

Schema 17 在 `source_files.codex_usage_json` 中记录 Codex 的请求模式、旧格式计数器和历史保护标记。响应标识经过哈希后用于去重。生命周期计时按来源文件区分，同一会话的多个分段可以独立重放。

Schema 18 将 Antigravity 的 `gemini-4-hydrogen-tiered` 归入 `gemini-4-hydrogen`。同一会话在同一天使用两个名称时，合并用量、费用和计时，同一统计范围内的会话只计一次。迁移保留原始日志和计价档位。

先检查恢复文件的用量覆盖范围，再决定是否替换原有记录。仅有正文的恢复文件不会清空先前的统计。明细过期后，在原文件追加请求或为同一会话创建新分段，都会保留已有分段和日汇总，仅累计新事件。

Schema 19 和解析器 13 将请求时间从活跃时间中分离。`usage_events` 在明细保留期内保存响应结束时间、时长和估算标记。永久日汇总按来源和模型独立累计，重放只替换对应来源的计时。跨日请求的 `output_shift` 将覆盖率分母中的对应输出移到结束日，不移动计费用量。并行请求累加响应耗时，原有活跃区间照常合并。

升级后首次同步会重新读取可访问的相关来源。对内容未变的解析器 12 数据，按原始事件标识、来源、会话、模型、时间和输出核对后补算计时。全部明细已过期的单来源会话，只有原日志的每日分模型输出与历史摘要一致时才补算。无法核对的历史输出保留在用量和覆盖率分母中。无需清空分析库。

## 离线核验与恢复边界

`recovery:` 开头的来源表示已单独核验并导入的历史用量。文件扫描会跳过这些来源，它们仍参与按天汇总、计价和明细保留策略。主动清空分析库会移除这些记录和已过期明细对应的汇总。清空前请保留可还原的完整 SQLite 备份和恢复依据，单靠现存会话文件可能无法重建历史统计。

开发者可以用 [offline_check](../src-tauri/examples/offline_check.rs) 在独立的 SQLite 备份上核验同步结果。备份文件名须以 `.copy.sqlite3` 结尾。工具会迁移副本的表结构。`prices` 按内置价格和用户设置重新计价，`sync` 读取副本配置指向的本机数据源并执行增量同步，`dashboard` 输出全部时间和最近 30 天的概览指标。重复执行时，仍在写入的日志可能产生新用量。

```shell
cargo run --locked --manifest-path src-tauri/Cargo.toml --example offline_check -- analysis.copy.sqlite3 prices sync dashboard
```
