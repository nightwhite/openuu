# openuu 统一账户、Passkey 零信任加密库与跨端设备管理设计文档

> **状态**：已完成独立工程评审与边界定稿，待用户最终批准（批准后进入 `superpowers:writing-plans`）
> **选定方案**：方案 B + B1（SQLite 账户设备目录 + 原生 WebAuthn Passkey + PRF 零信任加密保险库 + 恢复密钥/扫码显式入口 + 左侧全设备分组管理 + 新设备自动互信直连）
> **关联基线**：在 [2026-12-03-openuu-v1-design.md](2026-12-03-openuu-v1-design.md) 既有低延迟 WebRTC 远控、虚拟屏与 `MasterIdentity` 密码学底座之上演进。
> **分支提示**：当前仓库活动分支 `feat/ci-and-verify` 绑定了 CI PR，本设计文档获批后将在独立功能分支上提交与实施，不污染现有 CI PR。

---

## 1. 设计目标与意图（Intent & Why）

openuu v1 的远控链路已打通，但当前处于「无账户、每两台设备逐一扫码/输入 6 位配对码、信令服务纯内存无持久化、前端仅内存暂存主机列表」的状态：
- 每新增一台手机、平板或 Mac，都要逐台重新扫码配对；
- 被控 Mac 一关机/休眠，在线列表里彻底消失，重启 App 后列表清空；
- 无法在一个统一视图里查看名下全部终端的在线状态、修改备注名或即时移除丢失设备；
- `openuu-server` 的 `GET /v1/hosts` 目前全局返回所有在线主机，缺少按账户隔离。

本次设计的目标是让 openuu 达到类似 **UU 远程** 的日常操控与设备管理体验，同时坚守**零传统账密、端到端零信任**的安全底线：
1. **同一把主密钥 = 同一个账户**：支持原生系统 **Passkey（iCloud 钥匙串 / Apple 密码 / Chrome & Google 密码管理器）** 刷 Face ID / Touch ID 登录并借助 `PRF` 自动解开加密保险库，同时保留密码管理器自动填充恢复密钥与扫码接入作为老系统/无 GMS 设备/跨域名场景的显式入口。
2. **全设备分组左侧栏（Desktop / iPad）+ 响应式管理（手机）**：打开 App 左侧常驻分组设备列表——**「我的电脑」**（可控 Mac，含本机标识与共享状态）与 **「手机与平板」**（所有已入网主控端），实时显示在线/离线状态与上次上线时间，选中即可一键连接、改备注名、管理本机共享或移除丢失设备。
3. **新设备自动互信直连 + 单机即时吊销**：新设备入网后自动签发由主密钥背书的单机设备证书，点左侧任意在线 Mac 即可直接连接，不再逐台扫 6 位码；设备丢失时，在任意已授权设备上点「移除设备」，服务端与所有在线/后续上线 Mac 立即拉黑并踢断其连接，同时通知目标端自动擦除本地缓存。

---

## 2. 目标、非目标与禁止事项（Goals, Non-Goals & Anti-Goals）

### 2.1 目标（Goals）
- **零私钥加密账户目录**：`openuu-server` 引入内置 **SQLite（WAL 模式，`rusqlite` bundled）**，单容器持久化账户、Passkey 凭据、加密保险库密文、全量设备目录与吊销日志，适配 Sealos 单容器挂载持久化卷部署。
- **全平台兼容矩阵（不抬高 v1 最低系统门槛）**：
  - 维持 v1 系统基线：**macOS 14+ / iOS 15+ / Android 8+ (API 26+)**。
  - **macOS 15+ / iOS 18+（自构建绑定域名）与支持 Credential Manager + PRF 的 Android**：完整 Passkey 刷脸 + PRF 零输入自动解开主密钥保险库。
  - **macOS 14 / iOS 16–17（自构建绑定域名）**：支持 Passkey 登录 + 显式恢复密钥自动填充/扫码解锁保险库。
  - **iOS 15 / Android 8 / 无 GMS 国产安卓 / 未绑定域名的苹果包**：显式支持「纯恢复密钥创建与登录账户（配合密码管理器自动填充）+ 扫码加入已有账户」，同样完整享有统一账户、左侧全设备分组管理与自动互信直连。
- **自动互信直连与双向密码学验签**：
  - 主控端连被控 Mac：凭主密钥签发的 `DeviceCertificate` 自动完成身份核验，无需二次人工确认；
  - 被控 Mac 防中间人：每台 Mac 的 `host_pubkey` 同样由主密钥签发进其 `DeviceCertificate`，控制端自动校验，无需逐台扫码钉扎。
- **App 内全设备管理界面**：
  - 桌面端 / iPad 宽屏：左侧常驻分组设备栏（**我的电脑** + **手机与平板**）+ 右侧详情/管理面板；
  - 手机窄屏：首页分组列表 + 点击进入操作/详情页；
  - 管理动作覆盖：**连接桌面、修改备注名、查看在线状态与上次上线时间、管理本机 Mac 共享与权限、查看/管理 Passkey、移除并吊销任意设备、退出当前设备**。
- **单机即时吊销且无旧路径绕过**：Mac 一旦绑定账户，**停用旧版 6 位配对码接入**，彻底杜绝已移除设备借旧配对白名单绕过吊销；旧版 6 位配对码仅保留给未登录账户的纯单机模式。

### 2.2 非目标（Non-Goals）
- 面向公众开放注册的多租户 SaaS（短信/邮件验证码注册、计费、配额、分布式集群）。当前面向个人及小范围私有部署，数据表以 `owner_id` 天然隔离多账户，后续需要时可平滑扩展。
- 极端「Apple ID / Google 账号连同锁屏生物识别一起失陷」场景下的全网强制主密钥轮换（见第 6 节威胁模型边界）。
- 离线队列发起设备吊销（移除设备需联网提交至 `openuu-server` 以即时踢断目标端）。
- 远程开关机（Wake-on-LAN / 远程关机重启）、文件传输、好友临时协助权限体系、Web 浏览器主控端、自定义多级设备文件夹。

### 2.3 禁止事项（Anti-Goals）
- **禁止静默兜底/降级**：当设备不支持 Passkey `PRF`、苹果构建未绑定当前服务器域名、或安卓无 GMS 时，**必须明确告知原因并由用户主动选择显式入口（密码管理器填充恢复密钥 / 扫码授权）**，绝不允许静默退化为明文传输私钥或信任未验签设备。
- **禁止服务端接触明文主私钥**：`openuu-server` 任何接口、日志、数据库表均不得接收或持久化未加密的 `MasterIdentity` 私钥种子。
- **禁止将开发逻辑或架构术语写进前端界面**：前端文案面向日常远程控制电脑的终端用户，简洁直观（例如「通行密钥」「恢复密钥」「我的电脑」「手机与平板」「离线」「移除设备」），禁止出现「PRF 扩展」「Ed25519」「SQLite」「WebAuthn RP ID」「AASA」等工程内部用语。
- **禁止污染 `reference/nsh` 子模块与开源许可边界**：不修改 `reference/nsh`，不引入 AGPL/GPL 代码。

---

## 3. 关键约束（Constraints）

1. **Passkey 域名与双端校验边界（自用自构建模式）**：
   - **服务端（`openuu-server`）**：全部通过环境变量外部化配置，不硬编码：
     - `OPENUU_DATA_DIR`（SQLite 目录，默认 `/data`）
     - `OPENUU_RP_ID`（固定 HTTPS 域名，如 `openuu.example.com`）
     - `OPENUU_RP_ORIGINS`（逗号分隔的允许 Origin，含 `https://<RP_ID>` 与 Android `android:apk-key-hash:<base64url>`）
     - `OPENUU_APPLE_APP_IDS`（AASA `webcredentials.apps`，如 `<TEAM_ID>.dev.openuu.app`）
     - `OPENUU_ANDROID_PACKAGE_NAME`（默认 `dev.openuu.app`）与 `OPENUU_ANDROID_CERT_SHA256`
   - **Apple 客户端（iOS / macOS）**：采用**自用自构建签名模式**——构建脚本读取构建期变量 `OPENUU_PASSKEY_DOMAIN` 写入 entitlements 的 `com.apple.developer.associated-domains`（`webcredentials:<domain>`）。运行时客户端核对服务端 `GET /v2/server-info` 返回的 `rp_id` 是否在当前包编译绑定的域名内；若不匹配，显式禁用该服务器的通行密钥按钮并提示使用恢复密钥或扫码接入。
   - **Android 客户端**：`assetlinks.json` 托管在服务端，Android 安装包无需按域名重新编译，可对接任意配置了其签名 SHA-256 指纹的 `openuu-server`。
2. **跨平台工程基线**：
   - iOS / Android 应用标识保持 `dev.openuu.app`，macOS 后台服务保持 `dev.openuu.hostd`（数据目录 `~/Library/Application Support/openuu`）。
   - Rust 工作空间版本 `1.97` / edition `2024`，已内置 `rusqlite`（bundled）、`ed25519-dalek`、`p256`、`axum`、`sha2`；新引入的加密/WebAuthn 依赖需保持纯 Rust、无额外系统 C 库依赖。
3. **单容器私有部署约束**：
   - `deploy/coturn/Dockerfile.signal` 维持单容器发布，SQLite 数据库文件落盘在可挂载目录 `${OPENUU_DATA_DIR}/signal.sqlite`，容器重启数据不丢失。
4. **本地与 CI 验证契约**：
   - `crates/openuu-core`、`crates/openuu-server`、`crates/openuu-hostd`、`crates/openuu-nsh-ext` 与 `ui/` 测试保持全自动可回归，不依赖外部云端即可完成全链路单元测试与回环集成测试。

---

## 4. 方案对比与选型记录（Approaches）

| 方案 | 核心思路 | 权衡与取舍 | 结论 |
|---|---|---|---|
| **方案 A** | `openuu-server` 内置 SQLite 零私钥设备目录 + 系统密码管理器自动填充主密钥（`openuu-rk1:...`）与扫码入网 | 跨平台 100% 通用、不绑死域名、单容器极简；但新设备首次接入仍需点一次密码自动填充或扫码，非纯刷脸 | 未单独选用（作为方案 B1 的显式恢复与无 Passkey 设备入口被完整吸收） |
| **方案 B（选定）** | 在方案 A 基础上，叠加三端原生系统 **Passkey（WebAuthn）** 刷脸/指纹登录，由服务端托管 `.well-known` 校验文件 | 固定 HTTPS 域名下实现原生刷脸即登录；代价是需配置域名与 Apple/Android 签名关联，开发与真机联调面更广 | **用户选定** |
| **方案 C** | 服务端保持纯内存无状态，离线列表与吊销全靠各端本地同步 | 电脑离线即消失、离线 Mac 易漏收吊销指令，无法满足可靠的 UU 远程级设备管理体验 | 淘汰 |

在方案 B 下，针对「Passkey 登录后如何获取端到端设备互信凭证」：

| 安全模型 | 机制 | 权衡 | 结论 |
|---|---|---|---|
| **B1（选定）：零信任加密保险库** | 用 Passkey `PRF` 派生密钥本地加密 `MasterIdentity` 私钥后以密文存服务端；同时保存一份恢复密钥在密码管理器。支持 PRF 的设备刷脸自动解开密文并签发设备证书；不支持 PRF 时显式提示用恢复密钥/扫码解锁 | 服务端零私钥、攻破服务端也伪造不出合法设备；支持 PRF 的现代系统全程零输入 | **用户选定** |
| **B2：信任自建服务端** | Passkey 登录后直接由 `openuu-server` 签发设备入网票据，Mac 信任自建服务端 | 完全不依赖 PRF 也无需恢复密钥；但服务端一旦失陷可注入非法设备 | 未选用 |

---

## 5. 核心系统设计（How It Works）

### 5.1 统一身份与密码学信任链（`crates/openuu-core`）

以既有 `MasterIdentity`（Ed25519 主密钥）为信任根，建立 4 个不可伪造的数据结构：

1. **账户标识（`OwnerId`）**
   - `owner_pubkey: [u8; 32]`（`MasterIdentity` 公钥）
   - `owner_id`: `hex(SHA-256("openuu-owner-v1:" || owner_pubkey))[0..32]`（32 字符十六进制，服务端按此隔离全部账户数据；UI 展示前 8 位缩写用于核对）

2. **加密主密钥保险库（`EncryptedMasterVault`）与 WebAuthn PRF 精确契约** *(架构师拍板：修正无用户名登录的 eval 输入与 Android 断言期取 PRF 行为)*
   - **WebAuthn PRF 输入必须为协议级常量**（因为无用户名 discoverable Passkey 登录在系统选中凭据前还不知道 `cred_id`，无法使用按凭据变化的 eval 输入）：
     - `WEBAUTHN_PRF_EVAL_FIRST = SHA-256("openuu-v2-webauthn-prf-eval-v1")`（32 字节固定常量，全平台一致）
   - **每凭据独立随机 HKDF 盐值与包裹密文**（存在服务端表 `account_vault_wraps`，按 `(owner_id, cred_id)` 索引，登录验签识别出 `cred_id` 后随响应下发）：
     - `version: u8`（`= 1`）
     - `hkdf_salt: [u8; 32]`（每次包裹随机生成，仅作 HKDF salt，不传给 WebAuthn eval）
     - `wrap_key = HKDF-SHA256(ikm = prf_output_first, salt = hkdf_salt, info = "openuu-v2-vault-wrap")`
     - `nonce: [u8; 12]`（随机）
     - `aad = "openuu-v2-vault-aad:" || owner_pubkey || cred_id_bytes`
     - `ciphertext = AES-256-GCM(key = wrap_key, nonce, plaintext = master_seed_32, aad)`
   - **恢复密钥（Recovery Key）**：沿用既有 `openuu-rk1:<base64url(master_seed_32)>` 格式，存入 iCloud 密码 / Chrome 密码管理器 / 1Password，用于非 PRF 设备、无 Passkey 设备或迁移服务器域名时显式建号/解锁。

3. **设备入网证书（`DeviceCertificate`）与 Mac 双进程归属** *(架构师拍板：一机一证双公钥 + `host_id === device_id` + 证书版本递增升级)*
   - 任何新设备解锁 `MasterIdentity` 后，用 `MasterIdentity` 签发一张设备证书：
     ```json
     {
       "version": 1,
       "cert_version": 1,
       "owner_pubkey_b64": "...",
       "device_id": "dev_<uuid>",
       "device_pubkey": { "alg": "ed25519" | "p256_spki_der", "spki_or_raw": [...] },
       "host_pubkey_b64": "...",
       "platform": "mac_os" | "ios" | "ipad_os" | "android",
       "capabilities": { "can_be_controlled": true, "can_control": true },
       "issued_at_unix": 1733280000,
       "owner_sig_b64": "..."
     }
     ```
   - **签名域分离**：签名原文采用定长规范编码 `openuu-v2-device-cert:` 前缀，覆盖上述全部字段。
   - **Mac 一机一证与双进程独立认证**：
     - 对所有 Mac（`platform == mac_os`），信令与远控协议里的 **`host_id` 与账户里的 `device_id` 严格相同（1:1 一致）**，左侧「我的电脑」里只出现一条记录。
     - Mac 上存在两个独立进程：前台 **Mac GUI App**（主控端，持 `device_pubkey` 私钥）与后台 LaunchAgent **`openuu-hostd`**（被控端，持既有 `~/Library/Application Support/openuu/host_ed25519.seed` 的 `host_pubkey` 私钥）。
     - `POST /v2/auth/device/challenge` & `/verify` 显式区分 `actor: "controller" | "host"`：`actor == "controller"` 用 `cert.device_pubkey` 验签，`actor == "host"` 用 `cert.host_pubkey_b64` 验签（仅当 `can_be_controlled == true`）。由此 `openuu-hostd` 在 Mac App 完全退出后仍能 24 小时独立续期令牌并维持在线状态，无需配置跨进程 Keychain Access Group。
     - **先登录账户、后开启共享**：若 Mac 首次登录时未启用 `hostd`，初次入网签发 `cert_version = 1, can_be_controlled = false, host_pubkey_b64 = null`；后续用户开启本机共享时，Mac App 通过 `hostd.sock` 读取 `host_pubkey_b64`，对同一 `device_id` 签发 `cert_version = 2, can_be_controlled = true, host_pubkey_b64 = Some(...)` 提交 `/v2/devices/enroll`（服务端仅在 `revoked == 0` 且 `cert_version` 严格递增时允许刷新证书），再通过 IPC 发送 `BindAccount` 通知 `hostd`。
   - `host_pubkey_b64` 经 `MasterIdentity` 签名后，所有主控端拉取设备列表即可本地自动校验并完成主机公钥钉扎，彻底取代逐台扫码。

4. **不可伪造的吊销日志（`RevocationEvent`）与并发序号控制** *(架构师拍板：两步在线 CAS 分配 `seq`)*
   - 移除设备为在线操作，采用两步 CAS 协议彻底避免多端并发移除同一 `seq` 冲突：
     1. 操作端调用 `POST /v2/devices/{device_id}/revoke/start`，服务端返回 `{ next_seq: max_seq + 1, missing_events: [...] }`。
     2. 操作端先校验并落盘 `missing_events`，经本机 Touch ID / Face ID 解锁 `MasterIdentity` 后签发：
        ```json
        {
          "version": 1,
          "owner_pubkey_b64": "...",
          "seq": 1,
          "revoked_device_id": "dev_<uuid>",
          "revoked_at_unix": 1733280100,
          "owner_sig_b64": "..."
        }
        ```
        （签名域分离前缀 `openuu-v2-revoke:`，覆盖全部字段）
     3. 提交 `POST /v2/devices/{device_id}/revoke/finish`。若期间另一端并发写先一步占用了 `next_seq`，服务端返回 `409 Conflict` 并附带最新 `missing_events` 与新的 `next_seq`，客户端校验增量后显式重签重试，**绝不静默丢弃、绝不假报成功**。
   - 目标 `device_id` 一旦进入吊销日志即永久作废（找回或重装后必须以新 `device_id` 重新入网）。

---

### 5.2 登录、入网与显式恢复流程（零静默兜底）

```text
场景 1A：首次创建账户（支持通行密钥的设备）
  输入服务器地址 → 客户端拉取 GET /v2/server-info 检查通行密钥可用性与域名匹配
  → 点击「使用通行密钥创建账户」→ 系统弹 Face ID / Touch ID 创建 Passkey（请求 PRF 扩展）
  → 本机生成 MasterIdentity，展示一次性恢复密钥（带标准密码自动填充框提示保存到 iCloud / Chrome）
  → PRF 三态精确处理（架构师拍板，解决 Android 断言期返回 PRF 的规范差异）：
      (1) 注册响应直接返回 prf.results.first（如 macOS 15+ / iOS 18+）
          → 直接本地加密 MasterIdentity 成 account_vault_wraps 上传
      (2) 注册响应返回 prf.enabled == true 但未带 results.first（Android Credential Manager 常见行为）
          → 明确提示「再验证一次指纹/面容以启用自动解锁」，立即执行一次 Passkey 断言拿到 prf.results.first 并上传密文包
      (3) prf.enabled == false 或系统不支持 PRF
          → 标记 supports_prf = 0，明确告知「此设备的通行密钥不支持自动解锁，已保存恢复密钥，新设备需填充恢复密钥或扫码解锁」
  → 本地生成单机子密钥 + 签发本机 DeviceCertificate → 调用 /v2/devices/enroll → 进入左侧设备管理主界面

场景 1B：首次创建账户（无 Passkey 设备 / 老系统 / 无 GMS 安卓 / 域名未绑苹果签名）
  输入服务器地址 → 界面显式展示「使用恢复密钥创建账户」
  → 本机生成 MasterIdentity，引导保存到系统密码管理器（iCloud / Chrome / 1Password）
  → 调用 POST /v2/auth/recovery/register（MasterIdentity 签名验签建号）
  → 签发本机 DeviceCertificate 并入网 → 进入左侧设备管理主界面（后续随时可在支持 Passkey 的设备上绑定通行密钥）

场景 2：新设备加入同一账户（手机 / 平板 / 另一台 Mac）
  入口 A（通行密钥登录）：
    点击「使用通行密钥登录」→ 携带固定 WEBAUTHN_PRF_EVAL_FIRST 触发系统生物识别
    → 服务端验签返回 owner_pubkey + 该 cred_id 对应的 vault_wrap（含 hkdf_salt）+ 短期入网令牌
    → [快路径：PRF 输出可用且存在 vault_wrap]
         本地 HKDF + AES-256-GCM 解出 MasterIdentity（全程零输入）
         → 生成本机子密钥 + 签发 DeviceCertificate → /v2/devices/enroll → 秒进左侧设备列表直连 Mac
    → [显式非 PRF 路径：该设备无 PRF 输出或无对应 vault_wrap]
         界面明确说明原因，提供两个显式操作：
         (1) 从密码管理器自动填充恢复密钥 openuu-rk1:... 解锁
         (2) 扫描已登录旧设备的「授权新设备二维码」（端到端密文一次传递主私钥，服务端不可见）
  入口 B（纯恢复密钥 / 扫码直接登录，适用于无 Passkey 设备或更换服务器域名）：
    直接选择「使用恢复密钥登录」（调用 /v2/auth/recovery/challenge + /verify）或「扫码加入已有账户」
    → 解锁 MasterIdentity 并签发本机 DeviceCertificate 入网；若当前设备支持通行密钥，提示可一键为当前域名新增一枚通行密钥

场景 3：日常重开 App 与被吊销自清理
  → 启动读取本地持久化 device_id + 单机子密钥 + DeviceCertificate
  → 调用 /v2/auth/device/challenge + /verify（actor = "controller"）换取短期会话令牌并连入 /ws
  → 若服务端或 WS 返回 device_revoked（或收到针对本 device_id 的合法 RevocationEvent）：
     立即断开全部连接、彻底擦除本地缓存的 MasterIdentity / DeviceCertificate / 会话令牌 / 子密钥，返回登录页并明确提示「此设备已被移除授权」
```

---

### 5.3 `openuu-server` 服务端改造（SQLite + WebAuthn + 实时目录）

#### 5.3.1 环境变量配置
沿用现有 `OPENUU_SERVER_BIND`、`OPENUU_STUN_URLS`、`OPENUU_TURN_URLS`、`OPENUU_TURN_SECRET`、`OPENUU_TURN_TTL`，新增：
- `OPENUU_DATA_DIR`：SQLite 目录（默认 `/data`，落盘 `${OPENUU_DATA_DIR}/signal.sqlite`）
- `OPENUU_RP_ID`：Passkey 固定 HTTPS 域名（未配置时 `passkey_enabled = false`，Passkey 接口返回 `503 passkey_not_configured`）
- `OPENUU_RP_ORIGINS`：逗号分隔允许 Origin（`https://<RP_ID>` 及 Android `android:apk-key-hash:...`）
- `OPENUU_APPLE_APP_IDS`：AASA `webcredentials.apps`（如 `<TEAM_ID>.dev.openuu.app`）
- `OPENUU_ANDROID_PACKAGE_NAME`（默认 `dev.openuu.app`）与 `OPENUU_ANDROID_CERT_SHA256`
- `OPENUU_ALLOW_LEGACY_MODE`（默认 `0`；仅在设为 `1` 时开放完全隔离的 v1 纯单机无账户信令通道，仅供未登录账户的独立 Mac 或局部测试使用）

#### 5.3.2 SQLite 表结构（`signal.sqlite`，WAL + Foreign Keys）
- `accounts (owner_id TEXT PRIMARY KEY, owner_pubkey_b64 TEXT NOT NULL UNIQUE, display_name TEXT NOT NULL, created_at INT NOT NULL)`
- `passkey_credentials (cred_id_b64 TEXT PRIMARY KEY, owner_id TEXT NOT NULL REFERENCES accounts(owner_id), label TEXT NOT NULL, public_key_cose BLOB NOT NULL, sign_count INT NOT NULL, supports_prf INT NOT NULL, created_at INT NOT NULL, last_used_at INT NOT NULL)`
- `account_vault_wraps (owner_id TEXT NOT NULL, cred_id_b64 TEXT NOT NULL REFERENCES passkey_credentials(cred_id_b64) ON DELETE CASCADE, version INT NOT NULL, hkdf_salt_b64 TEXT NOT NULL, nonce_b64 TEXT NOT NULL, ciphertext_b64 TEXT NOT NULL, updated_at INT NOT NULL, PRIMARY KEY (owner_id, cred_id_b64))`
- `devices (device_id TEXT PRIMARY KEY, owner_id TEXT NOT NULL REFERENCES accounts(owner_id), display_name TEXT NOT NULL, platform TEXT NOT NULL, can_be_controlled INT NOT NULL, can_control INT NOT NULL, sharing_enabled INT NOT NULL DEFAULT 1, host_pubkey_b64 TEXT, cert_version INT NOT NULL DEFAULT 1, device_cert_json TEXT NOT NULL, created_at INT NOT NULL, last_seen_at INT NOT NULL, revoked INT NOT NULL DEFAULT 0)`
- `revocations (owner_id TEXT NOT NULL REFERENCES accounts(owner_id), seq INT NOT NULL, revoked_device_id TEXT NOT NULL, revoked_at INT NOT NULL, event_json TEXT NOT NULL, PRIMARY KEY (owner_id, seq))`
- `auth_challenges`（内存 TTL challenge 表，120 秒过期、一次性消费）

#### 5.3.3 HTTP API 与 `.well-known` 端点
| 路径 | 鉴权 | 用途 |
|---|---|---|
| `GET /healthz` | 公开 | 健康检查（保持现有契约） |
| `GET /.well-known/apple-app-site-association` | 公开 | Apple WebCredentials 关联配置（`application/json`） |
| `GET /.well-known/assetlinks.json` | 公开 | Android Digital Asset Links 配置 |
| `GET /v2/server-info` | 公开 | 返回 `passkey_enabled`, `rp_id`, `protocol_version` |
| `POST /v2/auth/passkey/register/start` & `/finish` | 建号公开 / 追加 Passkey 需会话令牌 + `MasterIdentity` 签名 | WebAuthn Passkey 注册，支持立即或断言后写入 `account_vault_wraps` |
| `POST /v2/auth/passkey/vault` | 账户会话令牌 + `MasterIdentity` 签名 | 为刚完成断言取 PRF 的 Passkey 上传 `account_vault_wraps` |
| `POST /v2/auth/passkey/login/start` & `/finish` | 公开（验 WebAuthn 断言） | Passkey 刷脸登录，返回 `owner_pubkey`、对应 `vault_wrap`（含 `hkdf_salt`）与短期入网令牌 |
| `POST /v2/auth/recovery/challenge` & `/verify` | `MasterIdentity` 签名 | 纯恢复密钥创建账户（若 `owner_id` 尚不存在则支持显式 `create_if_missing: true` 建号）或登录已有账户 |
| `POST /v2/auth/device/challenge` & `/verify` | `DeviceCertificate` + 对应 `actor`（`controller`/`host`）子密钥签名 | 已入网设备（含后台 `openuu-hostd`）日常免刷 Passkey 换取短期会话令牌；已吊销设备直接返回 `403 device_revoked` |
| `GET /v2/account/passkeys` & `DELETE /v2/account/passkeys/{cred_id}` | 会话令牌 + `MasterIdentity` 签名 | 查看与移除账户名下 Passkey |
| `GET /v2/devices` | 账户会话令牌 | 拉取本账户全部未吊销设备（含实时 `online`、`sharing_enabled`、`last_seen_at`、`device_cert_json`）与 `revocations` |
| `POST /v2/devices/enroll` | 账户会话令牌 + 合法 `DeviceCertificate` | 注册新设备或按严格递增 `cert_version` 升级同一未吊销设备的证书（如补绑 `host_pubkey_b64`），实时广播 |
| `PATCH /v2/devices/{device_id}` | 账户会话令牌 | 修改设备备注名（1–40 字符校验）或本机 `sharing_enabled` 开关，实时广播 |
| `POST /v2/devices/{device_id}/revoke/start` & `/finish` | 会话令牌 + 合法 `RevocationEvent`（两步 CAS） | 校验递增 `seq`（并发冲突返 `409` + 增量事件）、落盘吊销表、踢断目标 WS、广播 `RevocationSync` |
| `GET /v1/ice-config` | 账户会话令牌（或显式开启 `OPENUU_ALLOW_LEGACY_MODE=1` 时兼容旧主机查询） | 下发 STUN/TURN 凭据，阻断匿名滥用 |
| `GET /v1/hosts` | 仅在 `OPENUU_ALLOW_LEGACY_MODE=1` 时开放（默认返回 `404` / 关闭） | 消除全局裸露主机列表隐患 |

#### 5.3.4 账户隔离的实时 WebSocket（`/ws`）
- **严格隔离**：账户模式首帧发送 `AuthSession { session_token, device_id, actor, last_revocation_seq }`，归入 `owner_id` 命名空间，与可选的 legacy 通道物理隔离，绝不跨账户路由任何信令。
- **实时目录事件推送**（扩展 `SignalMessage`）：
  - `DeviceDirectorySnapshot { devices, revocations, max_revocation_seq }`：建连立即下发；
  - `RevocationAck { applied_seq }`：被控端 `openuu-hostd` 验证落盘吊销日志后回报；**服务端在收到匹配最新 `max_revocation_seq` 的 `RevocationAck` 前，暂不向该主机转发任何 `ConnectHello`** *(架构师拍板：彻底封死离线主机刚重连瞬间的竞态窗口)*；
  - `DevicePresenceChanged { device_id, online, last_seen_at, sharing_enabled }`；
  - `DeviceRenamed { device_id, display_name }`；
  - `RevocationSync { events }`：吊销发生时立即推给同账户在线端，并强制断开目标设备 WS（先发 `Error { code: "device_revoked" }`）。

---

### 5.4 `openuu-hostd` 被控端改造（自动互信直连 + 互斥隔离 + 实时吊销）

1. **账户绑定持久化与 IPC 热更新**
   - `openuu-hostd` 在 `openuu.sqlite` 新增 `host_account_binding`（`signal_url`, `owner_id`, `owner_pubkey_b64`, `device_id`, `display_name`, `device_cert_json`, `sharing_enabled`, `last_revocation_seq`）与 `revocation_events`（`seq`, `revoked_device_id`, `event_json`）。
   - Unix Socket IPC（`hostd.sock`）新增指令：`BindAccount`、`UpdateHostName`、`SetSharingEnabled`、`SyncRevocations`、`UnbindAccount`。Mac App 登录后通过 IPC 完成绑定与热重连，告别手工写 LaunchAgent 环境变量（保留环境变量覆盖供 CI/回环测试）。
   - `openuu-hostd` 启动后自主通过 `POST /v2/auth/device/challenge`（`actor = "host"`，用本机 `HostIdentity` 签名）获取并自动续期短期会话令牌，Mac GUI App 关闭期间持续保持在线。

2. **账户模式与旧版 6 位配对码严格互斥（用户拍板）**
   - 当 `host_account_binding` 存在时：
     - `BindAccount` 原子清空旧版无证书 `trusted_devices` 记录（前端在首次绑定时若检测到旧配对记录，显式提示用户「绑定账户后旧的 6 位码临时配对将失效，由账户设备统一接管」）；
     - `StartPairing` / `PairRequest` 拒绝执行并返回 `account_mode_active`；
     - 任何未携带 `device_cert_json` 的 `ConnectHello` 一律拒绝（`Error { code: "account_cert_required" }`）。
   - 仅当 Mac 未绑定任何账户时，才允许使用原有的纯单机 6 位配对码模式。

3. **零扫码自动互信握手与吊销强制拦截**
   - 建连 `/ws` 后必须先验证并落盘 `DeviceDirectorySnapshot.revocations`、发送 `RevocationAck` 后才进入可接单状态。
   - 收到 `ConnectHello { host_id, device_id, device_cert_json, known_revocation_seq }`（`host_id == local device_id`）：
     1. 若 `sharing_enabled == false` → 返回 `Error { code: "sharing_disabled" }`；
     2. 若 `device_id` 在本地 `revocation_events` 中 → 返回 `Error { code: "device_revoked" }`；
     3. 校验 `device_cert_json` 必须存在且签名合法、归属本机 `owner_pubkey`、`cert.device_id == device_id` 且 `cert.capabilities.can_control == true`；
     4. 若 `known_revocation_seq > local_last_revocation_seq`（额外纵深防御），主动补拉增量吊销并校验后再放行；
     5. 校验通过后生成随机 32 字节 `nonce`，用 `HostIdentity` 签名下发 `ConnectChallenge`，并在 `ConnectResponse` 严格验证控制端单机子密钥签名。
   - 收到 `RevocationSync` 后立即验签落盘，若当前正在控屏的 `active_device` 在吊销集合内，立刻触发既有 `session_abort_notify` **秒断 WebRTC 连接并自动还原虚拟屏与窗口布局**。

---

### 5.5 客户端 UI / UX 与跨端交互设计（`ui/`）

严格面向终端用户，语言自然直观，不暴露任何密码学或实现术语。

#### 5.5.1 桌面端（macOS）与 iPad 宽屏：经典左侧分组侧边栏布局

```text
┌───────────────────────────┬────────────────────────────────────────────────┐
│ ● openuu       [账户/安全] │                                                │
│ 账户 8F3A·92C1 · 已同步    │  Mac Studio（工作室）              [● 在线]    │
├───────────────────────────┤  macOS · 最近活跃：刚刚                         │
│                           │                                                │
│ 我的电脑 (3)              │  ┌──────────────────────────────────────────┐  │
│  ● Mac Studio      [本机] │  │             [  连接桌面  ]               │  │
│  ● MacBook Pro            │  └──────────────────────────────────────────┘  │
│  ○ 公司 iMac       离线   │                                                │
│                           │  设备信息与管理                                │
│ 手机与平板 (2)            │  · 设备备注名：[ Mac Studio（工作室） ] [保存] │
│  ● 我的 iPhone            │  · 设备编号：  A1B2-C3D4-E5F6                  │
│  ○ iPad Pro        2小时前 │                                                │
│                           │  安全操作                                      │
│                           │  [ 移除此设备 ]（移除后立即收回访问权限）       │
├───────────────────────────┤                                                │
│ [+ 添加新设备]            │                                                │
└───────────────────────────┴────────────────────────────────────────────────┘
```

- **左侧边栏（固定宽约 240–260 pt，支持滚动）**：
  - **顶栏**：服务器同步状态点 + 账户缩写标识 + **「账户与安全」**入口。
  - **分组 1 · 我的电脑**：展示全部 `mac_os` 设备（排序：在线优先 → 本机置顶 → 最近活跃）；状态点区分「在线（绿）/ 已暂停共享（黄）/ 离线（灰）」，当前 Mac 带「本机」徽标。
  - **分组 2 · 手机与平板**：展示全部 `ios` / `ipad_os` / `android` 设备，显示在线点、备注名、「本机」徽标及离线时的上次活跃时间。
  - **底栏**：**「添加新设备」**按钮（展示本账户一键授权二维码与服务器地址）。
- **右侧详情与管理面板**：
  - **选中其他 Mac**：主按钮 **「连接桌面」**（离线或已暂停共享时禁用并明示状态）、在线/最近活跃信息、内联修改备注名、**「移除设备」**（需本机指纹/面容确认）。
  - **选中「本机 Mac」**：不显示自连按钮；集中管理本机共享——**允许远程连接总开关**、屏幕录制与辅助功能权限徽标、后台共享服务启停、修改本机名称、以及「添加新设备」快捷入口。
  - **选中「手机与平板」**：设备类型、在线/最近活跃时间、内联修改备注名；其他设备显示 **「移除设备」**（触发生物识别并即时吊销），本机显示 **「退出此设备」**（解绑并登出本机，若为账户最后一台设备则先提醒确认已备份恢复密钥）。
- **进入控屏**：点击「连接桌面」全窗口切换至 `DesktopViewer`（Mac）或 `MobileHud`（iPad），断开后回到左侧分栏主界面并保留原选中设备。

#### 5.5.2 手机窄屏（iPhone / Android 手机）响应式适配
- 首页直接展示**两级分组列表**（「我的电脑」+「手机与平板」），顶栏放同步状态与「账户与安全」；
- **我的电脑**项自带快捷「连接」按钮，点整行进入设备管理详情页（改名、看状态、移除）；
- **手机与平板**项点击进入管理详情页（改名、移除丢失设备、退出本机）；
- 顶栏/底栏提供「添加新设备」入口。

#### 5.5.3 登录引导与「账户与安全」页
- **未登录状态**：输入服务器地址后，根据设备能力与服务器配置清晰展示可用入口：
  - 支持通行密钥且域名匹配：主按钮 **「使用通行密钥登录」** / **「使用通行密钥创建账户」** + 次入口 **「使用恢复密钥或扫码接入」**；
  - 不支持通行密钥或域名未绑定：明确说明原因，主入口为 **「使用恢复密钥登录 / 创建账户」**（带标准密码管理器自动填充框）与 **「扫码加入已有账户」**。
- **账户与安全页**：
  - 已绑定的通行密钥列表（支持「添加新通行密钥」与删除单枚通行密钥）；
  - 查看/备份恢复密钥（经本机生物识别后显示 `openuu-rk1:...`，方便存入 Apple 密码 / Chrome 密码管理器）；
  - 服务器地址与「退出此设备」。

---

### 5.6 多端原生桥接与本地持久化边界

| 模块 | 新增职责 |
|---|---|
| `crates/openuu-core` | 新增 `account` 模块：`OwnerId`、`DeviceCertificate`（含 `cert_version` 与双公钥）、`RevocationEvent`、`EncryptedMasterVault`（固定 PRF eval 常量 + HKDF-SHA256 + AES-256-GCM）、`SignalMessage` v2 变体、统一错误码。 |
| `crates/openuu-server` | SQLite 存储层（`storage.rs`）、WebAuthn Passkey 校验与 `.well-known` 路由（`webauthn.rs`）、账户/恢复/设备/两步 CAS 吊销 REST API（`account_api.rs`）、账户隔离的 WS 广播中心与主机 `RevocationAck` 门禁。 |
| `crates/openuu-hostd` | `host_account_binding` + `revocation_events` 落盘、IPC 扩展、独立 `actor = "host"` 会话续期、`ConnectHello` 证书自动验签、账户模式下禁用 legacy 6 位码、实时 `RevocationSync` 踢断与布局还原。 |
| `crates/openuu-nsh-ext` + `apps/macos` | macOS 通过 `ASAuthorizationController`（macOS 15+ 支持 PRF，macOS 14 支持无 PRF Passkey）桥接 Passkey，编译期写入 `OPENUU_PASSKEY_DOMAIN` 进 Associated Domains；Keychain（受 Touch ID 保护）持久化主密钥与设备会话；暴露 `OpenuuAccount` 原生模块与实时目录事件流。 |
| `apps/ios` | `ASAuthorizationController`（iOS 18+ PRF / iOS 16–17 无 PRF Passkey / iOS 15 显式恢复密钥路径）+ 编译期 `OPENUU_PASSKEY_DOMAIN` Associated Domains；Keychain + Secure Enclave 持久化设备身份、会话、缓存列表；支持收到 `device_revoked` 自动擦除。 |
| `apps/android` | 引入 `androidx.credentials:credentials` 与 `credentials-play-services-auth`（实现注册后断言取 PRF 三态流）；无 GMS / Android 8 设备显式上报 `passkeySupported = false` 走恢复密钥/扫码；Keystore + BiometricPrompt 持久化与吊销自擦除。 |
| `ui/` | 宽屏左侧分组 `WorkspaceShell` + 窄屏分组首页、`AuthScreen`、`DeviceDetailPanel`、`AccountSecurityScreen`、`EnrollDeviceModal`，兼容既有 `DesktopViewer` 与 `MobileHud`。 |

---

## 6. 威胁模型与边界场景处理（Security & Edge Cases）

1. **服务端数据库泄露 / 被攻破**：
   - 攻击者仅能拿到 `owner_pubkey`、Passkey 公钥、已签名的 `DeviceCertificate` 与 `EncryptedMasterVault` 密文；无法解出 `MasterIdentity` 私钥，也无法伪造新 `DeviceCertificate` 连入任何 Mac。
2. **设备丢失（明确安全前提：丢失设备处于锁屏状态，机主生物识别与 Apple / Google 账号未被破解）**：
   - 机主在任意剩余设备上刷指纹/面容点击「移除设备」→ 两步 CAS 签发 `RevocationEvent` → 服务端立即断开丢失设备 WS 并广播给在线 Mac → 离线 Mac 重连先同步吊销再接单 → 丢失设备一旦收到 `device_revoked` 立即自动擦除本地缓存的主密钥、证书与子密钥。
   - *边界说明*：若极端情况下连机主的 Apple ID / Google 账号和解锁密码都一并失陷，需由机主在 Apple / Google 账户端删掉对应通行密钥并在 openuu 新建主密钥重建信任根（本设计不做全网强制主密钥轮换）。
3. **更换服务器域名（Passkey RP ID 变更）**：
   - 迁移到新域名时，用户通过密码管理器填充 `openuu-rk1:...` 恢复密钥解锁同一 `MasterIdentity` → 为新域名注册新 Passkey 并重新包裹 `EncryptedMasterVault` → 账户身份与设备互信链保持连续。
4. **旧系统 / 无 GMS 安卓 / 域名未绑苹果签名**：
   - 原生层如实回传 `passkeySupported` 与 `prfSupported`，UI 明确提示原因并引导使用密码管理器恢复密钥或扫码接入，绝不静默降级。
5. **并发移除设备**：
   - 通过两步 CAS `seq` 与 `409 Conflict` 增量重试保证每次移除都严格落盘生效，不丢事件、不误报成功。
6. **离线启动**：
   - 各端本地持久化最近一次设备列表快照，断网启动即刻展示并明示「未连接服务器 · 重连中」，重连后以服务端快照为准刷新。

---

## 7. 建议分阶段交付顺序（Implementation Phasing）

后续在编写实施计划（`superpowers:writing-plans`）时建议拆为 4 个独立可验证阶段：
- **阶段 1（密码学底座 + 服务端目录与 WebAuthn）**：`openuu-core` 证书/保险库/吊销模型（含固定 PRF eval 常量测试向量）+ `openuu-server` SQLite 存储、WebAuthn Passkey 接口、恢复密钥建号/登录接口、`.well-known` 路由、两步 CAS 吊销与 WS 账户隔离 + `RevocationAck` 门禁。
- **阶段 2（被控端自动互信、互斥隔离与实时吊销）**：`openuu-hostd` 账户持久化绑定、IPC 扩展、独立 `actor = "host"` 会话续期、账户模式下禁用旧 6 位码、`ConnectHello` 证书自动验签与 `RevocationSync` 实时踢断测试。
- **阶段 3（共享 UI 左侧全设备分组管理）**：`ui/` 登录与恢复引导、桌面/iPad 左侧分组侧边栏 + 右侧管理面板、手机窄屏适配、账户与通行密钥管理页（含 `nsh test ui` 自动化测试）。
- **阶段 4（三端原生 Passkey 桥接与本地持久化）**：macOS / iOS `ASAuthorizationController`（含 PRF 与编译期 `OPENUU_PASSKEY_DOMAIN`）、Android `CredentialManager`（含注册后断言取 PRF 三态流）、三端安全持久化与被吊销自动擦除、`scripts/verify-e2e.sh` 回归契约更新。

---

## 8. 留给实施阶段的工程细节（Left to Builder）

- `openuu-server` 具体选用的纯 Rust WebAuthn 验签 crate（例如 `webauthn-rs-core` vs 精简 `coset`/`p256` 验证）及其在 `Cargo.lock` 中的体积控制。
- 「扫码从已有设备授权新设备」的短时 X25519 密文交换消息格式（端到端加密、单次消费、120 秒过期、服务端不可见明文）。
- 三端本地会话令牌的精确有效期、刷新窗口与 WebSocket 指数退避重连参数。
- UI 侧边栏的具体像素间距、暗色/亮色主题 token 细节（基于既有 `ui/theme.json` 与 `UiPrimitives.tsx` 保持视觉一致）。
- Sealos 部署模板中挂载 `/data` 持久化存储卷及配置 `OPENUU_RP_ID` / `OPENUU_APPLE_APP_IDS` / `OPENUU_ANDROID_CERT_SHA256` 的示例说明。
