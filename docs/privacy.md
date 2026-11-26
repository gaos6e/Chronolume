# 隐私边界

Chronolume 2.1 在 Windows 与 macOS 上都对 Codex、Claude Code、OpenCode、DeepSeek Harness、WorkBuddy、Z Code 与 Google Antigravity 的源目录只读，默认完全离线，无遥测、无后台上传、无代理、无账号读取，也不访问 `auth.json`。唯一可选网络操作是用户主动点击的可信价格更新；应用前必须展示来源、更新时间和差异。当前 `logs_2.sqlite` 实现只读取可验证的 `id/rowid` 数值水位，连日志正文也不选择。

绝不提取用于分析或持久化：

- `first_user_message`、`preview`、原始会话标题、用户提示词、助手回复、推理或会话正文；
- 工具输出正文、源代码、凭据和任意工作区文件内容；
- 工具参数、shell 命令正文或工具调用涉及的文件路径。

允许保存的路径仅限产品功能明确需要的工作区路径和 agent 数据源相对路径或会话逻辑位置；用户显式配置的数据根目录保存在本机设置中。JSONL/JSON 文件本身可能包含对话字段，解析器只保留结构化统计；OpenCode 与 Z Code SQLite 使用显式白名单抽取统计、模型、时间和工具名，不选择原始标题或正文。Google Antigravity 会话日志仅解析步骤标识、类型、时间、模型、Token 和工具名，可选摘要库仅读取会话 ID、工作区 URI 与父会话 ID。可选会话库从步骤和生成元数据中提取步骤编号、时间和工具调用标记。分析库仅保存计算指标所需的计数、区间与延迟。工具参数只在 `Activity` Module 的当前调用栈内分类为搜索、读取、写入、编辑、执行或其他，返回前丢弃原文。

会话标题由日期和稳定短 ID 合成。导出仅在用户主动操作时生成，支持匿名路径与完整工作区路径两种模式；两种模式都不包含对话和工具原文。

v2 设置、分析数据库和脱敏日志使用 Windows 的 `%LOCALAPPDATA%\Chronolume\v2`，或 macOS 的 `~/Library/Application Support/Chronolume/v2`。后端在 Bootstrap 中返回实际目录，前端不自行拼接平台路径。隐私测试会把唯一敏感标记放入合成提示词、回复、工具参数、命令、路径和代码中，并扫描主数据库、WAL、CSV、JSON 与 PNG 元数据，任何命中都视为失败。清空分析库只删除派生统计，保留价格/设置且不触碰源目录。
