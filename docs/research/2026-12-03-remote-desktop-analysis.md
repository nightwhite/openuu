# 轻量远控：参考项目与手机 Web 可行性

这是源码调研记录，不是已经确定的产品设计或开发计划。尚未确定首要使用场景、首发被控系统、性能指标及开源/商业发行方式。未运行参考项目，未进行真机性能测试。

## Snug 的实际职责

调研版本：`ec177dbfa21a6ae658aa45dd3cd92adf87fb097f`。

Snug 是 macOS 上的远控体验增强工具，实际画面传输与远程输入由 UU 远程、CrossDesk 等远控软件承担。它不能单独作为全新远控产品的传输底座。

- `reference/snug/README.md:60`：只在被控 Mac 安装 Snug，控制端使用其他远控软件。
- `reference/snug/Package.swift:15`：SnugCore 定义纯逻辑与系统能力边界；SnugSystem 实现系统操作；Snug 提供界面，各远控适配器独立。
- `reference/snug/Sources/SnugSystem/VirtualDisplayService.swift:1`：通过私有 CGVirtualDisplay 接口建立、撤销和调整虚拟屏。
- `reference/snug/Sources/Remotes/CrossDesk/System/CrossDeskRemoteAdapter.swift:24`：通过电源断言和本地日志推断 CrossDesk 状态。
- `reference/snug/docs/how-it-works.md:79`：应用资源库、窗口迁移与布局管理。

可借鉴的核心是手机比例的虚拟屏、可读的字号、窗口切换、触摸语义和操作后的恢复。全新远控产品可直接传递会话与显示状态，不必复刻观察其他远控日志的适配方式。

虚拟屏依赖 macOS 私有接口，需承担系统升级兼容维护；Windows 版本不能直接复用这层实现。虚拟显示器也不等于独立用户会话。

Snug 使用 MIT 许可；复用时保留版权与许可声明。

## CrossDesk 的实际职责

调研版本：`1ace8b4421a8946d938f17dc010b0f618f6bf20d`，克隆时默认分支为 `mcp`。

CrossDesk 是完整远控产品的参考：桌面程序承担主控和被控角色，采集/渲染按平台适配，编解码和实时传输交给 MiniRTC。连接管理服务和 Web 客户端位于独立仓库。

| 发现 | 证据 |
| --- | --- |
| 已提供 Web 控制端；网页仅作为主控端 | `reference/crossdesk/README_ZH.md:97` |
| 服务端与 Web 客户端独立发布 | `reference/crossdesk/README_ZH.md:350` |
| 信令 WSS 负责身份、Join 和协商，媒体走直连或 TURN | `reference/crossdesk/docs/connection-architecture.md:13`、`:45`、`:79` |
| 浏览器经 ID 模式和 MiniRTC DataChannelConnection 接入，不直接复用原生 LAN 的 WSS 入口 | `reference/crossdesk/docs/connection-architecture.md:28` |
| 桌面视频发送交给 MiniRTC | `reference/crossdesk/apps/desktop/src/gui/runtime/peer_transport.cpp:70` |
| 启用硬件加速、原生视频输出和屏幕内容编码配置 | `reference/crossdesk/apps/desktop/src/gui/runtime/gui_runtime.cpp:364` |
| 接收端向原生渲染器提交原生帧或 NV12 帧 | `reference/crossdesk/apps/desktop/src/gui/runtime/peer_media_callbacks.cpp:130` |
| 主仓库 GPL-3.0-only | `reference/crossdesk/LICENSE:2` |

架构链路可概括为：系统捕获 → MiniRTC 编码与传输 → 接收解码 → 原生渲染器或浏览器视频播放。Web 接入存在项目自定义的信令和输入等业务协议，因此“支持 WebRTC”不代表任意浏览器客户端能直接接入。原生链路与浏览器适配路径也不应混为一谈。

CrossDesk 的 ID 连接不等于媒体必须走公网服务器：设备可由云端找到，但画面仍可能由两端直接传输。新产品已确认优先直连、失败后允许自动中继；参考项目的具体超时、重试和编码回退策略不因此自动成为新产品的选择。

许可影响产品路线：可以商业使用 GPL 软件，但分发复制/修改形成的 GPL 派生程序需遵守对应源码提供等义务，不能把应用代码直接复制成闭源产品。若仅复用独立底层库，须逐项审查该库及其依赖的许可，不能由主仓库许可推断。

MiniRTC 子模块未在本地初始化；本次未构建桌面端、Web 端或服务端。已有 Web 实现证明该架构路线有参考，不证明目标手机的实际帧率、耗电或输入延迟。

相关项目：[CrossDesk Web Client](https://github.com/kunkundi/crossdesk-web-client)、[CrossDesk Server](https://github.com/kunkundi/crossdesk-server)、[MiniRTC](https://github.com/kunkundi/minirtc)。

## 架构讨论应区分的职责

“服务端 + 客户端”是部署视角，还应区分以下职责；职责分开不意味着首版必须拆成多个微服务。

| 角色 | 职责 |
| --- | --- |
| 被控电脑的原生程序 | 系统授权、屏幕与音频捕获、硬件编码、接收并执行输入、显示器管理 |
| 主控端 | 播放远端画面、采集触摸与键鼠操作、会话界面；可以评估浏览器实现 |
| 连接与管理服务 | 设备身份、配对授权、在线状态、会话协商；不必承担画面编码 |
| 媒体中继 | 直连失败后转发端点间的媒体/数据，影响跨网络可连通性和带宽费用 |

用户已于 2026-12-03 确认：优先尝试直连，直连失败后允许自动中继。失败判定时限和部署参数尚未确定；此项是设计决策，尚未实现，不代表授权其他自动回退策略。

媒体主链路是：被控端捕获 → 编码 → 传输 → 主控端解码 → 显示。输入反向流动，经被控端执行后，结果进入下一轮画面。延迟不能只用网络 ping 表示。

安全设计须把设备身份和会话授权绑定起来：链路加密本身不能决定某个用户是否有权控制设备。

## 手机 Web 的判断依据

若手机只作为主控端，WebRTC 是应当验证的方案。视频通过浏览器媒体管线播放，输入可通过 RTCDataChannel 传输，不需要用 JavaScript 逐帧实现视频解码。

标准浏览器 WebRTC 支持的基础视频编解码包括 VP8 和 H.264 Constrained Baseline。特定手机是否使用硬件解码、支持怎样的分辨率与帧率，仍需在目标设备和浏览器上验证。

| 需求 | 对 Web 的影响 |
| --- | --- |
| 手机查看电脑、操作应用、轻办公 | 有合理可行性，但需验证文字清晰度、软键盘与中文输入 |
| 高帧率游戏、精细相对鼠标操作、持续长会话 | 应与原生端进行实机对比，不能预先承诺体验相当 |
| 手机切后台、锁屏后持续保持会话 | 受移动系统与浏览器生命周期限制，PWA 不会消除这些限制 |
| 手机本身成为可无人值守的被控设备 | 普通网页无法提供完整系统捕获与跨应用输入控制；原生端仍受平台权限限制 |

网页控制体验还包括触摸坐标映射、拖拽与滚动区分、中文组合输入、外接键鼠快捷键、音频播放、剪贴板权限等。画面流畅不代表操作体验完整。

验证至少应覆盖目标 iPhone/Safari 和 Android/Chrome，在局域网及真实移动网络中观察首帧时间、操作到画面响应的延迟与长尾、持续帧率、文字可读性、码率、发热耗电、切后台后的行为。当前没有这些实测数据。

若首要场景确定为手机远程办公，可考虑先验证一个被控系统 + 标准 WebRTC + 手机 Web 的最小链路，再决定原生主控端优先级。这是条件性建议，尚未选定技术方案。

## 官方技术资料

- [MDN：WebRTC 编解码](https://developer.mozilla.org/en-US/docs/Web/Media/Guides/Formats/WebRTC_codecs)
- [MDN：RTCDataChannel](https://developer.mozilla.org/en-US/docs/Web/API/RTCDataChannel)
- [MDN：页面可见性与后台限制](https://developer.mozilla.org/en-US/docs/Web/API/Page_Visibility_API)
- [MDN：getDisplayMedia 的授权与用户激活要求](https://developer.mozilla.org/en-US/docs/Web/API/MediaDevices/getDisplayMedia)
- [Apple：ScreenCaptureKit](https://developer.apple.com/documentation/ScreenCaptureKit)
- [Apple：VideoToolbox 低延迟编码](https://developer.apple.com/videos/play/wwdc2021/10158/)

MDN 直接抓取失败，相关条目通过搜索索引核对；这些资料不能替代目标设备上的实测。
