# RustDesk、CrossDesk、Snug：闭源自研远控的架构比较

## 结论与范围

当前目标按闭源自研评估：手机可查看和切换电脑应用窗口；打洞与压缩传输稳定性优先；直连失败后允许自动中继。手机 Web 仍是首选研究方向。用户已于 2026-12-03 确认首发先做 macOS 被控端，后续指定 NSH + 自己的 nsh-coss 作为界面方案。本报告保留此前候选路线的比较；其中 SwiftUI/Tauri/React 界面建议已被该选择替代，最新集成边界见技术栈选型记录。

建议吸收 RustDesk 的系统分层、连接状态管理和媒体反馈设计，借鉴 CrossDesk 的浏览器接入，借鉴 Snug 的手机窗口体验；独立实现应用层，优先验证标准 WebRTC 媒体轨方案。RustDesk 的存在增强了 Rust 核心的可行性证据，但不说明应该复制其自定义传输实现，也不证明它比其他方案性能更好。

本次只读分析 RustDesk 主仓库 `805b5a5a23b6a38fdd176ce0d1cd242c8053321b`（2026-12-02），初始化了锁定的 `hbb_common` 子模块 `4aa4ed26519b15ede45ca3fa5b955c687b4cd3ae`。未构建、未运行、未测试网络和硬件性能。主仓库工作区干净。这是当前检出版本的结论，不能推广到所有历史发布版。

## 三个项目的不同价值

| 维度 | RustDesk | CrossDesk | Snug |
| --- | --- | --- | --- |
| 定位 | 完整远控产品 | 完整远控产品 | macOS 远控体验增强 |
| 核心与界面 | Rust 核心、Flutter/Dart 界面、原生媒体依赖 | C++17、Slint、MiniRTC | Swift、macOS 系统接口 |
| 连接架构 | 自定义会话/信令，TCP、UDP/KCP、IPv6、WebRTC 等路径 | ID 信令、原生 IP 直连、MiniRTC 浏览器适配 | 观察已有远控状态，不负责媒体连接 |
| 视频实现 | 自行封装视频消息，使用 VPX/AOM、硬件编码等组件，自有 QoS | MiniRTC 负责媒体处理；浏览器路径使用 WebRTC 媒体轨 | 不承担远控视频传输 |
| 手机相关价值 | 原生多端 UI 与 Rust 核心复用；本仓库未包含完整 Web 运行时 | 独立 Web 控制端可参考 | 竖屏虚拟显示器、窗口布局与恢复、手势 |
| 主项目许可 | AGPLv3 | GPL-3.0-only | MIT |
| 最值得借鉴 | 长驻核心、平台边界、连接选择、反馈与兼容处理 | 原生到浏览器的媒体链路 | 手机上的实际使用体验 |

CrossDesk 的事实沿用前一轮源码调研，不能把其原生链路和浏览器链路全部描述为同一种媒体实现。

## RustDesk 的关键源码发现

### 1. Rust 核心不等于所有媒体组件都是 Rust

根 `Cargo.toml:11` 将核心输出为动态/静态库，`:28` 和 `:78` 接入 Flutter Rust Bridge。`flutter/pubspec.yaml:24` 与 `:53` 证实 Flutter/Dart 界面及桥接。

屏幕捕获和编解码在 `libs/scrap`；`libs/scrap/build.rs:247` 开始生成并链接 libyuv、libvpx、aom 等依赖，`:220` 附近链接 Apple 媒体框架。Rust 调度成熟原生组件，才是可借鉴的组合方式。

### 2. 当前版本已有 WebRTC，不应再概括成“只有 TCP”

`src/client.rs:223` 的 `race_transports_prefer_webrtc` 协调多条连接尝试，优先接受直接路径。中继先完成时，会为其他仍在进行的直连尝试保留等待窗口，避免简单的“先成功就用谁”导致中继占优。

`src/rendezvous_mediator.rs` 包含 TCP/UDP 打洞、IPv6、WebRTC answerer 与中继请求处理。具体可用路径受配置、对端和网络条件影响；本轮没有测定哪条默认在每个平台被使用。

这与用户要求的直连优先有关，但不能直接照抄它的等待时限和网络分类。连接建立快和最终使用直连是两个不同指标，应分别验证。

### 3. 它的 WebRTC 分支把既有协议装进可靠数据通道

关键调用链：

1. `src/server/video_service.rs:1303`：编码器输出 VideoFrame，包装为业务 Message。
2. `libs/base/protos/message.proto:25`：VideoFrame 包含 VP9、H.264、H.265、VP8、AV1 等编码帧字段。
3. `src/server/connection.rs:1098`：视频消息交给 `conn.stream.send()`。
4. `libs/hbb_common/src/stream.rs:9`：Stream 统一 WebRTC、WebSocket、TCP 等实现。
5. `libs/hbb_common/src/webrtc.rs:708`：创建 bootstrap DataChannel。
6. 同文件 `:741`：接收端要求有序且完全可靠，拒绝配置有限重传/生命周期的通道。
7. 同文件 `:1259`：序列化消息为字节，再通过此传输发送。

因此，当前读取到的路径是“压缩视频 → 自定义消息 → 可靠 DataChannel”，并不是“标准 WebRTC 视频媒体轨 → 浏览器 video”。前者有利于沿用已有应用协议，但浏览器端仍要承担消息解析、视频解码/呈现集成与相关调度，不能把它当作可直接接入 video 元素的流。

可靠有序传输的丢包恢复可能增加后续数据等待；实际影响依赖实现、队列与网络，未做实测不能断言哪一产品更慢。对新产品而言，无须为了兼容 RustDesk 的历史消息协议承担同样的设计约束。

### 4. RustDesk 确实在使用 webrtc-rs，同时承担了底层维护

`libs/hbb_common/Cargo.toml:74` 依赖 webrtc 0.13.0，根 `Cargo.toml:232` 起记录维护原因，`:257` 将 webrtc/webrtc-util/webrtc-sctp 指向固定提交的自维护 fork。注释涉及 Windows IPv6、SCTP 重传、MTU 与拥塞处理；本轮没有进一步审计 fork 的实现和效果。

这修正了此前可能过度保守的印象：不能因为 webrtc-rs 版本为 0.x，就认定它不能用于实际远控产品。真正应比较的是所需能力、兼容验证和依赖维护成本。RustDesk 的数据通道使用案例，也不能直接证明该库已经替我们完成桌面视频捕获、硬编和浏览器媒体轨全链路。

### 5. 弱网能力不是单靠传输库

`src/server/video_qos.rs:8` 开始说明并实现帧率与质量反馈；`:95` 附近根据延迟变化限制帧率调整，`:156` 附近处理恢复。

其中 `:43` 明确 TestDelay 和视频共享传输路径，用于观察队列前方的等待，不能简单当作网络 RTT。它还处理连续坏样本确认、恢复与不同观看端的反馈，说明稳定性包含产品侧媒体控制逻辑。

`src/server/video_service.rs:1465` 将 QoS 变化应用到编码器质量和帧间隔。这些具体阈值和策略属于参考实现，未被选作新产品策略；用户仅授权了失败后中继，未授权照搬各种编码器或画质回退逻辑。

### 6. Flutter 不代表本仓库可直接生成完整 Web 远控

- `AGENTS.md:89` 说明原生目标通过 Flutter Rust Bridge 使用 Rust 核心；Web 目标另有 TS/JS 运行时。
- `.gitignore:58` 忽略 `flutter/web/`，当前检出也没有该目录。
- `flutter/lib/web/bridge.dart:168` 的 sessionStart 调用 JavaScript 的 setByName，而不是本地 Rust 会话。

能确认的是：当前公开检出包含 Dart Web 桥接，但不包含文档描述的完整 JS 会话/媒体核心。不能因此说 RustDesk 没有 Web 产品，也不能据此推断其 Web 必须中继；只能说本仓库不足以完整分析和复现那条路径。

### 7. 服务端和本地数据各有边界

官方 rustdesk-server README 区分 hbbs（ID/会合服务）和 hbbr（中继服务）。它们服务于 RustDesk 协议，hbbr 不能被直接当作标准 TURN 服务来替换 Coturn。客户端代码中还存在 WebRTC TURN 配置，这与自有中继路径是不同机制。

客户端本地配置使用 confy/TOML，例如 `libs/hbb_common/src/config.rs:678`、`:735` 和 PeerConfig 的路径处理。由此不能得出新产品也应全部使用 TOML；需要事务一致性的布局恢复记录仍可使用 SQLite。

服务端本轮只核对官方 README 的职责划分，未检出或审计其数据库及性能实现。

## 闭源复用边界

RustDesk 根许可是 AGPLv3。不能以改名、换界面、抽取受其许可约束的核心或机械翻译的方式，把派生程序直接按闭源发布；额外授权需由权利方明确提供，不能假定已有。

这也不意味着仓库里所有依赖都统一是 AGPL：例如 `libs/scrap/Cargo.toml:8` 声明 MIT，同时该子包又引用项目内其他组件。是否可复用要核对具体文件、修改来源和依赖链，本轮未做完整逐文件许可审计，不把某个 manifest 的 MIT 标识当作整套远控核心的授权结论。

闭源自研可以参考职责划分、公开技术原理和行为需求；具体实现、协议和测试应独立编写，成熟第三方库按其自身许可使用。Snug 的 MIT 内容可以逐项评估复用，保留版权与许可声明。

## 对自研路线的影响

优先候选保持为：

- Rust：长驻核心、设备身份、授权、会话与窗口管理。
- 平台接口层：捕获、硬编接入、输入、虚拟屏和窗口恢复。
- 成熟原生 WebRTC 媒体引擎：视频/音频走标准媒体轨，控制与窗口元数据走 DataChannel。
- 手机 Web：TypeScript/React，直接呈现应用与窗口列表，播放浏览器媒体轨。
- 桌面管理 UI：Tauri 可作为候选；它不承担逐帧视频 IPC。若首版只做 Mac 被控端，也应比较 SwiftUI 原生管理界面的更小实现范围。
- 信令/业务服务：Rust + Axum；TURN 用 Coturn，遵循已确认的直连失败后自动中继策略。
- 数据：对外多用户服务 PostgreSQL；电脑事务状态 SQLite；私钥放系统受保护存储；实时窗口和媒体默认不进云端持久化。

libwebrtc 仍是媒体基线候选，并未因本次研究被认定性能胜出；webrtc-rs 等候选可以参加相同场景比较。重点是标准媒体轨的链路完整性，而非必须 C++ 或必须 Rust。

另一条可行路线是原生主控优先，采用 Rust 核心和 Flutter 多端 UI，再构建自己的媒体协议与控制逻辑。它适合原生多端确实是首要需求的情况，但不直接解决手机 Web，且增加协议/解码/反馈维护工作，因此当前不优先推荐。

## 难度与验证顺序

参考 RustDesk 可以减少职责划分和兼容场景的遗漏，但不会自动提供可闭源复用的整套实现。主要难度仍是平台权限与捕获、网络条件、编码队列、窗口交互，以及安装更新和诊断。

建议先做一个被控系统、两类目标手机的验证，再扩大平台：

1. 捕获、硬件编码与浏览器标准媒体轨播放；测文本可读性、操作响应和资源占用。
2. 跨网络打洞；单独验证真实直连，再验证直连失败后的中继，并记录选中路径。
3. 受控弱网下的积压、卡顿和恢复；阈值和自适应行为先明确，不默默增加新兜底。
4. 加入目标应用的窗口列表、选择、手机布局、中文输入、弹窗与退出恢复。

这只是后续验证顺序建议，本轮未创建原型或运行实验。不能据代码规模、语言或宣传给出“超过 UU”或固定开发周期结论。

用户已确认首发 macOS。Mac 可直接利用 Snug 的经验和部分 MIT 实现，但私有虚拟屏接口仍需维护；Windows 的虚拟显示与签名不纳入首发工作。范围收敛后，应比较 Swift/SwiftUI 原生 Mac 实现与加入共享 Rust 核心的成本，不将跨平台候选表直接视为最终方案；最新建议见技术栈选型记录。

## 公开资料

- [RustDesk 当前分析提交](https://github.com/rustdesk/rustdesk/tree/805b5a5a23b6a38fdd176ce0d1cd242c8053321b)
- [hbb_common 锁定提交](https://github.com/rustdesk/hbb_common/tree/4aa4ed26519b15ede45ca3fa5b955c687b4cd3ae)
- [RustDesk Server](https://github.com/rustdesk/rustdesk-server)：hbbs/hbbr 分工。
- [此前三层架构与手机 Web 调研](2026-12-03-remote-desktop-analysis.md)
- [技术栈选型与直连策略](2026-12-03-technology-stack-options.md)
