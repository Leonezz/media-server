# YAMS 开发指南

本仓库是 Rust 2024、nightly 工具链的综合媒体服务器、客户端、流分析器与可视化控制台工作区。依赖版本在根 [Cargo.toml](Cargo.toml) 统一声明，工具链见 [rust-toolchain.toml](rust-toolchain.toml)，Lint 配置见 [clippy.toml](clippy.toml)。改动前先读涉及的设计文档、当前实现、上下游调用方和测试。设计文档的“现状”可能描述旧版本，示意代码也可能省略参数；执行约束以设计的契约和验收条件为准，对照现行接口落地，不保留历史兼容包装层。

## 开始改动前：路径追踪与全链路影响面评估

**新增语法、配置、协议行为或分析能力时**，先读 [Wire 语义与证据接入规范](docs/design/10-wire-codec-and-adapters.md#wire-semantics)。沿一条正常和一条失败或回退路径，确定谁定义含义、谁知道实际选择、谁有权提交，以及哪些信息只能在现场取得。下文第 6 节规定生产侧接入，第 9 节规定分析侧使用。

1. **追踪完整状态路径**：从一条真实输入追踪解码、决策、提交、交付和释放。明确哪一层独占可变状态，谁拥有唯一关闭权，什么事实才算提交成功。
2. **收敛同义策略、隔离协议语义**：相邻协议共用同一套约束实现（例如分片窗口、轨道计划、准入流程、交付驱动），协议专属语法与刷新规则留在各自模块。
3. **最小约束表达与彻底迁移**：选能静态表达不变量的最小模式。替换接口时同步迁移工作区内全部调用方与测试，彻底移除失效入口、重复逻辑、旧依赖与废弃开关；仅保留标准协议约定与真实互通要求。
4. **全链路影响面评估（强制检查项）**：YAMS 是跨端协同的复杂系统，新增或修改基础组件、编码/容器语法、传输状态、配置或观测字段时，必须逐层评估并同步闭环以下全部下游：
   - **基础原语与语法层**：`wire/`、`media-standards/`、`codec/*`、`formats/*`、`formats/iana`（完备常量/枚举、固定版次规范与条款引用、`WireInspect` 语法树、事务回填写出）。
   - **共享媒体与适配层**：`media-core/`、`stream-types/`、`adapters/*`、`proto/*`（有效配置、`MediaFrame::retained_bytes`、双向封装计划、精确时钟换算、跨格式互通矩阵）。
   - **服务端与流中枢**：`streamcenter/`、`relay/`、`servers/*`、`servers/utils`、`servers/signaling`、`yam_server/`（准入鉴权、代次与协商快照、GOP 回放与实时交付、主动拉推中继与按需回源、Engine/Driver、配置加载与生命周期）。
   - **客户端与命令行工具**：`clients/*`、`clients/utils`、`yam_client/`、`stun_client/`、`stun_server/`、`turn_server/` 及 `src/` 二进制入口（`DeliveryDriver`、`CredentialScope`、`Dialer`、`WireTap` 采集点、CLI 参数与推拉流管线）。
   - **媒体分析器与分析 CLI**：`analyzer/core`、`analyzer/inputs`、`analyzer/live`、`analyzer/playback`、`analyzer/display-source`、`analyzer/decode`、硬件显示后端 `analyzer/videotoolbox` / `analyzer/gstreamer`、`analyzer/runtime`、`analyzer/app`、`analyzer/tui`、桌面工作台 `analyzer/gpui`（`yams-analyzer`）与命令行工具 `analyzer/cli`（`yams-probe`）（格式探测与 `ingest`、跨层血缘 `lineage`、上下文状态时间线、`StreamDoctor` 规则、`FieldRegistry` 查询、解码与导出）。
   - **可观测性与 Web 控制台**：`observability/`、`servers/http` 管理/SSE/Prometheus 路由、`studio/` 前端控制台（`*Obs` Probe、快照/事件 schema、REST/SSE 游标与权限过滤、Studio TypeScript 类型、拉流客户端、拓扑里程碑与错误码映射）。
   - **文档、双语 README、官网 Landing Page 与示例配置**：评估新增或变更的功能、协议/编码支持矩阵、CLI 命令与参数、HTTP/REST/SSE 接口、配置字段或发布包产物是否影响用户与开发者文档，按需同步更新：
     - 中英双语首页 [README.md](README.md) 与 [README.zh-CN.md](README.zh-CN.md)（功能定位、工具选择表与快速上手命令须双语同步）；
     - 技术参考手册 [docs/reference.md](docs/reference.md)、相关 `docs/design/*` 设计文档与子系统架构文档（如 [Analyzer 架构](analyzer/ARCHITECTURE.md)）；
     - 官网静态站点 [landing/index.html](landing/index.html)（默认中文与 `data-en` 英文双语文案、功能/架构展示、`#packages` 下载清单）及交互脚本（`landing/app.js`、`landing/quickstart.js`、`landing/analyzer.js`、`landing/scene.js`）；
     - 默认示例配置 [config/config.example.ini](config/config.example.ini)（与 `AppConfig` 字段及默认行为保持一致）。
   - **CI 门禁与静态站点构建**：根 [Cargo.toml](Cargo.toml) feature 组合、[CI 依赖与特性检查](.github/workflows/ci.yml) 及 [GitHub Pages 构建检查](.github/workflows/pages.yml)。

## 代码分层、职责边界与基础能力下沉

### 架构分层与依赖红线

| 位置 | 拥有的职责 | 边界与依赖红线 |
| --- | --- | --- |
| `diagnostics/` | 类型化错误上下文、源码位置、脱敏报告、`FailureCount` 与过程宏 | 保留标准 `Error::source()`。严禁依赖 `tokio`、`tracing`、`observability`、`wire-codec` 或任何协议库 |
| `wire/` | 字节/位/文本零拷贝游标、单遍事务回填、EBSP/RBSP、CICP、通用 NALU 工具与 `WireInspect` 机制 | 核心不依赖异步运行时；`tokio-util`（`framed`）与 `quick-xml`（`xml`）必须按 feature 隔离 |
| `media-standards/` | 固定版次的国际标准与注册表文献目录，供 `WireSchema` 绑定精确规范版次与条款 | 仅依赖 `wire-codec`；标注规范出处不等于声称解析器已执行该条校验（见 [media-standards](media-standards/src/lib.rs)） |
| `formats/iana` | IANA 标准地址族、IP 协议号、MIME 媒体类型、RTP 静态载荷表与时钟率 | 纯常量与查表，无运行时或协议栈依赖 |
| `codec/*` | 编码语义、参数集、有效配置、样本单元与共享位流语法（`codec-common`、`codec-h26x` 等） | 不处理传输、容器路由、`media-core` 或 `stream-center` |
| `formats/*` | 报文、容器、清单的纯语法、字段约束、常量枚举与读写 | 生产与检查共用语法；保持纯格式可独立无运行时构建，不依赖 `media-core`、`stream-center` 或 `tokio` |
| `media-core/`、`stream-types/` | 前者负责 `MediaFrame`、`retained_bytes` 与 `Ordered`/`Live` 交付策略；后者负责流身份、轨道、回放与选层值 | 无运行时依赖；共享值不持有连接、协议会话、编解码路由或鉴权凭据 |
| `adapters/*` | 格式与 `MediaFrame` 的双向映射、不可变封装计划、时钟换算与 SDP 轨道绑定 | 严禁依赖 `stream-center`，不打开文件或建立网络连接 |
| `proto/*`、协议私有 `engine` | 同步 Sans-I/O 协议状态机、合法转换、动作与期限 | 双端确有共享语义才提取到 `proto/`；不持有 Socket、任务或中心资源 |
| `streamcenter/` | 发布代次、注册、订阅、时间线、GOP 回放、切层、PLI 合并与分发 | 只接收类型化业务输入；路由、原始参数、SDP 与协议格式留在入口层 |
| `relay/` | 受监督的跨节点主动拉流回源（Pull → `Publication`）、主动转推（`Subscription` → Push）、重试与按需回源租约 | 依赖 `clients/*` 与 `stream-center`；客户端不依赖中心，中心不感知远端地址或路由规则（见 [stream-relay](relay/src/lib.rs)） |
| `servers/*`、`servers/utils`、`servers/signaling` | 协议入口、准入鉴权、参数规范化、共享 TCP 接受循环、会话驱动、错误映射与清理 | 复用 `server-utils`；`webrtc-signaling` 隔离 HTTP 与 WebRTC，不依赖 `stream-center` 或 Axum；避免跨协议复制控制循环 |
| `clients/*`、`clients/utils` | 客户端拨号、TLS、凭据范围、交付驱动、WireTap 与会话推进 | 复用 `client-utils`，保持各协议客户端最小 feature 可独立构建 |
| `observability/` | 无锁指标/滑窗/状态槽、实体注册表、事件环、OTLP 导出与 CPU 采样 | 默认可关闭（No-op）；关闭观测不得改变业务控制流、资源身份或统计语义 |
| `analyzer/*` | `core`（不可变会话、索引与查询）、`inputs`（读取器/分析器/检查与导出）、`live`（实时采集）、`playback`（解码与显示契约）、`display-source`（显示重放定位）、`decode`（音视频解码后端）、`videotoolbox`/`gstreamer`（硬件显示后端）、`runtime`（重任务调度）、`app`（无头工作台状态）、`tui`（终端交互）、`gpui`（`yams-analyzer` 桌面端）、`cli`（`yams-probe`） | `core` 与 `cli` 不强制链接解码器重依赖；分析能力独立于 AI 与 UI；基础协议/编码 crate 严禁反向依赖 `analyzer/*` |
| `studio/` | Web 实时流媒体控制台（拉流客户端、拓扑、里程碑、事件/指标订阅与错误呈现） | 与服务端 REST/SSE 游标、参数语法及权限范围保持严格一致 |
| `yam_server/`、`yam_client/`、`stun_*`、`turn_server`、`src/` | 配置合并、依赖装配根、命令行与推拉流管线、信号处理与进程退出码 | 库接收最小依赖集；宿主独占全局 Runtime、日志 Subscriber 与信号 |
| `landing/`、`docs/`、`README*.md`、`config/` | 官网 Landing Page、技术参考与设计规范、中英双语 README 及默认配置示例 | 与实际协议/编码能力、CLI 参数、`AppConfig` 字段、发布包清单及 Studio 嵌入契约严格一致；中英文（`README.md` / `README.zh-CN.md`、`landing/index.html` 的中文与 `data-en`）同步维护 |

### 标准语法与通用原语下沉原则

国际标准定义或跨编码、跨容器广泛复用的语法解析、编码与码表原语，**必须下沉到基础组件统一实现并验收，严禁在业务、容器或单编码 crate 中手写私有副本**：

- **`wire/`**：字节/位/文本游标、单遍事务长度回填（[byte_writer.rs](wire/src/byte_writer.rs)）、变长整数（ULEB128、QUIC VarInt）、ITU-T H.264/H.265 **EBSP/RBSP 防竞争字节转义/去转义与物理位映射**（[ebsp.rs](wire/src/ebsp.rs)、`RbspBitReader` / `rbsp_bits`）、通用长度前缀 NALU 工具（[nalu.rs](wire/src/nalu.rs)）、ITU-T H.273 **CICP 色彩码点**（[cicp.rs](wire/src/cicp.rs)）。
- **`codec/h26x` 与 `codec/common`**：H.26x 家族共享的 Annex B 起始码扫描、无拷贝长度前缀 NALU 迭代、AUD / SEI / User Data RBSP 解析统一下沉至 [codec/h26x](codec/h26x/src/lib.rs)；跨编码共享的 `VideoConfig` / `AudioConfig`、参数集一致性校验、采样率/声道与纳秒媒体时间沉淀在 [codec/common](codec/common/src/lib.rs)。
- **`formats/iana`**：地址族、IP 协议号、MIME 媒体类型、RTP 静态载荷表与时钟率统一引用 [formats/iana](formats/iana/src/lib.rs)。
- **双端公共运行能力**：服务端共享 TCP 接受循环（[tcp.rs](servers/utils/src/tcp.rs)）、参数规范化（[params.rs](servers/utils/src/params.rs)）与准入服务（[auth/mod.rs](servers/utils/src/auth/mod.rs)）放在 `servers/utils`；客户端共享 `Dialer`（[dial.rs](clients/utils/src/dial.rs)）、HTTP 单源与凭据范围策略（[policy.rs](clients/utils/src/http/policy.rs)）、[`DeliveryDriver`](clients/utils/src/sink/driver.rs) 与 [`WireTap`](clients/utils/src/tap.rs) 放在 `clients/utils`。

按可变状态所有权、变化原因与测试边界拆模块。`lib.rs` 仅声明必要的公开入口，内部实现优先私有或 `pub(crate)`。当一个文件同时管理注册表、等待者、传输输出和任务退出时，把职责分开。大型测试按行为或协议分组并复用 fixture。不要按行数机械切分，也不要为复用少量语句引入万能 trait、全局注册表或动态事件总线。

## 从哪里开始迭代

- **新协议**：对照 [RTMP Engine](servers/rtmp/src/engine/session_engine.rs) 和 [Session](servers/rtmp/src/session.rs) 划分纯状态机与异步驱动。独立请求优先用函数或 Tower Service。HTTP 流式输出参考 [HTTP-FLV Body](servers/http/src/sessions/httpflv/session.rs) 按需拉取，避免额外的无界生产任务。
- **新编码或容器**：先在基础层完备定义常量/枚举、有效配置、样本表示与统一的 `WireInspect` 语法，再沿“输入定界解析 → `Adapter` 双向映射与时钟换算 → 输出协商与初始化数据派生 → `StreamCenter` 回放/切层 → `yam_client` 推拉流 → `Analyzer` 摄取/血缘/Doctor 规则”逐段闭环；无法表示的组合在交付前明确拒绝。参考 [Wire 契约](wire/src/traits.rs) 和 [FLV 单一解析入口](formats/flv/src/tag/reader.rs)。
- **新公共能力或分析能力**：先确定策略归属再复用机制，例如客户端 [DeliveryDriver](clients/utils/src/sink/driver.rs)、中心 [Publication / Subscription](streamcenter/src/events/ownership.rs)、信令交接 [OpenHandoff](servers/signaling/src/handoff.rs)、分析模型 [analyzer-core](analyzer/core/src/lib.rs) 与 [Analyzer 架构](analyzer/ARCHITECTURE.md)。不要在各协议或 UI 层再造同义版本。
- **面向用户的对外变化**：上述新增协议、新编码/容器或新能力若涉及对外功能、CLI 参数、配置项、接口或支持矩阵变化，同步评估并更新 [docs/reference.md](docs/reference.md)、[README.md](README.md) / [README.zh-CN.md](README.zh-CN.md)、[config/config.example.ini](config/config.example.ini) 与 [landing/](landing/index.html)。

## 模式选择与必须保持的契约

### 1. 类型约束、常量枚举与构造配置 · [Topic 03](docs/design/03-construction-and-validation.md)

| 场景 | 首选做法 |
| --- | --- |
| 输入已合法，组合不会失败 | `new`。单个独立可选能力用消费自身的 `with_*` |
| 需要校验的值或固定组合 | `try_new` / `TryFrom`。用私有字段、新类型、`NonZero*` 和带数据的枚举消除非法状态 |
| 多个可选项、重复项或跨字段约束 | Builder 接收必填项，立即可判定的错误在添加时返回，`build` / `finish` 做最终组合校验。只有默认值确实合法才实现 `Default` |
| 前一阶段完成才能操作 | 用独立类型表达阶段（Typestate），如 `Prepared*`、`AuthorizedRequest<T>` |
| 文件、环境变量和 CLI 输入 | 按 **默认值 < 配置文件 < 环境变量 < 显式 CLI** 合并至私有 `RawAppConfig`，再受检转换为 `AppConfig`（保留 `field` 与 `origin`，区分显式 `false`/`0` 与未提供）。库、CLI 与反序列化共用同一组约束 |

- **常量与枚举必须准确完备定义**：协议、容器与编解码规范中的所有类型码、标志位、版本、状态码、错误码、载荷类型、同步字/魔数及尺寸/长度上下限，必须对照标准定义为具名常量、强类型枚举或受检新类型，**严禁在解析、封装或状态分支中直接手写裸魔法数字或裸字符串**。枚举须完整覆盖规范已知项，并显式区分：
  - **已知合法项**；
  - **允许前向兼容的保留/未分配项**（如 `FutureReserved(ValidatedCode)`，无损保留原始码值以支持准确重编码与检查展示）；
  - **规范禁止项（Forbidden）**（解析时立即拒绝）。
  统一实现 `TryFrom` / `From` 与 `#[derive(InspectLabel)]`（参照 [CICP 码点](wire/src/cicp.rs) 和 [VP8 帧头](codec/vp8/src/frame.rs)）。
- **单一事实来源与两阶段准备**：可由集合长度或子结构推导的计数与标志位不在业务对象中重复存储；所有构造、反序列化与修改路径遵守同一组约束，避免入口拒绝、库内静默改值。在分配大缓冲、绑定端口、发请求或打开输出文件前完成纯数据静态校验；可能失败的资源变更遵循 `Plan → Prepare → 同步无 I/O Commit`（如 TURN Allocation、服务 `prepare()`）。

### 2. 请求上下文、准入鉴权与中间件边界 · [Topic 02](docs/design/02-request-context.md) · [Topic 05](docs/design/05-admission-and-middleware.md)

- **单次有序解析与唯一参数语法**：入口按协议保留有序键值对解码一次（禁止先收集为 Map 再查重），拒绝空值、重复、冲突、未知键和超长值。应用自定义播放参数只保留唯一规范写法（`tracks`、`replayGops`、`layer`、`flv`）。严格分离可信连接产生的 `RequestMeta`、短期借用的 `AuthCredential`、类型化意图（`PublishIntent` / `PlayIntent` / `DescribeIntent` / `ResourceIntent` / `ManagementAction`）、`PlaybackOptions` 与协议局部参数（SDP、Transport、FLV 模式不入中心）。原始签名材料只借给验证方。
- **固定准入顺序与显式访问模式**：装配根显式指定访问模式（`LocalDevelopment` / `PublicPlayback` / `Authenticated` / `Custom`，禁止隐式 noop 放行）。先做有界路由、分通道容量（建会、长流、推流、控制、删除、查询、剖析各自独立 `Semaphore`，为删除和清理保留名额）和 `AdmissionService` 认证授权，再做受限正文读取（如 SDP）与昂贵协商。鉴权成功移动同一载荷生成 `AuthorizedRequest<T>` 与携带单调 `expires_at` 及受检 `PublicAttributes` 的 `Grant`；改变流、层、动作、ICE 重启或扩大范围必须重新授权并继承最早到期时间；**非法或冲突凭据必须直接拒绝，严禁降级为匿名**。
- **Tower 定位、客户端作用域与脱敏红线**：HTTP 独立请求用 Axum 提取器和 Tower `Service` / `Layer`（`poll_ready` 与 `call` 必须在同一服务实例上执行，入口绝对期限经 `timeout_at` 共享），长流响应将配额许可移交给 `Body` 直至 EOF、出错或 Drop；Hyper 负责 HTTP 传输。长连接由专用状态机驱动，可替换的认证/授权规则用 Strategy 或纯函数，逐包/逐帧热路径不装中间件链。客户端复用 `clients/utils` 的 HTTP、拨号、TLS 与 `CredentialScope`，约束重定向、401 重试、清单子资源、PATCH/选层和唯一一次有界 DELETE。所有可能承载敏感信息或大载荷的类型手写安全 `Debug` 投影；错误、`Debug`、指标、追踪、快照与 SSE 严禁暴露凭据、签名 URL、私钥、服务端私有 ICE 凭据、原始 SDP 或媒体载荷。

### 3. 资源所有权、生命周期状态机与内部通信 · [Topic 01](docs/design/01-stream-ownership.md) · [Topic 08](docs/design/08-typed-command-services.md)

- **用类型系统与 RAII 管理生命周期**：严禁依赖散落的布尔标志、`Option` 组合与复杂条件分支追踪资源状态。严格区分**可克隆的身份/命令句柄**（`StreamIdentifier`、`PublicationId`、`PublicationKey`、`SubscriptionId`、`TrackRevision`、`StreamCenterHandle`、`WebRtcSignaling`）与**不可克隆的唯一资源所有者**（标注 `#[must_use]` 的 [Publication / Subscription](streamcenter/src/events/ownership.rs)、[OpenHandoff](servers/signaling/src/handoff.rs)、观测 `NodeGuard`、配额 Permit、`PendingAllocations`）。移动对象即转移唯一释放权：
  - 阶段转换用独立类型（Typestate）和受控状态机表达：未准备完成不暴露运行方法，未授权不暴露业务载荷，未领取（`Offered`）不交付媒体或发布成功事件。
  - 准备期资源由局部所有者或 RAII Guard 持有，出错或取消时自动逆序释放。运行期资源正常退出调用显式异步关闭（如 `Publication::close(self).await`、`Subscription::close(self).await`）等待排空与中心确认（确认后才允许立即同名重推）；异常取消或断开由 `Drop` 同步非阻塞兜底（**严禁在 `Drop` 中阻塞等待网络或 `tokio::spawn` 无主任务**）。每个操作只清理实际取得的资源，文件输出同理。
- **发布代次与原子协商提交**：仅跟随当前流用 `SubscribeRequest::current`，锁定同一发布代次用 `same_publication`，依赖协商快照用 `negotiated`（携带 `NegotiationSnapshot` 与 `Exact` / `ConfirmAnnouncedCodec` 校验轨道版本与 RID，禁止跨 RID 横向比较版本号）。源内校验代次/版本、冻结回放视图与登记订阅必须连续串行执行，过期条件返回 `PublicationChanged` / `NegotiationStale`，绝不回放、登记、发 PLI 或静默降级为 `Current`。派生资源、缓存、异步回执、选层和清理均核对完整实例代次键，杜绝同名重推、窗口重建和迟到操作覆盖新状态。
- **类型化命令服务、二阶段交接与预付清理配额**：同一所有者内直接调用；跨任务通信使用有界类型化句柄 + 一次性 `oneshot` 回复（无动态 `ServiceBus`）。WebRTC 建会采用 [`OpenHandoff`](servers/signaling/src/handoff.rs)（`Preparing → Offered → Claimed | Revoked`）：`take_reply` 将 SDP 与 `Bytes::from_owner` 绑定的字节信号量许可一并移交 HTTP Body，`claim(self)` 在无 `.await` 的同步临界区内核对代次、期限与源有效性后提交；无人读取、构造失败或超时立即撤销并释放媒体资源。命令继承上游单调绝对期限，提交后超时或断连返回 `OutcomeUnknown`，**严禁对有副作用的操作自动重试**。`StreamCenter` 与每个 `StreamSource` 各用一条物理有界 FIFO，将普通命令配额（`B₀` / `B`，满载即刻 `try_send` 返回 `Busy`）与注册时预付的一次性 `CleanupTicket`（`K₀` / `K` / `P` / `Stop`）分离计费，保证拥塞时退订与停源永不丢弃、不被后续查询越过。最新快照用 `watch`（先订阅再一致检查状态，通知仅唤醒），历史事实用有界有序事件，媒体走专用交付通道。

### 4. 协议引擎、会话驱动与媒体交付 · [Topic 04](docs/design/04-media-delivery.md) · [Topic 07](docs/design/07-protocol-engine-and-driver.md)

- **Sans-I/O 引擎与单所有者驱动**：有状态协议优先采用纯同步 `*Engine`（接收输入、带代次的外部完成结果与显式单调 `Instant`，返回事件、待写切片与下次期限，不持 Socket、任务或中心资源）。`Driver / Session` 独占推进权，按协议保留三类驱动：连接状态机、无状态报文引擎与框架按需轮询 `Body`。分片、重传、重载、切层各有一个所有者，严禁持 Engine 锁跨 `.await`。
- **单轮公平推进、双层预算与时钟纪律**：每轮按“检查停止与到期 → 轮转推进网络读写、外部回执、控制与媒体（各受单轮步数/字节/帧数预算限制，耗尽则保留游标并协作让出执行权） → **在所有状态变更与发包（如 QUIC `poll_transmit`）结束后重新计算全部适用期限的最小值**”的顺序执行。连接与共享端点层分别设软水位（控制拉取暂停）和硬上限（超限立即报错，保留控制与清理容量）。生产环境取同一单调时钟，墙钟通过显式锚点传入；严格区分建连期限、读空闲、写停滞（仅底层实际接受正数字节才续期，新入队与 Pending 不续期）、最老排队项年龄（`queued_at` 永不因重排或重试重置）与授权/停服绝对期限。
- **权威写游标与真实传输提交点**：TCP/TLS 保留单一权威写游标，精确推进 `Ok(n)`，非空输入返回 `Ok(0)` 立即按 `WriteZero` 终止；多步不可重建操作跨 `select!` 保存状态。UDP/RTP/QUIC 仅在整包被传输层接受或 TCP 游标越过完整交错包边界后，才提交 RTP 发送统计与重传历史；QUIC `Transmit` 提取后不再回滚状态机。
- **媒体交付预算、回放交接与直播恢复**：各级积压按 `QueueLimits { max_frames, max_bytes, max_age }` 与 `MediaFrame::retained_bytes()`（含配置参数集堆开销、元数据与分片描述符）硬上限计费。`StreamSource` 注册时原子冻结 `ReplayCursor`（截止单调序号 `N`）并衔接 `> N` 的有界实时队列，不重不漏，慢订阅者绝不阻塞源。`Ordered` 保留完整有序前缀，缺段、过载与截断显式返回；`Live` 由 `media-core` 的 `LiveBacklog` 按代次、RID 与配置版本在有效配置和关键帧边界裁剪恢复（裁剪时同步使旧 `ReplayCursor` 失效），确认视频轨后即使静默也维护关键帧恢复超时，纯音频独立按媒体时间/帧数/字节滚动，源端按发布与 RID 合并 PLI（`Idle → Pending → CoolingDown`，成功投递后才冷却）。客户端统一复用 `SessionOptions`、`DeliveryDriver`、`FrameSink` 与 `SequencedMediaFrame`，分批解复用并推进 `poll_ready / start_send / poll_flush`；上游在产生合法前缀后失败时用 [`settle_delivery`](clients/utils/src/sink/driver.rs) 先排空前缀，**始终返回首个上游根因错误**。

### 5. 编解码、容器封装与时基换算 · [Topic 10](docs/design/10-wire-codec-and-adapters.md)

- **先定界后解析与原子回填写出**：完整记录用 `decode_exact`（拒绝尾随字节），允许剩余输入时用 `decode_prefix` 并处理余量，自定界帧实现 `WireFrame::peek_frame_len`（追加任意后缀不得改变长度；RTCP Compound 等非自定界包禁止实现 `WireFrame`）。区分等待更多、截断与非法输入；分配或循环前先校验长度、嵌套深度、计数、整数运算与累计预算。内存缓冲写出使用 [`ByteWriter::transaction`](wire/src/byte_writer.rs) 与 `try_with_*_len` 单遍派生回填长度，失败自动 `truncate` 回滚至原前缀且不提前提交封装状态；已移交网络的字节与序号保持真实进度，绝不简单回退。
- **单一有效配置与显式轨道计划**：`VideoConfig` / `AudioConfig` 在构造边界一次校验参数集一致性；目标 `Adapter` 对每条轨道和层使用同一份不可变封装计划生成初始化数据（如 `avcC` / `hvcC` / `av1C` / Catalog `initData`）、编解码声明、内联属性与样本字节（严禁声明 1/2 字节宽度却固定写 4 字节样本，严禁生产路径盲猜 Annex B / AVCC）。配置切换与依赖样本有明确边界，等待、跳过、丢失与失败可区分，拆包错误保留轨道与偏移，严禁用空数组静默吞掉损坏样本。
- **精确媒体时钟与统一 RTP 轨道**：公共媒体时间保持纳秒精度，区分 DTS、PTS、有符号合成偏移、媒体时基与单调期限；在目标边界使用宽整数（如 `i128` 固定锚点比例四舍五入）一次换算并检查溢出，严禁逐帧截断累加漂移。FLV / Enhanced RTMP 合成偏移按有符号 24 位整数（`-8_388_608..=8_388_607`）读写与符号扩展。无时间戳对象（如 MoQ LOC 省略 PTS）仅在同轨起点已知、连续且可由包头确定采样时长（如 Opus）时逐轨推导，缺口或未知时长立即停止推导。RTP 在同一 SDP 媒体段内按 PT 关联 `rtpmap` 和 `fmtp`，经 [RtpTrackSpec](adapters/rtp/src/sdp.rs) 校验（区分主编码与 `apt` 关联的 RTX）；收发沿用选定参数。时间戳按访问单元（AU）确定（同一 AU 分片时间戳相同、仅末片置 Marker，配置更新不消耗序号），序号按包推进，MTU 逐层精确扣除 CSRC、扩展、保护开销、填充与分片头。接收侧按轨道、主 SSRC 与会话代次维护单一重排与重组窗口（RTX 恢复后进入同一窗口），放弃缺包交付后续帧时立即为新缺口安排期限。

### 6. Wire Inspect 统一语法解析与完备建模 · [Topic 10](docs/design/10-wire-codec-and-adapters.md) · [Analyzer 架构](analyzer/ARCHITECTURE.md)

`wire/` 提供游标和追踪机制，`formats/*`、`codec/*` 各自描述本层语法。**每个已消费的比特都有明确归属，每个读取的字段都能定位回原始输入。** 这项能力随基础库交付，用所属 crate 的测试验收。

- **强制统一语法入口**：工作区内所有协议报文、容器结构、清单与编解码语法元素的解析，**必须统一接入 [游标契约](wire/src/inspect/mod.rs)**，普通生产解析入口直接委托同一份泛型解析函数。新增游标操作时同时实现普通与追踪路径；相同输入、上下文和限制下，两者的值、已提交输入长度、余量、错误类别及失败位置须完全一致：
  - **字节**：实现 `WireInspect::decode_wire<C: ByteCursor>`（依赖外部上下文时用 `WireInspectWith<Ctx>`），令 `WireDecode::decode` 调用 `Self::decode_wire(reader)`（见 [FLV Tag](formats/flv/src/tag/reader.rs)、[AVCC 样本](codec/h264/src/avcc.rs)）。
  - **位**：实现 `BitInspect` / `BitInspectWith` 或共享 `BitCursor` 函数，用 `msb_fields`、`lsb_fields`、`msb_bits` 或 `rbsp_bits` 进入子结构，逐个读取标志和位段，严禁读整块整数后私自掩码拆字段（见 [VP8 帧头](codec/vp8/src/frame.rs)）。
  - **文本**：`TextInspect::parse_text` 与 `inspect_text` 共用 `decode_text`（`FromStr` 直接委托 `parse_text`），用 `TextCursor` 的 `scope_str`、`record_str`、`try_map_str` 记录原文 UTF-8 字节子切片，禁止从规范化文本或首次匹配位置反推（见 [SDP `rtpmap`](formats/sdp/src/attributes/rtpmap.rs)）。
- **完整强类型字段定义优先，严格收紧 `#[wire_transient]`**：
  - 使用 [WireSchema](wire/macros/src/lib.rs) 派生 `Self::F` 和 `Self::SCHEMA`，读取时传入字段句柄（如 `c.u16_be(Self::F.length)?`），保留稳定语法名、原始类型与单位；条件字段按实际分支记录，重复项用 `scope_indexed`，组合结构用 `scope` / `#[wire_scope(...)]`，有长度边界的子记录用 `sub_bytes` 并在闭包返回前显式处理子游标余量。
  - 规范中凡具独立语义的语法元素（头部字段、标志位、版本、profile/level、量化/滤波/参考参数、子结构、扩展头等），**默认必须在 Rust 结构体或枚举中完整定义为强类型字段（`FieldRole::Stored`）**。**严禁用空结构体堆砌 `#[wire_transient(...)]` 只留树节点而丢弃类型化字段**，也严禁用跳过、裸切片另读或整段不透明 `payload` 掩盖本层已知语法。
  - **允许使用 `#[wire_transient(...)]` 的唯一例外**：
    1. **避免语义重复与双份事实来源**：该长度前缀、元素计数或存在性判别位已由集合/切片长度（如 `Vec::len`、`Bytes::len`）、枚举变体判别式或 `Option<T>` 唯一表达（例如 [AVCC `nalu_length`](codec/h264/src/avcc.rs)），重复存储会破坏构造一致性；
    2. **固定语法字面量与纯物理填充**：固定魔数/同步码（如 `0x9D 0x01 0x2A`）、文本分隔符（空格、`/`、`:`、CRLF）、规范定义无业务含义的恒定保留填充位或字节对齐尾位（padding / RBSP stop bit）。
  - 零位派生值用 `#[wire_computed(...)]` 和 `computed`，不得替代原始字段。未知扩展、加密内容或属于另一层的载荷保留明确的原始范围及可用类型/长度/上下文，供独立解析。
- **校准位坐标、连续性与双路径一致性**：[BitSpan](wire/src/inspect/tree/span.rs) 使用相对本树原始输入的半开区间 `[start, end)`，按实际字节序、位序、符号与变长编码读取。RBSP 保留物理位置、`0x03` 转义表和逻辑 `effective_bits`，禁止用去转义下标冒充原始偏移。连续原始子切片用 `mount_subtree_here` 按真实起点挂载（偏移只换算一次）；Base64/解压等转换数据用 `attach_decoded_to_last` 保留独立字节域；分片重组逐段保留来源，禁止把不相邻区间合成连续物理范围。用 `try_map_*` 把非法值定位到具体字段，失败保留已解析前缀与诊断，区分 `Invalid` 与 `Truncated`（诊断可覆盖尝试读取但未提交的字节，不可借下一记录补齐）。影响接受或拒绝的校验全部放在共享路径；`C::TRACING` 仅控制附加解释，关闭时不建树、不分配或格式化；附加解释失败或[检查树预算](wire/src/inspect/tree/builder.rs)耗尽时显式报告，不改变业务结果与游标进度。
- **库内验收必测三步法**：同时断言 `InspectReport` 的 `parsed` 与 `tree`：
  1. 用独立字节向量或规范样例，通过 [`find_by_path` 和 `node_at_bit`](wire/src/inspect/tree.rs) 正反向核对字段值、索引、位范围与原始切片；
  2. 对未裁剪的成功输入逐层检查父子包含与同层顺序消费无空洞、无重复计数（单独核对 `0x03` 转义，排除零位派生值与附加解释）；
  3. 覆盖分段输入、逐处截断、非法值、尾随数据与写出再读；完整记录对照 `decode_exact` 与 `inspect_bytes`，前缀对照 `decode_prefix` 与 `inspect_prefix` 的余量，失败断言具体节点状态、诊断范围及保留前缀（如 [AVCC 样本](codec/h264/src/avcc.rs) 截断回归）。

#### 新功能的语义与证据接入

按改动涉及的环节执行 [Topic 10 第 8 节](docs/design/10-wire-codec-and-adapters.md#wire-semantics)。其中的逻辑模型说明需要区分的信息。先用现有接口和领域类型实现，不要求为简单字段建图、引入同名框架或逐字段手写采集调用。

- **定义与取值**　把稳定定义键、简明含义、编码、单位、值域和固定版次出处放在原类型或生成它的宏上。标准定义只写规范含义，项目自有定义明确标为 `local`。值表、解析校验与写出复用同一份领域定义。区分原始码、按语法规范化的值和最终采用值。表中未命中、保留、禁止、实现回退和未执行校验不得混淆。详见[定义规则](docs/design/10-wire-codec-and-adapters.md#wire-definitions)。
- **语法与计算**　字段角色与值来源分开建模。能直接读取的沿用游标。复用子语法、分支判别、多段组合、缺省及候选选择由执行它们的操作保留带角色的实际输入、结果和失败位置。互斥或条件必需的字段优先用枚举和受检构造表达。`skip`、枚举载荷、元组项及宏产物逐项核对承载处，禁止为凑覆盖而重复消费或伪造节点。探测和错误重放不能重复提交效果。参见[操作示例](docs/design/10-wire-codec-and-adapters.md#wire-operations)。
- **身份与绑定**　定义键可复用，实例限定到快照、检查、字节域和出现序号。`NodeId` 只在本树有效。区分更新尝试、已生效版本和消费者的实际绑定，保留作用域、代次和记录内顺序。显式值与缺省值即使相同也须能区分。禁止按同名、值相等、时间相邻或最后一次声明反推来源。参见[身份约定](docs/design/10-wire-codec-and-adapters.md#wire-identities)和[状态绑定](docs/design/10-wire-codec-and-adapters.md#wire-bindings)。
- **运行时事实**　由状态所有者在[真实提交点](docs/design/10-wire-codec-and-adapters.md#wire-commit)保留现场决定。复用已有对象和批次传递来源，区分触发者、贡献者和所用配置。调用结果、已提交效果、输出、刷新、远端确认与释放分别取证。空返回或失败仍可能伴随到期清理，候选和已回滚变更不得记为生效。
- **解释与退化**　可重建的细节按需展开，现场记录须有界、脱敏。关闭采集不得改变业务或引入建树、分配及格式化开销。预算不足和引用失效显式报告[证据缺口](docs/design/10-wire-codec-and-adapters.md#wire-evidence)，不得当成字段缺席、计数为零或检查通过。Analyzer、CLI、UI 和 AI 复用类型化事实与通用关系，禁止按字段名、标签或协议特判重新实现生产侧的解释和选择规则。

### 7. 错误设计、诊断传播与快速诊断日志 · [Diagnostics](diagnostics/src/lib.rs)

新增或修改失败路径时，从出错点追到最终处理者，每层补上只有本层知道的事实。评审时必须能回答：失败了什么、在哪里失败、哪次操作受影响、谁决定恢复或结束、在哪里能查到这次失败。参照 [诊断接口](diagnostics/src/lib.rs)、[RTMP 错误定义](servers/rtmp/src/errors.rs) 与 [截断 NALU 的跨层测试](wire/tests/diagnostics.rs)。

- **按处理方式建模错误**：模块用 `thiserror` 定义 `*Error` / `*Result`。调用方需区分的取消、超时、截断、非法输入、协商陈旧、过载、部分提交、`OutcomeUnknown` 必须能按类型或变体匹配。完整保留原始 `Error::source()`（支持 `yams_diagnostics::find_source::<T>` 向下转型），严禁用 `to_string()`、`format!` 或通用 `Other(String)` 替代已有错误，严禁解析错误文案决定重试、协议响应或退出。回滚与清理失败单独记录，始终保留并返回触发清理的首个错误。
- **在语义边界用 `yams-diagnostics` 补全错误链与上下文**：启用 `yams-diagnostics = { workspace = true, features = ["macros"] }` 和 `ResultExt`，将 `#[with_context]` 写在 `#[derive(Debug, thiserror::Error)]` 前；每个标记的单元变体各自生成 `#[source] ContextError`，保留独立业务变体，禁止把所有失败收进单一 `Context` 变体，禁止对 `#[context]` 变体使用 `#[error(transparent)]`。

| 失败路径 | 要求 |
| --- | --- |
| 首次发现错误 | 保留实际值、预期值、单位和输入偏移等事实；需记录创建位置时在 `#[track_caller]` 构造函数保存 `SourceLocation::caller()`，经 `Reason::with_origin` 传出（源码行号与输入偏移分开记录） |
| 单一来源唯一对应上层变体 | 用 `#[context(from = LowerError)]`（透传已审查诊断加 `diagnostic`），直接 `?` 或 `.await?` 捕获调用点，禁止 `map_err(UpperError::from)` 丢失位置 |
| 同一来源对应多种操作 | 各变体标 `#[context]`，用 `.at(AdapterError::DecodeVideo)?` 或 `.diagnose(...)` 选定变体并记录位置 |
| 本层掌握额外定位事实 | 用 `.ctx(Variant, \|e\| frame!("op", track_id, ...).with_reason(e.diagnostic()))?` 在失败闭包内惰性补充轨道、阶段、序号、已写字节等事实；成功路径严禁提前格式化、复制载荷或构造诊断字段 |
| 同类型向上传递 | 无新信息直接 `?`；需区分调用点用 `.here()?`（普通同类型 `?` 不会自动加记一层） |

- **按照快速诊断标准在决策边界单点输出日志**：中间层继续返回 `Err` 时严禁重复打印；请求、会话、脱离调用栈的后台任务或进程宿主等**最终处理者必须处理并仅输出一次**（严禁用 `let _ =`、`.ok()`、空分支或默认值静默吞掉意外错误；可忽略的结果须能说明原因与资源状态）。每条故障日志须满足**快速排障五要素**：
  1. **操作与阶段（What）**：稳定的 `operation` 命名（如 `"rtmp.finish_play"`、`"app.startup"`）与具体处置结论，禁止只写 `"failed"`；
  2. **资源与实例身份（Who / Where）**：可公开的关联键（`session_id`、`publication_id`、`subscription_id`、`stream`、`track_id`、`service`、`stage`）；
  3. **原因码与调用链（Why）**：通过 [`log_failure!`](diagnostics/src/report.rs)（内部先检查 `tracing::enabled!` 再调 `DiagnosticReport::capture`）输出稳定 `code`、上下文帧字段、`file:line` 源码链与 `truncated` 标志；Tokio 任务退出统一用 `log_task_exit!`（禁止直接打印可能含 panic 载荷的 `JoinError`）；
  4. **级别与影响边界（Impact）**：预期取消、正常 EOF、等待更多输入与常规拒绝用 `debug!` 或仅计数；降级、丢弃恢复与前缀排空次级失败用 `warn!`；意外终止、启动失败、重试/预算耗尽与不可恢复故障用 `error!`；
  5. **幂次限频与累计量（Volume）**：逐包、逐帧或循环中可能重复触发的异常绑定所有者内 [`FailureCount`](diagnostics/src/report.rs)，仅在 2 的幂次（`1, 2, 4, 8...`）输出并携带累计次数，既保留首次故障现场又避免刷屏。
- **脱敏与失败路径验收**：严禁直接输出未经审查的 `%err`、`?err`、整条原始源链、请求、凭据、签名 URL、原始 SDP 或媒体载荷；静态字符串也须审查，对端只收协议允许的安全错误信息。用真实失败输入断言上层变体、`find_source` 向下转型、关键字段与调用位置；涉及日志时用 `yams_diagnostics::testing::LogBuffer` 断言单次输出、预期退出不误报、敏感样本零出现。

### 8. 可观测性全节点覆盖与服务装配生命周期 · [Topic 06](docs/design/06-observability.md) · [Topic 09](docs/design/09-service-composition-and-lifecycle.md)

- **观测系统必须覆盖关键节点、关键参数与关键状态**：Engine 与资源所有者产生已确认事实，通过领域专属 `*Obs` Probe（默认提供零开销 `noop()`）一次投影到 [observability](observability/src/lib.rs) 的四类原语（低基数 TSDB 指标 `counter!/gauge!/histogram!`、关键事件 `obs_event!` / `EventSink`、进程内无锁滑窗 `Counter/RateWindow/LatencyWindow/StallTracker/StateCell/ThrottledCell`、高基数实体自省 `Introspectable` + 唯一 `NodeGuard`）。`Observer` 仅作本地同步只读通知，不能否决流程或等待 I/O。原始报文采集走显式启用、有条数/字节硬上限的静态泛型 [`WireTap`](clients/utils/src/tap.rs)（密钥导出另行独立授权）。新增或修改协议与核心路径时，同步检查以下三类覆盖：
  - **关键节点**：服务准备、就绪公布、发现撤回、证书轮换与退避重试、分段停服；会话连接、握手完成（含模式与 ALPN）、认证/拒绝结果、激活与终结（唯一 `NodeGuard` 保证 `Registered → Active → Closed` 活跃数与结束事件恰好结算一次，初始化失败 `Registered → Closed` 不误扣活跃数）；中心发布登记与停源、轨道配置确认与版本演进、订阅建立与退订、GOP 回放交接、Simulcast 切层、PLI 请求合并；传输真实字节写出（部分写只计成功字节）、积压裁剪与恢复耗时、ICE Consent / DTLS 就绪 / TURN 分配租约。
  - **关键参数**：流身份、发布代次 `PublicationKey`、订阅 ID、协议角色、有效音视频编码及 Profile/Level、分辨率、采样率/声道、选定 RID 层、配置修订号 `TrackRevision`、分块/MTU/流控窗口与交付策略参数。
  - **关键状态**：分方向收发帧数/字节数与滑动速率、入队与实际网络写出分离计数、按阶段与有限原因分类的丢帧、各级队列深度/驻留字节/最老积压年龄、延迟分位数、卡顿状态与恢复状态机阶段。
- **采样成本、实例隔离与回放纪律**：昂贵快照构造前必须经 `ThrottledCell` / `sample_if_due` 检查到期或拓扑脏标记（未采样帧零全表扫描，静默连接靠定时器推进）；TSDB 指标严禁使用流名、会话 ID、IP 等高基数标签。注册表、归档与事件按 `NodeInstanceId` 实例隔离，同名重推不串桶；事件环与 REST/SSE（[events.rs](servers/http/src/routes/observability/events.rs)）共用 `(RuntimeId, seq)` 字符串游标、前置授权范围交集过滤与 `Gap` / `Reset` 显式缺口语义；发布与订阅通过真实 OTLP Span `Link` 关联；宿主挂载 `observability::allow_transport_log` 屏蔽底层传输库（如 `quinn_proto`）的 `DEBUG`/`TRACE` 原始报文倾倒。关闭观测不得改变业务控制流、资源身份、错误类型或统计定义。
- **装配根、接管确认与逆序分段关停**：宿主独占 Runtime、信号、全局日志与 `TelemetryRuntime`；库装配根（[yam_server](yam_server/src/lib.rs) 及独立服务）通过构造函数显式注入最小依赖，可选能力按组注入（禁用 WebRTC 时 HTTP 不挂载 WHIP/WHEP/资源路由；拒绝全关或仅开 WebRTC 无信令入口的冲突配置）。服务统一区分 `Bind` 与 `Adopt` 资源来源，从真实 `local_addr()` 派生对外能力；WebRTC 仅依据各传输实际绑定成功的地址族与端口生成受检候选（严禁对 `candidate_ips × tcp_port` 盲目展开或输出空候选集）；MoQ 证书按到期时间提前校验并以过渡摘要平滑轮换。启动严格遵循 `Prepared（仅取资源，失败借局部变量 Drop 逆序回滚） → Starting（监督者等待全体必需服务跨过首次轮询的接管确认） → Running（原子提交不可变发现快照并开放接入）`。退出严格执行逆序分段预算：`1. 标记 Draining 撤下发现并停新入口 → 2. 限时并发结束协议会话与长期 Body → 3. 限时排空 StreamCenter 已受理清理与活跃源 → 4. 排空观测输出 → 5. 报告结果`；每阶段传递剩余总截止 `Instant` 并为后续预留预算，超时 `abort_all` 并回收 `JoinSet`（父任务退出不代表派生子任务结束，未确认项标记 `Incomplete`），全程保留首个致命退出原因。

### 9. Analyzer 媒体分析数据模型与跨端证据链 · [Analyzer 架构](analyzer/ARCHITECTURE.md)

- **六层统一契约**：
  - **Knowledge**：语法结构、字段、值表、概念与规范条款具有独立版本身份，严格区分不同结构中的同名字段（如 `avcC` 中 16 位的 `nalu_length` 与样本中随配置而变的 `nalu_length`）。
  - **Source**：不可变 `SnapshotRef`、`CaptureBoundary / CaptureGap`、`ByteDomain` 与 `ExactCopy / BitAssembly / Transformed / Generated / Unavailable` 五类精确位映射；跨包 FU-A 重组或采集重建前导绝不伪造连续线上偏移。
  - **Entity**：连接、传输包、初始化实例、容器 `Sample`、`MediaRecord`、`CodecUnit`、`Picture` 与 `DisplayEvent` 分离建模（区分触发显示的动作与重建图片的动作，音频区分输入块、解码采样与剪辑后可听区间）。
  - **Context**：`StateChange / StateVersion / Binding` 完整记录声明、替换、合并、重复、拒绝与回退依据，区分显式声明 4B 与默认回退 4B。
  - **Fact**：关联 `FieldOccurrence` 与 `Relation`，用 `basis` 严格区分 `Observed / Declared / Resolved / Derived / Measured / Heuristic`；用于证明结论的输入依赖图必须无环。
  - **Analysis**：固定运行参数、输入与后端版本的 `AnalysisRun`；`Coverage` 满足 `verified ⊆ examined ⊆ requested`；用 `Resolution<T>` 与 `Pass / Fail / Inconclusive / NotApplicable` 诚实表达未知、冲突与未覆盖项，数值 `0` 必须来自完整覆盖测量。
- **现场留证与跨端同源**：采集截断边界（含首次拒收原因与限额）、协商实际选中的媒体段/PT/通道、乱序缺口与后续恢复、客户端时钟对齐锚点等无法靠事后重放还原的现场决定，必须在发生点以有界脱敏记录保存。`analyzer-core`、`analyzer-inputs`、`analyzer-live`、`analyzer-playback`、`analyzer-display-source`、`analyzer-decode`、`analyzer-videotoolbox`/`analyzer-gstreamer`、`analyzer-runtime`、`analyzer-app`、`analyzer-tui`、桌面端 `yams-analyzer`（`analyzer/gpui`）与命令行 `yams-probe`（[analyzer/cli/src/main.rs](analyzer/cli/src/main.rs)）共用同一套引用、证据展开与机器可读导出（携带输入内容指纹清单以支持跨进程复查），遵守与服务端一致的脱敏披露边界。

### 10. 跨节点主动中继与按需回源 · [Topic 12](docs/design/12-stream-relay-and-clustering.md)

- **节点隔离与单端发起**：每个节点独立运行一个 `StreamCenter`，严禁跨节点共享可变注册表、GOP 队列或关闭权。单条跨节点链路只选一端发起：`Pull` 从远端播放并在本地持有唯一 `Publication`；`Push` 持有本地独立 `Subscription` 向远端发布，单路下游满载或被拒绝只结束自身会话，绝不影响源和其他消费者。
- **任务与尝试解耦及按需租约**：[stream-relay](relay/src/lib.rs) 分离跨重连存活的受检不可变任务配置（任务 ID + 配置版本）与单次尝试会话（重新生成会话 ID 并独占 `Publication` / `Subscription`）；关闭时等待中心确认，旧尝试的回调、重试定时器与清理只能作用于所属任务版本和尝试，同名发布冲突绝不抢占或覆盖现有发布。按需回源在已获准的业务请求上合并相同流需求，并显式持有与释放需求租约。

## 开发与评审检查

- **代码风格**：crate 用 kebab-case，模块用 snake_case，类型用 CamelCase；错误与结果别名用 `<Domain>Error` / `<Domain>Result<T>`。导入按“标准库 → 外部库 → 工作区 crate → 本模块”四段分组。按需开启最小 Cargo features。
- **核心逐条核查**：
  1. 新增/修改语法是否统一接入 `WireInspect` / `BitInspect` / `TextInspect` 且无裸解析副本；
  2. `#[wire_transient(...)]` 是否仅用于避免语义重复或固定字面量/纯填充，核心语义字段是否完整定义为强类型字段；
  3. RBSP、CICP、NALU、IANA 等标准原语是否已下沉复用；
  4. 常量与枚举是否准确完备定义（区分合法项、保留项与禁止项），有无裸魔法值；
  5. 资源生命周期是否由类型系统、Typestate 与 RAII 管理，有无依赖散落布尔/分支逻辑或 `Drop` 阻塞/无主 `spawn`；
  6. 错误传播是否完整保留源链并经 `yams-diagnostics` 补全上下文，日志是否满足单点输出与快速排障五要素，有无敏感信息泄露或静默吞错；
  7. `obs` 是否覆盖关键节点、关键参数与关键状态，指标标签是否低基数且快照受节流保护；
  8. 影响面是否已闭环至 `media-standards/`、`relay/`、`servers/*`、`clients/*`、`yam_client`、`analyzer/*`（含 `yams-probe`、`yams-analyzer` 与可选后端）、`observability`、`studio/` 与 CI 依赖隔离检查；
  9. 新增或修改功能、协议/编码支持、CLI 参数、配置项、管理接口或发布产物时，是否已评估并按需同步更新 [docs/reference.md](docs/reference.md)、相关设计/架构文档、[README.md](README.md) 与 [README.zh-CN.md](README.zh-CN.md)、[config/config.example.ini](config/config.example.ini) 以及官网 [landing/](landing/index.html)（含双语 `data-en` 文案与交互脚本）。
- **语义与证据验收**　按 [Wire 验收清单](docs/design/10-wire-codec-and-adapters.md#wire-acceptance)分别验证定义覆盖、双路径一致性、来源正确性和成本退化。显式源码扫描与启用相应特性的宏产物、运行时实例分别核对。对新增的组合或选择，至少用一个会导致错误归因的反例验证从结果回查实际输入、从来源反查使用者。交代未覆盖范围及原因，不能用测试通过数代替覆盖证明。
- **测试要求**：
  - 新协议先测纯同步状态机，再测异步驱动与真实端点，覆盖慢消费者、TCP 半写、取消、超时（优先 `#[tokio::test(start_paused = true)]` 虚拟时钟）、旧代次结果晚到、同名重建、鉴权失败与分段关停。
  - 新编码和格式优先用属性测试与独立规范字节向量覆盖往返、零拷贝 `Bytes` 指针偏移、逐字节拆包/截断、尾随、越界、`ByteWriter::transaction` 失败回滚及 `InspectReport` 双路径一致性。
  - 非法构造配 `compile_fail` 文档测试，错误链路验证 `find_source` 与 `LogBuffer` 单点脱敏输出；涉及媒体核对配置、轨道、帧数、关键帧、时间戳与实际解码（如 FFmpeg / Chrome），区分单测、回环、第三方互通与真实负载证据。
  - 涉及新 crate 或可选后端时同步更新并运行 [CI 依赖和特性检查](.github/workflows/ci.yml)，同时验证默认与最小构建。评审须定位到具体版本、文件和行，说明触发条件、影响、修复边界与回归用例。

```bash
# 构建与测试
cargo build --workspace
cargo build -p codec-h264
cargo build --workspace --release
cargo nextest run -p codec-h264
cargo nextest run -p http-server --no-capture
cargo nextest run -p analyzer-core -p analyzer-cli
cargo nextest run --workspace
cargo test --workspace --doc

# 最小特性与依赖隔离抽检
cargo tree -p wire-codec --no-default-features --edges normal
cargo test -p yams-diagnostics --no-default-features
cargo check -p httpflv-client --no-default-features

# 静态检查与格式
cargo check --workspace --all-targets
cargo clippy --workspace --all-targets -- -D warnings
cargo fmt --all --check
git diff --check

# Studio 前端与 Landing Page 静态站点（改动涉及管理 API、控制台、官网或打包配置时）
(cd landing && node --check analyzer.js && node --check app.js && node --check quickstart.js && node --check scene.js)
npm --prefix studio test && npm --prefix studio run build && npm --prefix studio run build:pages
```
