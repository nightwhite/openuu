# openuu v1 产品与架构设计文档

> **状态**：已按用户授权完成架构定稿（方案 A：全端 NSH 原生客户端 + Rust 核心 + macOS 原生系统桥接）
> **范围**：闭源自研；首发 macOS 被控端；覆盖 iPhone / 安卓手机、iPad、另一台 Mac 三类原生主控端；个人多设备私有部署优先，协议与数据模型预留后续多用户扩展边界。

---

## 1. 设计目标与意图（Intent & Why）

openuu 旨在为个人及多设备场景打造一款**闭源自研、端到端直连优先、手机与平板同样好用的 macOS 远程桌面软件**。它把两条原本割裂的能力合二为一：

1. **低延迟实时远控底座**：macOS 硬件采集与硬编、严格 P2P 直连优先（仅在直连确认失败后自动启用 TURN 中继）、弱网下优先保证操作响应不积压。
2. **分端定制的舒适操控体验**：
   - 当**手机或 iPad**连入时，不再把大桌面强行缩小，而是直接由 openuu 内建按设备比例自适应的 HiDPI 虚拟屏（吸收 `Snug` 经验证过的建屏、铺满、字号缩放与断开还原闭环），并在客户端提供原生窗口切换抽屉、**专用虚拟鼠标按钮（左键 / 右键 / 拖拽锁定）与独立模拟滚轮控件**。
   - 当**另一台 Mac**连入时，保留真实多显示器与原生全键盘快捷键透传（`⌘Tab`、`⌘W`、`⌘Space` 直达被控端）。
3. **跨苹果与安卓的零密码安全共享**：利用**密码钱包（1Password / Bitwarden / Apple 密码 / KeePass 等）**同步高熵主人恢复主密钥（不强绑固定公网域名，可选绑定 WebAuthn Passkey），叠加**主机 Ed25519 公钥钉扎（QR/6 位码首次配对）**与每台设备硬件安全区生成的**不可导出单机子密钥**（受指纹 / Face ID 保护），既免去传统账密记忆，又支持单台丢失设备独立吊销。

---

## 2. 目标、非目标与禁止事项（Goals, Non-Goals & Anti-Goals）

### 2.1 首版目标（Goals）
- **被控端**：`macOS 14+` 原生后台常驻核心 + 菜单栏/设置管理界面。
- **主控端**：`iOS 15+` / `iPadOS 15+`、`Android 8+ (API 26+)`、`macOS 14+` 原生客户端，界面共用一套 **NSH + `nsh-coss`** TSX 代码，实时画面走各端原生渲染视图。
- **跨端身份与授权**：支持密码钱包高熵主密钥（及可选 Passkey）+ 主机 Ed25519 公钥钉扎（QR/6 位配对码）+ 每台控制端设备本地硬件密钥配对 + 本机生物识别门禁。
- **传输策略**：自建轻量信令服务（Rust + Axum）+ Coturn；严格先纯直连（Host / mDNS / IPv6 / STUN），仅在直连失败后才自动切 TURN，并明确展示链路状态（`直连` / `中继`）。
- **核心交互与协同**：
  - 手机 / iPad：匹配设备宽高与横竖方向的 2× HiDPI 虚拟屏、原生应用/窗口切换列表、单窗口铺满与字号调节（`⌘+`/`⌘-`）、触控板/直点双模式、独立左右键/拖拽锁定/模拟滚轮与常用快捷按键条、断开/崩溃恢复原屏幕模式与窗口布局。
  - Mac 控 Mac：真实物理屏切换（及可选桌面级虚拟屏）、全局系统快捷键直达、双指滚轮与三指拖移。
  - 基础同步能力：Opus 系统声音回传、文本剪贴板双向同步。

### 2.2 明确非目标（Non-Goals — 留待 v1 之后）
- Windows / Linux 作为被控端（主控端首版亦不发布纯 Web 版本）。
- 面向公众的多租户注册登录、计费流控、分布式 Redis 信令集群（v1 采用个人私有部署单节点信令 + Coturn，数据结构保留 `owner_id` 边界以便日后接入 PostgreSQL）。
- 文件拖拽/传输、Wake-on-LAN / 关机唤醒、被控端物理防窥黑屏。
- 任何未获用户书面确认的自动画质降级、帧率缩水或编码器静默回退逻辑。

### 2.3 禁止事项（Anti-Goals）
- **禁止代码许可污染**：不复制 `reference/rustdesk`（AGPLv3）与 `reference/crossdesk`（GPL-3.0-only）的任何代码或专有协议；`reference/snug`（MIT）中的系统经验作为工程规范参考并自研集成（若复用代码须保留 MIT 声明）。
- **禁止像素进 JS/TSX**：视频帧与音频样本仅在 Rust / Swift / Kotlin 原生层解码并提交至平台渲染视图，绝不经过 QuickJS 桥或 JSON 序列化。
- **禁止跳过安全边界**：不可越过 `CGPreflightScreenCaptureAccess`（屏幕录制）或 `AXIsProcessTrusted`（辅助功能）静默报错；输入坐标必须在客户端与被控端做 `[0, 1]` 钳位并严格限定在当前共享显示器 `CGDisplayBounds` 内。
- **禁止虚假系统解锁声明**：macOS 锁屏/登录界面受苹果系统 `loginwindow` 沙盒隔离，不能由远程 Touch ID 替代系统密码；v1 以当前已登录且已解锁的用户桌面会话为对象，若远端期间 Mac 进入锁屏，必须如实向主控端报告 `session_locked` 等待本机解锁，绝不伪装成已解锁或绕过认证。

---

## 3. 技术路线比较与选定方案（Approaches）

| 路线 | 形态描述 | 核心优势 | 主要代价与取舍 | 结论 |
| --- | --- | --- | --- | --- |
| **方案 A（已选定）** | **全端 NSH 原生客户端**（iOS/iPadOS/Android/macOS 原生壳 + 共用 TSX UI + Rust 核心） | Mac 控 Mac 可透传 `⌘W`/`⌘Tab`；手机全屏无地址栏与返回手势冲突，虚拟鼠标/滚轮手感完整；可原生调用 Keychain / Android Keystore 与密码钱包自动填充；切后台重连稳定 | 需维护三端原生工程外壳与打包签名流水线，且各端需嵌入各自原生视频视图 | **采纳** |
| **方案 B** | Mac 原生端（被控 + Mac 控 Mac）+ 手机/iPad 走 NSH Web 网页 | 手机与平板免安装，迭代最轻 | 手机浏览器存在地址栏遮挡、侧滑退出、锁屏杀连接、无法调用安卓 Keystore 硬件密钥、浏览器插件屏蔽 UDP 打洞等硬伤 | 放弃 |
| **方案 C** | 仅做 Mac 被控端 + 全端走 NSH Web 网页 | 控制端一套网页覆盖全平台，工作量最小 | 除方案 B 移动端缺陷外，Mac 控 Mac 时浏览器强制截留 `⌘W`/`⌘R`/`⌘Tab`，无法满足工作机远程体验 | 放弃 |

### 关键架构决策（Architectural Calls）
- **媒体引擎与 Rust 核心职责切分 `[架构师代定]`**：`openuu-core`（Rust）统一负责信令协议、加密验签、单会话状态机、SQLite 账本与输入校验；Apple（`macOS`/`iOS`/`iPadOS`）和 `Android` 各端原生宿主直接链接官方原生 WebRTC 库（`WebRTC.xcframework` / Android 官方 `libwebrtc`）并绑定 `VideoToolbox` / `MediaCodec` 硬解输出至 `openuu.video` 渲染视图，省去手写跨平台 C++ `libwebrtc` Rust FFI 编译链。
- **单活跃控制端与自动接管 `[架构师代定]`**：同一时刻一台被控 Mac 仅服务一个活跃主控端；当主人的另一台已授权设备发起新连接时，先完成鉴权再无缝接管当前会话并沿用/重整虚拟屏，避免双端抢占鼠标与多账本冲突。
- **中文与多语言输入支持 `[架构师代定]`**：在 `control` 数据通道增加 `text_commit`（UTF-8 文本提交，限 `<= 512` 字节），Mac 端通过 `CGEventKeyboardSetUnicodeString` 注入组合后的文字，确保手机/iPad 软键盘输入中文可用，与底层 `CGKeyCode` 按键透传并行。
- **首次配对防中间人校验 `[架构师代定]`**：Mac 被控端首次初始化时在系统 Keychain 生成长期 Ed25519 主机身份密钥；首次配对需扫描 Mac 菜单栏展示的二维码（或输入 6 位一次性配对码，亦可由已授权设备协同审批），客户端当场钉住（pin）被控 Mac 的公钥，后续每次握手先验主机签名再建连，防止信令服务被攻破后遭中间人劫持。
- **跨端主人身份主链路 `[架构师代定]`**：为同时兼容无公网域名纯 IP 自建部署与无 Google Play 服务的国内安卓设备，主人恢复身份采用**密码钱包同步的高熵恢复主密钥（Ed25519 种子/助记凭证，存放在 1Password / Bitwarden / Apple「密码」/ KeePass）**结合单机硬件子密钥与 QR/6 位配对码；WebAuthn Passkey 不作为必选依赖（仅留作日后可选扩展）。
- **分发签名与端侧构建范围 `[架构师代定]`**：macOS v1 以独立分发 `.app`（非 Mac App Store 沙盒版）形态运行，使用本地 Apple 开发者证书或 Developer ID 签名；iOS / iPadOS 提供原生 Xcode 工程（绑定本地 `Apple Development` 签名 `SJYU2X9Z6P`）；Android 端完整交付 Rust 核心与 Kotlin 原生宿主工程源码及测试接口，APK 真机打包与跑通顺延至本机安装 Android SDK/NDK 后完成。
- **会话生命周期与多用户范围 `[架构师代定]`**：`openuu-hostd` v1 作为当前登录用户的 LaunchAgent 运行，仅服务当前已登录、已解锁且活跃的桌面用户，v1 不引入 root 级 `LaunchDaemon` 预登录拦截，也不处理 macOS 快速用户切换（Fast User Switching）并发多桌面。
- **弱网传输与 HUD 透明指标 `[架构师代定]`**：弱网下仅允许 WebRTC 标准拥塞控制（GCC）动态收敛码率以防止队列积压，**严禁未经用户确认自动降低帧率或强制缩减物理/虚拟屏分辨率**；所有客户端顶栏 HUD 实时透明展示当前链路类型（`直连` / `中继`）、`RTT (ms)`、`FPS` 与实时码率。
- **v1 验收基线指标 `[架构师代定]`**：在当前双屏 Apple Silicon Mac 环境中，确保虚拟屏固定保持 `2×` HiDPI 锐利可读、目标帧率 `>= 30 fps`、本机回环与局域网直连操作端到端响应 `< 60 ms`；在断绝直连的受控隔离验证中证明纯直连与 TURN 中继切换行为准确无静默回退；并完成被控守护进程 `SIGKILL` 强制终止重启后虚拟屏与窗口布局的自动还原验证。
- **界面与原生视图宿主边界（基于已核验的 NSH 能力）**：
  - 由于 NSH 官方封装（`reference/nsh/docs/dev/embedding.md`）明确说明 NSH 本身不编译 Swift，且原生 App 支持两种组合方式，openuu 采用**“宿主壳嵌入 NSH 视图 + Rust 业务扩展”**：
    - **iOS / iPadOS**：轻量 Swift App 宿主通过 `NativeShell.xcframework` 挂载 `NshAppView`，注册原生视频组件 `openuu.video`（基于 `AVSampleBufferDisplayLayer` / Metal 零拷贝渲染），通过 `nsh/host` 通道与内置 Rust 核心通信，并调起 iOS `LocalAuthentication` 与 `AuthenticationServices`（Passkey）。
    - **Android**：轻量 Kotlin App 宿主挂载 `NshView`（`nsh.aar`），注册原生视频组件 `openuu.video`（`SurfaceView` 直接绑定 `MediaCodec` 硬解输出），桥接 `BiometricPrompt`、`Android Keystore` 与系统 `CredentialManager`（Passkey）。
    - **macOS（被控 + 主控合一）**：macOS 原生 App（AppKit/Swift 宿主 + `AppView` 或 `nsh.json` `"rust"` 扩展）在主控窗口注册 `openuu.video`（`AVSampleBufferDisplayLayer` / `CALayer`）并挂载全局快捷键捕获器；被控后台作为独立守护进程（`openuu-hostd`）常驻，与菜单栏窗口解耦。

---

## 4. 系统分层与模块职责

```
┌─────────────────────────────────────────────────────────────────────────┐
│                           主控端（iOS / Android / iPadOS / macOS）       │
│  UI: NSH + nsh-coss (App.tsx) ── 设备列表 · 窗口抽屉 · 虚拟鼠标/滚轮 HUD  │
│  原生视频组件 (openuu.video): AVSampleBufferDisplayLayer / SurfaceView   │
│  本地安全: Passkey (密码钱包) + Secure Enclave / Android Keystore 子密钥 │
└───────────────┬─────────────────────────────────────────┬───────────────┘
                │ 1. HTTPS / WSS 信令与配对鉴权            │ 2. WebRTC (直连优先)
                ▼                                         │    失败后 → Coturn
┌───────────────────────────────────────┐                 │
│     私有部署公网牵线节点               │                 │
│  • openuu-server (Rust + Axum WSS)    │                 │
│  • Coturn (STUN 辅助打洞 + 按需中继)   │                 │
└───────────────┬───────────────────────┘                 │
                │                                         ▼
┌───────────────┴─────────────────────────────────────────────────────────┐
│                         被控端 macOS (openuu-hostd + Swift 系统桥接)     │
│  Rust 核心: 会话调度 · 公钥验签 · SQLite 账本 · WebRTC · 输入白名单校验   │
│  Swift 桥接: CGVirtualDisplay (建/撤/帮手切档) · AX 窗口管理与还原       │
│              ScreenCaptureKit (屏幕+声音) · VideoToolbox · CGEvent       │
└─────────────────────────────────────────────────────────────────────────┘
```

### 4.1 被控端守护进程与 Swift 系统桥接（`openuu-hostd`）
1. **常驻生命周期与菜单栏分离**：`openuu-hostd` 作为独立后台进程运行（LaunchAgent 可选开机自启），维护信令 WSS 长连接、设备信任库与当前会话状态；桌面设置与菜单栏状态界面随时开关，不影响正在进行的远控连接。
2. **虚拟屏与窗口编排（`VirtualDisplayManager` + `WindowManager`）**：
   - 当**手机或 iPad**连入并在握手参数中声明 `viewport: { width, height, scale, orientation, mode }` 时：
     - 参照 Snug 实测规则生成 HiDPI 虚拟屏：确保逻辑尺寸满足长边 `>= 800`、短边 `>= 525`（手机竖屏基准宽度默认不低于 `540pt`，平板按等效可读点宽换算），登记多档 2× 分辨率并剔除 `2 * baseWidth - 1` 触发 macOS 错误的异常档位。
     - 通过短生命周期辅助子进程（`openuu-helper --set-mode` / `--restore-mode`）切换目标显示模式，规避主进程释放虚拟屏阻塞 40 秒以上的问题。
     - 将用户选中的应用窗口挪入虚拟屏前，**先将窗口 `window_id`、所属 `pid`、原始 `frame`、全屏/最小化态、当前其他物理屏显示模式与预期字号调整级数持久化写入本地 SQLite（`placed_windows` / `saved_display_modes`）**；若账本写入失败则拒绝移动该窗口。
     - 移动至虚拟屏后自动铺满可用区域（预留底部安全区），并仅向该应用进程发送记忆或默认的 `⌘+`（手机默认 +2 级，iPad 默认 0 级，绝不使用 `⌘0`）。
   - **断开或意外崩溃还原**：
     - 正常断开（或短暂断线宽限超时，默认 15 秒内允许无感重连保持现场，用户也可主动点击立即结束）：先把虚拟屏上鼠标移回主显示器，按逆序执行 `⌘-` 缩回字号、校验 `window_id` 归位至原显示器（若窗口在远端期间被关闭且带原尺寸重新出现，则转入延迟恢复表校验后还原），恢复其他物理屏的原始分辨率/刷新率模式，确认全部恢复后再释放 `CGVirtualDisplay`。
     - 若 `openuu-hostd` 曾崩溃，下次启动第一时间读取未结清的 `placed_windows` 账本执行兜底清理还原（仅针对已记录的遗留状态复原现场）。
3. **采集、音频与输入（`MediaBridge` + `InputInjector`）**：
   - `ScreenCaptureKit` 按当前活跃推流目标（虚拟屏或物理屏）采集画面与系统音频，视频直出 `CVPixelBuffer` 进 `VideoToolbox` H.264 硬件实时编码（`RealTime=true`, `AllowFrameReordering=false`），音频进 Opus 编码。
   - 切屏或换横竖屏比例时，原地更新 `SCStream` 过滤与输出尺寸并在 1 帧内强制关键帧（IDR），控制端无需断线重连。
   - `InputInjector` 接收经过 Rust 校验后的结构化输入：在移动期间按已按下按钮集合合成 `.leftMouseDragged` / `.rightMouseDragged` / `.otherMouseDragged`，按时间与距离阈值维护 `clickState` 实现原生双击/三击，支持像素级双轴 `scrollWheelEvent2` 与全量 macOS `CGKeyCode` + 修饰键掩码。会话结束或焦点/模式切换时立即自动释放所有处于按下状态的按键与鼠标键，防止“卡死按键”。

### 4.2 跨端安全与身份体系（密码钱包主密钥 + 主机公钥钉扎 + 单机硬件子密钥）
为同时兼容 Apple 生态、无 Google 服务的国内 Android 手机以及纯 IP 私有部署且不依赖传统密码数据库，认证分为三环：
1. **主人恢复主身份（密码钱包跨端共用）**：
   - 首次部署时生成一份高熵 Ed25519 主人恢复凭证（保存于 1Password / Bitwarden / Apple「密码」/ KeePass 等密码钱包，不强绑固定公网 HTTPS 域名）。
   - 换机或新增设备时，从密码钱包调出主人恢复凭证完成主身份证明（支持本地签发新设备授权请求）。
2. **主机身份钉扎与首次防中间人配对**：
   - 被控 Mac 首次启动在 Keychain 生成长期 Ed25519 主机密钥。首次配对必须通过面对面扫码（QR）、6 位一次性配对码或已授权设备协同确认，客户端本地永久钉扎被控 Mac 公钥，每次握手先验主机签名。
3. **单机硬件子密钥层（设备绑定与独立吊销）**：
   - 每台主控设备首次配对后，在各自硬件安全区（Apple `Secure Enclave` / Keychain；Android `Android Keystore` StrongBox/TEE）生成不可导出的设备私钥，将公钥与设备名称登记至被控 Mac 的 `trusted_devices` 表。
   - 日常重连只需本机刷一次 Face ID / Touch ID / 指纹解锁私钥签名发起挑战，被控 Mac 用本地 `trusted_devices` 公钥库验签放行（**不依赖云端数据库即可完成端到端身份核验**）。
   - 若某台手机丢失，在被控 Mac 菜单栏一键移除该设备的 `device_id` 公钥即可即时断权，密码钱包中的其他设备完全不受影响。

### 4.3 网络穿透与数据通路协议
1. **建连严格直连优先**：
   - 经 WSS 信令完成身份挑战并取回 `ice_config { direct: [STUN], relay: [TURN] }`。
   - 第一阶段强制以 `iceTransportPolicy: All` 发起并发直连探测（Host / mDNS / IPv6 / STUN 反射）；建立连接后从选中候选对（`selectedCandidatePair`）读取真实类型，仅当均非 `relay` 时标为**「直连」**。
   - 仅当直连 ICE 进入 `Failed` 或超过直连等待时限（需通过实机基准确定默认阈值，初步设为 8~10 秒）且已配置 TURN 时，主控端显式释放失败会话并发起 `relay_only` 重连（`iceTransportPolicy: Relay`），界面显式提示**「中继」**。若未配置 TURN 或本机网络/插件拦截 UDP，直接明确告知用户原因。
   - 网络切换（如手机从 Wi-Fi 走到 5G）触发带相同优先级的 ICE Restart。
2. **双 DataChannel 分流设计**：
   - **通道 A（`control`，可靠有序 `ordered: true`）**：会话握手（上报 `client_profile`、`viewport` 尺寸、虚拟屏开关）、应用与窗口列表推送与切窗指令、`mouse_button`（down/up）、`key`（down/up）、`text_commit`（手机/平板输入法中文文本提交，限 `<= 512` 字节 UTF-8）、剪贴板文本同步、音频/屏显控制。
   - **通道 B（`pointer`，不可靠无序或有界节流 `ordered: false, maxRetransmits: 0`）**：高频 `mouse_move`（~60Hz 归一化坐标）与 `wheel` 连续滚动增量。保证弱网丢包时绝对不会让旧光标坐标排队卡死后续的点击或按键。

### 4.4 手机、iPad 与 Mac 控屏交互规范
- **手机 & iPad 控屏 HUD（完全遵循移动端触控与端内纯净中文文案）**：
  1. **顶栏状态条**：仅展示 Mac 名称、链路徽标（`直连 12 ms` / `中继 38 ms`）、`窗口` 按钮、`断开` 按钮（可单击手势自动收起为半透明小胶囊）。
  2. **虚拟鼠标与双模式切换**：
     - **触控板模式（默认）**：手指在视频区域任意位置滑动按相对位移平滑移动远程光标（手指不挡住小按钮），轻点屏幕或点击固定按键触发左键。
     - **直点模式**：一键切换为点哪点哪，适合大字阅读或快速选区。
     - **专用鼠标操作栏**：固定提供大触控热区的 **`左键点击`**、**`右键`**、**`拖拽`**（锁定按下/再次点击释放，方便单手拖窗口或框选文字）及模式切换按钮。
  3. **独立模拟滚轮控件**：屏幕右侧边缘常驻一条可拖移停靠（左/右手侧可切）的 **垂直模拟滚轮滑槽 + 上下微调按键**，单指上下推动滑块直接向远端窗口注入平滑 `wheel` 滚动，彻底隔绝“想翻页结果误点链接”的问题。
  4. **原生窗口切换抽屉 & 快捷按键条**：点击顶栏 `窗口` 呼出当前 Mac 运行中的应用与窗口清单（点选后 Mac 将窗口切至虚拟屏并铺满，同时提供「切回 Mac 物理屏」入口）；底部提供横向常用键条（`Esc`、`Tab`、`⌘C`、`⌘V`、`⌘W`、`⏎`、系统软键盘唤起）。
- **另一台 Mac 控屏模式**：
  - 默认直接渲染物理显示器并支持多显示器一键切换（及可选匹配本机比例的桌面虚拟屏）。
  - 顶部工具条支持 `快捷键直达` 开关：开启后拦截本地 `NSEvent` 并把 `⌘Tab`、`⌘W`、`⌘Q`、`⌘Space` 等系统热键直接送往远端 Mac，双指触控板滚轮、三指拖移和右键直接映射原生手势。

---

## 5. 本地数据模型（SQLite，被控端 macOS）

- `trusted_devices (device_id TEXT PRIMARY KEY, name TEXT, platform TEXT, pubkey_pem BLOB, created_at INT, last_seen_at INT, revoked INT)`
- `virtual_screen_profiles (profile_id TEXT PRIMARY KEY, device_key TEXT, orientation TEXT, base_width INT, aspect_w INT, aspect_h INT, font_step INT, behavior TEXT)`
- `placed_windows (id TEXT PRIMARY KEY, screen_id INT, pid INT, window_id INT, orig_x REAL, orig_y REAL, orig_w REAL, orig_h REAL, was_fullscreen INT, was_minimized INT, font_delta INT, updated_at INT)`
- `saved_display_modes (display_id INT PRIMARY KEY, mode_json TEXT, saved_at INT)`

---

## 6. 分端工程目录规划

- `crates/openuu-core`：信令协议、加密验签、设备信任存储、媒体会话状态机（封装 `libwebrtc`）、输入校验器。
- `crates/openuu-server`：独立可部署的 Rust + Axum 信令服务二进制，配合标准 Coturn 部署模板。
- `crates/openuu-nsh-ext`：NSH 原生扩展模块（`#[native_module("openuu/native")]`），向 TSX 暴露连接控制、设备授权、窗口列表、状态统计，不传视频帧像素。
- `ui/`：共用 **NSH + `nsh-coss`** TSX 界面（配对与 Passkey 引导、设备列表、手机/iPad HUD、Mac 控制条、Mac 宿主菜单栏与设置面板）。
- `bridges/macos-host`（Swift）：`ScreenCaptureKit`、`VideoToolbox`、`CGVirtualDisplay`、窗口布局恢复、音频采集、`CGEvent`、Keychain/Touch ID。
- `apps/ios`（Swift + `NativeShell.xcframework`）、`apps/android`（Kotlin + `nsh.aar`）、`apps/macos`（Swift/Rust 宿主）：各端轻量原生壳，负责注册 `openuu.video` 硬解视图、系统生物识别与 Passkey 通道。

---

## 7. 验证与质量门禁

1. **单元测试**：Rust 协议编解码、输入坐标/按键白名单、设备签名与吊销逻辑、`placed_windows` 恢复账本状态机、虚拟屏分辨率档位计算（含 `>= 800×525` 与剔除 `2w-1` 边界）。
2. **真机对照验证（先分项再组合）**：
   - **纯直连基线**：禁用 TURN，分别验证同 Wi-Fi 与跨公网（手机 5G ↔ 家/办公室 Mac）打洞成功率、首帧时间与选中路径。
   - **TURN 切换验证**：在阻断直连 UDP 的受控环境下，验证直连判定失败后能自动切入 Coturn 并显式标为「中继」。
   - **控屏与虚拟屏压力验证**：记录多端操控下的平均与 P95 交互延迟（本机回环/局域网目标 `< 60 ms`）、`>= 30 fps` 稳定性、`2×` HiDPI 小字清晰度、连续拖拽/模拟滚轮滚动流畅度、以及进程 `SIGKILL` 后重启的窗口与显示模式还原完整性。

---

## 8. 待后续实现阶段由研发展开的细节（Left to Builder）

- Coturn TLS/短期凭据（REST secret HMAC）生成与部署 Docker/Compose 模板。
- `libwebrtc` 各平台预编译静态库拉取与 Rust FFI 封装层具体目录组织。
- 各主流手机与平板逻辑宽度预设表（参照 `Snug` 公开机型比例参数独立整理维护）及虚拟鼠标悬浮停靠动画微调。
- 音频采样率重采样、回声抑制（在双端同时外放场景下）与剪贴板图片扩展预留。
