# 官方参考价格

2026-12-24 的内置价格表覆盖 16 家供应商、178 个基础型号，共 232 条价格记录。价格单位为美元／百万 Token。每个型号的核对日期和来源见应用内价格表。

本次对照 [OpenCode 模型列表](https://opencode.ai/docs/console/models/)和各厂商的公开定价，较 2.4.1 新增 11 个型号和 24 条价格记录。OpenAI 与 Anthropic 的部分基础价保存在 [pricing.rs](../src-tauri/src/pricing.rs)。其他型号、档位、别名和来源见 [official-prices.json](../src-tauri/src/pricing/official-prices.json)。

| 品牌／渠道 | 官方来源 | 口径 |
| --- | --- | --- |
| OpenAI | [GPT-6.3 Astra](https://developers.openai.com/api/docs/models/gpt-6.3-astra)、[GPT-6 Cyber](https://developers.openai.com/api/docs/models/gpt-6-cyber)、[标准价格](https://developers.openai.com/api/docs/pricing)、[Decisions](https://developers.openai.com/api/docs/guides/decisions) | GPT-6.3 Astra、6.2 Astra 和 Sol、6.1 Sol 和 Terra、6 Astra、Sol、Luna 和 Cyber，以及 GPT-5.6 Sol、Terra 和 Luna、5.5、5.4 及其 Pro 型号，单次输入超过 272,000 Token 时整次请求采用长上下文价。GPT-5.6 和 GPT-6 的缓存写入按 30 分钟估算。Healthcare 和 Luna Decision 单独计价 |
| Anthropic | [标准价格](https://platform.claude.com/docs/en/about-claude/pricing)、[平台型号](https://platform.claude.com/docs/en/models/overview) | 支持 Opus 和 Sonnet 5.6。Claude Opus、Sonnet 和 Haiku 5.5 的 Bedrock ID 归入对应基础型号。Haiku 5.5 和 Sonnet 4.5 的长上下文门槛分别为超过 100,000 和 200,000 个输入 Token。5 分钟和 1 小时缓存写入分别按输入价的 1.25 倍和 2 倍估算 |
| DeepSeek | [Models & Pricing](https://api-docs.deepseek.com/quick_start/pricing/) | Pro 高峰输入 $1.32／缓存读 $0.044／输出 $3.96；Flash $0.30／$0.006／$1.20；非高峰减半 |
| Gemini | [文本价格](https://aistudio.google.com/docs/pricing)、[缓存规则](https://aistudio.google.com/docs/caching#gemini-4-caching-pricing-changes)、[Google Cloud 价格](https://cloud.google.com/gemini-enterprise-agent-platform/generative-ai/pricing) | Carbon 和 Argon 从 2026-12-01 起采用正式价。3.6、3.7 和 3.8 Flash 从 2027-01-01 起调价。3.5 Flash 采用 Google Cloud 全球价。Gemini 4 的缓存写入规则见下文 |
| GLM | [Z.AI pricing](https://docs.z.ai/guides/overview/pricing) | 含 GLM-5.4、4.6V FlashX、4.5V、4-32B 和 OCR。Flash、FlashX 各自计价，官网明确免费的型号按零计价 |
| MiniMax | [Pricing overview](https://platform.minimax.io/docs/pricing/overview) | M4、M4 Highspeed、M3.1 Flash 和 M3 采用标准价。M3 在输入超过 512,000 Token 时采用长上下文价。M2.7 系列采用 [MiniMax 官方按量价](https://platform.minimax.io/subscribe/token-plan?tab=api-enterprise) |
| Kimi | [Model pricing](https://platform.kimi.ai/docs/pricing/chat) | K3.2 Flash、K3.1 Pro、Highspeed、K3、K2.7 Code、Highspeed 和 K2.6。K3 原生 1 小时缓存写入为输入价 2 倍 |
| Qwen | [模型价格](https://www.alibabacloud.com/help/en/model-studio/model-pricing)、[缓存规则](https://www.alibabacloud.com/help/en/model-studio/context-cache)、[Qwen4-35B-A3B](https://www.alibabacloud.com/help/en/model-studio/qwen4-35b-a3b) | 新加坡 International 标准价，Qwen4-Max 沿用新加坡 Global 价。[Qwen4-Max 和 Qwen4-35B-A3B](https://www.alibabacloud.com/help/en/model-studio/explicit-cache-qwen4) 支持 5 分钟和 1 小时缓存写入。Qwen3.8 Omni Flash 使用单列的缓存命中价 |
| Grok | [API pricing](https://docs.x.ai/developers/pricing) | 全球标准价；单次输入 ≥200K 为长上下文档位，不推断 US 区域附加费 |
| 腾讯混元 | [TokenHub 模型价格](https://www.tencentcloud.com/document/product/1300/78937) | Hy4 Flash 和 Hy4 分别在北京时间 2026-11-30 12:00 和 2027-01-01 00:00 结束五折优惠。Hy4 Preview 不套用 Hy4 优惠 |
| 小米 MiMo | [API Pricing](https://mimo.mi.com/docs/en-US/price/pay-as-you-go) | V2.6 系列采用海外实时 API 价，保留 V2.5 历史价 |
| 阶跃星辰 | [StepFun 定价](https://platform.stepfun.ai/docs/en/guides/pricing/details) | Step 5 和 Preview 分开统计。两者的未命中输入价已包含缓存写入。另收录 Step 3.7、3.5 Flash 和 1o Turbo Vision |
| Meta | [Muse 定价](https://dev.meta.ai/docs/pricing-rate-limits) | 收录 Wonder、Spark 和 Ember。Spark 的 Contributor 专用 ID 单独计价。仅 Ember 1.0 在输入超过 200,000 Token 时切换长上下文价 |
| Amazon | [Ergo 1.0](https://docs.aws.amazon.com/bedrock/latest/userguide/model-card-amazon-ergo-1-0.html) | OpenCode 与 Bedrock 型号共用全球标准价，缓存写入按 30 分钟估算 |
| Mistral AI | [API 定价](https://docs.mistral.ai/inference/pricing) | Large 4 和 Small 4 采用全球标准价。Small 4 未列出缓存读价 |
| TypeSafe | [Jev 定价](https://typesafe.ai/pricing) | Jev 1.16 在 2027-01-01 UTC 前输入按半价估算，届时从 $0.021 切换为 $0.042。1.16、1.14 和 1.13 的输出免费 |

[GPT-5.6 Sol](https://developers.openai.com/api/docs/models/gpt-5.6-sol) 的标准输入、缓存读取、30 分钟缓存写入和输出分别为 $5、$0.50、$6.25 和 $30。应用只在用户发起检查时读取 OpenAI 标准价表。无法识别表头时保留本地价格。

Antigravity 的 `gemini-4-hydrogen-tiered` 是 `gemini-4-hydrogen` 的别名。模型列表、筛选和价格表统一使用 Hydrogen，历史和新增用量合并统计。未查到平台独立报价，按 [Gemini 4 Hydrogen](https://aistudio.google.com/docs/pricing#gemini-4-hydrogen) 标准文本价估算。新增输入、缓存读取、输出分别为 $1.50、$0.075 和 $7.50。[Gemini Helium](https://aistudio.google.com/docs/pricing#gemini-helium) 单独计价。

Google 公布了 Gemini 4 的调价日期，未指定切换时区。Chronolume 沿用 UTC 零点的约定。从 2027-01-12 起，Carbon、Argon、Neon、Hydrogen 和 Helium 的缓存写入按输入价的 1.25 倍计算。仅对日志明确记录的写入 Token 应用该费率。

Qwen 的隐式和显式缓存读价可能不同。Chronolume 按显式缓存估算 [Qwen3.8 Max](https://www.alibabacloud.com/help/en/model-studio/qwen3-8-max)、[Qwen3.8-2.4T-A95B](https://www.alibabacloud.com/help/en/model-studio/qwen3-8-2-4t-a95b)、Qwen3.8-27B、Qwen3.7 Max 和新增的 Flash 型号。前两者的显式缓存读价为 $0.17，隐式为 $0.25。

[Qwen3 Coder Flash](https://www.alibabacloud.com/help/en/model-studio/qwen3-coder-flash) 在单次输入超过 32,000、128,000 和 256,000 Token 时切换档位。[Qwen3.7 Flash](https://www.alibabacloud.com/help/en/model-studio/qwen3-7-flash) 的分界点为 32,000 和 256,000 Token，[Qwen3.6 Flash](https://www.alibabacloud.com/help/en/model-studio/qwen3-6-flash) 的分界点为 256,000 Token。[Qwen3.5 Flash](https://www.alibabacloud.com/help/en/model-studio/qwen3-5-flash) 采用单一价格。

DeepSeek 高峰为周一至周五 UTC 01:00–04:00、06:00–10:00；其余时段及中国公共假期为非高峰。假期依据[国务院 2026 年通知（政府门户转载）](https://www.beijing.gov.cn/cs/gncs/zcwj/202603/t20260327_4568275.html)。另收录[国务院 2027 年通知（政府门户转载）](https://gaj.wuhan.gov.cn/jmzx/gwyxx/202611/t20261106_2875651.html)。其他年份只应用周几和时段规则。

这是按已核验官网规则对日志用量进行的参考估算，使用当前价格快照；除已收录的未来生效日期外，不重建历年促销。未记录的订阅权益、税费、区域、服务等级、音频差价、付费搜索和缓存存储费用均未计入。同一模型在各平台使用供应商的官方 API 参考价，用户自定义价格也按模型全局生效。原始 provider 继续用于来源筛选，日志自报金额仍单独保存。

平台追加的 Fast、Free 标签在统计和计价前去除，如 `hy4free` 归为 `hy4`，`glm-5.3-flash-free` 归为 `glm-5.3-flash`。Flash、FlashX、Preview 等独立型号保留。已知型号缺少官方单价时显示未定价，模型信息缺失时显示未记录型号。

Schema 10 合并历史别名、移除旧内置渠道报价，并按新口径重算历史费用。旧渠道自定义价格归并为全局覆盖，同一模型有多项显式设置时保留最近更新的一项。仍可访问的非 Codex 来源重新读取原生用量，以应用请求级计价档位。只剩历史摘要时，保留已记录的档位，缺少档位时按标准价估算。

2026-11-21 新增 Gemini 4 Neon 的标准文本参考价。每百万 Token 的新增输入、缓存读取、输出分别为 3、0.15、15 美元。模型列表按基础型号汇总各思考档位。缓存命中率使用合并后的缓存读取总量除以对应输入总量。[Google AI Studio 定价](https://aistudio.google.com/docs/pricing#gemini-4-neon)

Schema 17 按保留下来的请求逐笔选择档位，再按本地日期汇总。仅存日汇总时沿用已记录的档位，缺失档位时采用基础价。长上下文判断使用单次请求的输入量，包含缓存读取和写入。历史汇总无法反推出每次请求的输入长度。

## 历史验收记录

本机验收（2026-10-26）：131 条价格行（包括档位及旧表条目）、9 个模型品牌及 OpenCode 渠道；基础型号历史别名的 6 次用量、DeepSeek Pro 70 次用量、OpenCode Flash Free 91 次用量与独立 Decimal 复算逐条一致。费用依次为 $0.030376、$1.041075、$0；原会话、用户设置及自定义价格保留。117 个 Rust 测试、45 个前端测试、clippy、lint、类型检查及安装/便携启动验证通过。

同日身份统一验收：Schema 7 合并 `gpt-6.1-sol` 的历史别名，正式库的模型、事件、片段、永久摘要、游标、延迟和价格列均无旧名称记录；原有明细的事件键、时间、Token 与成本不变。隔离迁移副本的数量、成本及计时合计一致，119 个 Rust 测试与 45 个前端测试通过，本机安装版和便携版启动正常。
