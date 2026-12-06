import { expect, open, test } from "nsh/test";

test("mobile HUD renders virtual mouse buttons, drag lock, edge scroll wheel, and window drawer", async () => {
  const app = await open("../App.tsx", {
    host: {
      params: {
        formFactor: "phone",
        initialScreen: "control",
        hostName: "Mac Studio",
      },
    },
  });

  await app.host.send("windows", [
    {
      window_id: 101,
      pid: 500,
      app_name: "Safari",
      title: "设计文档",
      is_on_virtual_display: true,
    },
  ]);

  expect(app.shows("Mac Studio")).toBe(true);
  expect(app.shows("窗口")).toBe(true);
  expect(app.shows("断开")).toBe(true);
  expect(app.shows("左键")).toBe(true);
  expect(app.shows("右键")).toBe(true);
  expect(app.shows("拖拽")).toBe(true);
  expect(app.shows("触控板")).toBe(true);
  expect(app.shows("滚轮")).toBe(true);
  expect(app.shows("换侧")).toBe(true);
  expect(app.shows("键盘")).toBe(true);

  await app.press("拖拽");
  await app.waitFor("拖拽锁定");

  await app.press("触控板");
  await app.waitFor("直点");

  await app.press("窗口");
  await app.waitFor("切回 Mac 物理屏");
  expect(app.shows("Safari")).toBe(true);
});

test("mac viewer renders display switcher and shortcut passthrough without mobile bar", async () => {
  const app = await open("../App.tsx", {
    host: {
      params: {
        formFactor: "desktop",
        initialScreen: "control",
        hostName: "Mac Studio",
      },
    },
  });

  expect(app.shows("快捷键直达")).toBe(true);
  expect(app.shows("主显示器")).toBe(true);
  expect(app.shows("拖拽")).toBe(false);
});

test("devices, pairing wallet, and host panel show clean end-user Chinese copy", async () => {
  const app = await open("../App.tsx");
  expect(app.shows("我的 Mac 设备")).toBe(true);

  await app.press("配对新 Mac");
  await app.waitFor("生成恢复密钥");
  await app.press("生成恢复密钥");
  await app.waitFor("text:/^openuu-rk1:/");

  await app.press("返回");
  await app.press("本机共享设置");
  await app.waitFor("已授权设备");

  const allText = app.texts().join("\n");
  for (const forbidden of ["fallback", "WebRTC", "QuickJS", "CGVirtualDisplay", "ICE"]) {
    expect(allText.includes(forbidden)).toBe(false);
  }
});

test("derives tablet formFactor for ipad_os, avoids fake 12ms latency, and passes font_delta 0", async () => {
  const sentControls: unknown[] = [];
  const app = await open("../App.tsx", {
    host: {
      params: {
        platform: "ipad_os",
        widthPt: 1024,
        heightPt: 1366,
        scale: 2,
        initialScreen: "control",
        hostName: "Mac Studio",
      },
      handlers: {
        "openuu.attachSession": () => ({ ok: true }),
        "openuu.sendControl": (data: unknown) => {
          sentControls.push(data);
          return { ok: true };
        },
        "openuu.disconnectSession": () => ({ ok: true }),
        "openuu.focusIme": () => ({ focused: true }),
      },
    },
  });

  // Must start at 0 ms (not fake 12 ms) until real stats arrive.
  expect(app.shows("直连 12 ms · 60 fps")).toBe(false);
  expect(app.shows("直连 0 ms · 0 fps")).toBe(true);
  expect(app.shows("拖拽")).toBe(true);
  expect(app.shows("剪贴板")).toBe(true);
  expect(app.shows("静音")).toBe(true);

  await app.host.send("remoteControl", {
    type: "window_list",
    windows: [
      { window_id: 202, pid: 700, app_name: "Xcode", title: "Project", is_on_virtual_display: false },
    ],
  });

  await app.press("窗口");
  await app.waitFor("Xcode");
  await app.press("Xcode");

  expect(
    sentControls.some(
      (c: any) => c && c.type === "switch_window" && c.window_id === 202 && c.font_delta === 0,
    ),
  ).toBe(true);
});

test("embedded ios flow pairs and connects via openuu.* host handlers with honest errors", async () => {
  const app = await open("../App.tsx", {
    host: {
      params: {
        platform: "ios",
        widthPt: 393,
        heightPt: 852,
        scale: 3,
      },
      handlers: {
        "openuu.pair": (data: any) => {
          if (data?.code === "000000") {
            throw new Error("配对码无效或已过期");
          }
          return {
            hostId: "mac-home",
            hostName: "家里 Mac",
            hostPubkeyB64: "AAAA",
            fingerprint: "FP-HOME-1234",
            signalUrl: "wss://signal.example.com/ws",
          };
        },
        "openuu.attachSession": () => ({ ok: true }),
        "openuu.sendControl": () => ({ ok: true }),
        "openuu.disconnectSession": () => ({ ok: true }),
      },
    },
  });

  // Mobile device screen hides desktop-only Host Share Settings button.
  expect(app.shows("本机共享设置")).toBe(false);
  expect(app.shows("配对新 Mac")).toBe(true);

  await app.press("配对新 Mac");
  await app.waitFor("确认配对");

  await app.type("例如 482910", "000000");
  await app.press("确认配对");
  await app.waitFor("配对码无效或已过期");
});

test("auth screen shows explicit passkey domain mismatch notice and recovery-key / QR entry without silent fallback", async () => {
  const app = await open("../App.tsx", {
    host: {
      params: {
        formFactor: "desktop",
        initialScreen: "auth",
      },
      handlers: {
        "openuu.account.loadLocalState": () => ({ signedIn: false, state: null }),
        "openuu.account.probeServer": () => ({
          protocolVersion: 2,
          passkeyEnabled: true,
          rpId: "other.example.com",
          prfEvalFirstB64: "AAAA",
          signalUrl: "wss://other.example.com/ws",
        }),
        "openuu.passkey.capability": () => ({
          supported: true,
          prfSupported: true,
          domainMatched: false,
          reason: "当前安装包未绑定该服务器域名，无法使用通行密钥登录，请改用恢复密钥或扫码加入。",
        }),
      },
    },
  });

  await app.waitFor("登录或创建账户");
  await app.press("连接服务器");
  await app.waitFor("当前安装包未绑定该服务器域名，无法使用通行密钥登录，请改用恢复密钥或扫码加入。");
  expect(app.shows("使用恢复密钥登录")).toBe(true);
  expect(app.shows("扫码加入已有账户")).toBe(true);
});

test("android assertion-time PRF notice and non-PRF explicit recovery prompt render cleanly", async () => {
  const app = await open("../App.tsx", {
    host: {
      params: {
        platform: "android",
        widthPt: 412,
        heightPt: 915,
        scale: 3,
        initialScreen: "auth",
      },
      handlers: {
        "openuu.account.loadLocalState": () => ({ signedIn: false, state: null }),
        "openuu.account.probeServer": () => ({
          protocolVersion: 2,
          passkeyEnabled: true,
          rpId: "openuu.example.com",
          prfEvalFirstB64: "AAAA",
          signalUrl: "wss://openuu.example.com/ws",
        }),
        "openuu.passkey.capability": () => ({
          supported: true,
          prfSupported: true,
          domainMatched: true,
        }),
        "openuu.passkey.register": () => ({
          prfState: "needs_assertion",
          challengeId: "ch-1",
          credentialIdB64: "cred-1",
          clientDataJsonB64: "cdj",
          attestationObjectB64: "att",
        }),
        "openuu.passkey.login": () => ({
          prfState: "unsupported",
          challengeId: "ch-2",
          credentialIdB64: "cred-1",
          clientDataJsonB64: "cdj",
          authenticatorDataB64: "auth",
          signatureB64: "sig",
        }),
        "openuu.account.completePasskeyLogin": () => ({
          needsRecoveryUnlock: true,
          ownerId: "aabbccdd11223344aabbccdd11223344",
          ownerPubkeyB64: "AAAA",
        }),
      },
    },
  });

  await app.waitFor("登录或创建账户");
  await app.press("连接服务器");
  await app.waitFor("使用通行密钥创建账户");

  // Android registration returning prfState="needs_assertion" shows explicit second-confirmation prompt
  await app.press("使用通行密钥创建账户");
  await app.waitFor("请再次验证指纹或面容以完成密钥加密绑定");

  // Passkey login returning prfState="unsupported" explicitly opens recovery-key unlock without silent bypass
  await app.press("使用通行密钥登录");
  await app.waitFor("当前系统不支持免密自动解锁，请输入恢复密钥完成本机解锁");
});

test("revoked_self event wipes session and redirects to auth screen with clear Chinese notice", async () => {
  const app = await open("../App.tsx", {
    host: {
      params: {
        formFactor: "desktop",
        initialScreen: "account_security",
      },
      handlers: {
        "openuu.account.loadLocalState": () => ({
          signedIn: true,
          state: {
            ownerId: "a1b2c3d4e5f60718a1b2c3d4e5f60718",
            ownerShortId: "A1B2·C3D4",
            ownerPubkeyB64: "AAAA",
            displayName: "办公室 Mac",
            deviceId: "dev_mac_1",
            signalUrl: "wss://openuu.example.com/ws",
            certVersion: 1,
            deviceCertJson: "{}",
            sharingEnabled: true,
            canBeControlled: true,
            maxRevocationSeq: 1,
            cachedDevices: [
              {
                deviceId: "dev_mac_1",
                displayName: "办公室 Mac",
                platform: "mac_os",
                canBeControlled: true,
                canControl: true,
                sharingEnabled: true,
                deviceCertJson: "{}",
                certVersion: 1,
                online: true,
                lastSeenAt: 1733280000,
                isCurrentDevice: true,
              },
            ],
            revokedDeviceIds: [],
          },
        }),
        "openuu.account.listPasskeys": () => ({ passkeys: [] }),
      },
    },
  });

  await app.waitFor("账户与安全");
  await app.host.send("accountEvent", { type: "revoked_self", reason: "device_revoked" });
  await app.waitFor("text:/此设备已被移除授权/");
  expect(app.shows("登录或创建账户")).toBe(true);
});

test("account security screen lists passkeys, allows adding/deleting, and never leaks forbidden engineering jargon", async () => {
  let deletedCred = "";
  let passkeys = [
    {
      cred_id_b64: "cred-icloud-01",
      label: "iCloud 钥匙串",
      supports_prf: true,
      has_vault_wrap: true,
      created_at: 1733280000,
      last_used_at: 1733280100,
    },
  ];
  const app = await open("../App.tsx", {
    host: {
      params: {
        formFactor: "desktop",
        initialScreen: "account_security",
      },
      handlers: {
        "openuu.account.loadLocalState": () => ({
          signedIn: true,
          state: {
            ownerId: "a1b2c3d4e5f60718a1b2c3d4e5f60718",
            ownerShortId: "A1B2·C3D4",
            ownerPubkeyB64: "AAAA",
            displayName: "办公室 Mac",
            deviceId: "dev_mac_1",
            signalUrl: "wss://openuu.example.com/ws",
            certVersion: 1,
            deviceCertJson: "{}",
            sharingEnabled: true,
            canBeControlled: true,
            maxRevocationSeq: 0,
            cachedDevices: [],
            revokedDeviceIds: [],
          },
        }),
        "openuu.account.listPasskeys": () => ({ passkeys }),
        "openuu.account.deletePasskey": (data: any) => {
          deletedCred = String(data?.credIdB64 ?? "");
          passkeys = passkeys.filter((p) => p.cred_id_b64 !== deletedCred);
          return { deleted: true };
        },
        "openuu.account.exportRecoverySecret": () => ({
          recoverySecret: "openuu-rk1:TESTRECOVERYSECRET123456",
        }),
      },
    },
  });

  await app.waitFor("账户与安全");
  await app.waitFor("iCloud 钥匙串");
  expect(app.shows("text:/A1B2·C3D4/")).toBe(true);

  const allText = app.texts().join("\n");
  for (const forbidden of [
    "PRF",
    "Ed25519",
    "SQLite",
    "WebAuthn",
    "RP ID",
    "AASA",
    "fallback",
    "WebRTC",
    "QuickJS",
    "ICE",
  ]) {
    expect(allText.includes(forbidden)).toBe(false);
  }

  await app.press("删除");
  await app.waitFor("已删除通行密钥");
  expect(deletedCred).toBe("cred-icloud-01");
});

test("desktop workspace renders left grouped sidebar with computers and mobile devices and right detail panel", async () => {
  let renamedPayload: Record<string, unknown> | null = null;
  let attachedHost = "";
  const app = await open("../App.tsx", {
    host: {
      params: {
        formFactor: "desktop",
        initialScreen: "devices",
      },
      handlers: {
        "openuu.account.loadLocalState": () => ({
          signedIn: true,
          state: {
            ownerId: "a1b2c3d4e5f60718a1b2c3d4e5f60718",
            ownerShortId: "A1B2·C3D4",
            ownerPubkeyB64: "AAAA",
            displayName: "本机 MacBook",
            deviceId: "dev_mac_local",
            signalUrl: "wss://openuu.example.com/ws",
            certVersion: 2,
            deviceCertJson: "{\"device_id\":\"dev_mac_local\"}",
            sharingEnabled: true,
            canBeControlled: true,
            hostPubkeyB64: "LOCALPK",
            maxRevocationSeq: 1,
            cachedDevices: [
              {
                deviceId: "dev_mac_remote",
                displayName: "工作室 Mac Studio",
                platform: "mac_os",
                canBeControlled: true,
                canControl: true,
                sharingEnabled: true,
                hostPubkeyB64: "REMOTEPK",
                certVersion: 2,
                deviceCertJson: "{\"device_id\":\"dev_mac_remote\"}",
                online: true,
                lastSeenAt: 1733280200,
                isCurrentDevice: false,
              },
              {
                deviceId: "dev_mac_local",
                displayName: "本机 MacBook",
                platform: "mac_os",
                canBeControlled: true,
                canControl: true,
                sharingEnabled: true,
                hostPubkeyB64: "LOCALPK",
                certVersion: 2,
                deviceCertJson: "{\"device_id\":\"dev_mac_local\"}",
                online: true,
                lastSeenAt: 1733280100,
                isCurrentDevice: true,
              },
              {
                deviceId: "dev_iphone_1",
                displayName: "随身 iPhone",
                platform: "ios",
                canBeControlled: false,
                canControl: true,
                sharingEnabled: false,
                certVersion: 1,
                deviceCertJson: "{\"device_id\":\"dev_iphone_1\"}",
                online: true,
                lastSeenAt: 1733280050,
                isCurrentDevice: false,
              },
            ],
            revokedDeviceIds: [],
          },
        }),
        "openuu.account.connectDirectory": () => ({ ok: true }),
        "openuu.account.disconnectDirectory": () => ({ ok: true }),
        "openuu.account.renameDevice": (data: any) => {
          renamedPayload = data;
          return { deviceId: data.deviceId, displayName: data.newName };
        },
        "openuu.account.verifyHostCert": () => ({ hostPubkeyB64: "REMOTEPK" }),
        "openuu.attachSession": (data: any) => {
          attachedHost = String(data?.hostId ?? "");
          return { ok: true };
        },
        "openuu.disconnectSession": () => ({ ok: true }),
      },
    },
  });

  await app.waitFor("text:/我的电脑/");
  expect(app.shows("text:/手机与平板/")).toBe(true);
  expect(app.shows("本机")).toBe(true);
  expect(app.shows("工作室 Mac Studio")).toBe(true);
  expect(app.shows("随身 iPhone")).toBe(true);

  // Selecting current Mac shows host sharing toggle instead of self-connect button
  await app.press("本机 MacBook");
  await app.waitFor("text:/允许远程连接/");
  expect(app.shows("连接桌面")).toBe(false);

  // Selecting remote Mac shows Connect Desktop button and inline rename
  await app.press("工作室 Mac Studio");
  await app.waitFor("连接桌面");

  await app.type("输入设备备注名", "剪辑主力 Mac");
  await app.press("保存");
  await app.waitFor("已保存设备名称");
  expect(renamedPayload).not.toBe(null);

  await app.press("连接桌面");
  await app.waitFor("快捷键直达");
  expect(attachedHost).toBe("dev_mac_remote");

  await app.press("断开");
  await app.waitFor("text:/我的电脑/");
  expect(app.shows("连接桌面")).toBe(true);
});

test("phone narrow layout renders grouped lists, quick connect on Mac, and sign-out on current phone", async () => {
  let signedOut = false;
  const app = await open("../App.tsx", {
    host: {
      params: {
        platform: "ios",
        widthPt: 393,
        heightPt: 852,
        scale: 3,
        initialScreen: "devices",
      },
      handlers: {
        "openuu.account.loadLocalState": () => ({
          signedIn: true,
          state: {
            ownerId: "a1b2c3d4e5f60718a1b2c3d4e5f60718",
            ownerShortId: "A1B2·C3D4",
            ownerPubkeyB64: "AAAA",
            displayName: "我的 iPhone",
            deviceId: "dev_phone_cur",
            signalUrl: "wss://openuu.example.com/ws",
            certVersion: 1,
            deviceCertJson: "{}",
            sharingEnabled: false,
            canBeControlled: false,
            maxRevocationSeq: 0,
            cachedDevices: [
              {
                deviceId: "dev_mac_home",
                displayName: "家里 Mac",
                platform: "mac_os",
                canBeControlled: true,
                canControl: true,
                sharingEnabled: true,
                hostPubkeyB64: "HOMEPK",
                certVersion: 1,
                deviceCertJson: "{}",
                online: true,
                lastSeenAt: 1733280200,
                isCurrentDevice: false,
              },
              {
                deviceId: "dev_phone_cur",
                displayName: "我的 iPhone",
                platform: "ios",
                canBeControlled: false,
                canControl: true,
                sharingEnabled: false,
                certVersion: 1,
                deviceCertJson: "{}",
                online: true,
                lastSeenAt: 1733280100,
                isCurrentDevice: true,
              },
            ],
            revokedDeviceIds: [],
          },
        }),
        "openuu.account.connectDirectory": () => ({ ok: true }),
        "openuu.account.disconnectDirectory": () => ({ ok: true }),
        "openuu.account.signOut": () => {
          signedOut = true;
          return { ok: true };
        },
      },
    },
  });

  await app.waitFor("text:/我的电脑/");
  expect(app.shows("text:/手机与平板/")).toBe(true);
  expect(app.shows("家里 Mac")).toBe(true);
  expect(app.shows("连接")).toBe(true);

  await app.press("管理");
  await app.waitFor("退出此设备");
  await app.press("退出此设备");
  await app.waitFor("登录或创建账户");
  expect(signedOut).toBe(true);
});

test("offline startup displays cached device list with reconnecting status banner", async () => {
  const app = await open("../App.tsx", {
    host: {
      params: {
        formFactor: "desktop",
        initialScreen: "devices",
      },
      handlers: {
        "openuu.account.loadLocalState": () => ({
          signedIn: true,
          state: {
            ownerId: "a1b2c3d4e5f60718a1b2c3d4e5f60718",
            ownerShortId: "A1B2·C3D4",
            ownerPubkeyB64: "AAAA",
            displayName: "本机 Mac",
            deviceId: "dev_mac_cached",
            signalUrl: "wss://openuu.example.com/ws",
            certVersion: 1,
            deviceCertJson: "{}",
            sharingEnabled: true,
            canBeControlled: true,
            maxRevocationSeq: 0,
            cachedDevices: [
              {
                deviceId: "dev_mac_cached",
                displayName: "缓存的电脑",
                platform: "mac_os",
                canBeControlled: true,
                canControl: true,
                sharingEnabled: true,
                certVersion: 1,
                deviceCertJson: "{}",
                online: false,
                lastSeenAt: 1733280000,
                isCurrentDevice: true,
              },
            ],
            revokedDeviceIds: [],
          },
        }),
        "openuu.account.connectDirectory": () => ({ ok: true }),
      },
    },
  });

  await app.waitFor("缓存的电脑");
  expect(app.shows("text:/未连接服务器/")).toBe(true);
});

test("account mode connection fails closed when target host cert is missing and passes expectedDeviceId when present", async () => {
  let attachCalled = false;
  let verifiedArgs: { deviceCertJson?: string; expectedDeviceId?: string } | null = null;
  const app = await open("../App.tsx", {
    host: {
      params: {
        formFactor: "desktop",
        initialScreen: "devices",
      },
      handlers: {
        "openuu.account.loadLocalState": () => ({
          signedIn: true,
          state: {
            ownerId: "a1b2c3d4e5f60718a1b2c3d4e5f60718",
            ownerShortId: "A1B2·C3D4",
            ownerPubkeyB64: "AAAA",
            displayName: "控制端 Mac",
            deviceId: "dev_ctrl_1",
            signalUrl: "wss://openuu.example.com/ws",
            certVersion: 1,
            deviceCertJson: "{\"valid\":true}",
            sharingEnabled: false,
            canBeControlled: false,
            maxRevocationSeq: 2,
            cachedDevices: [
              {
                deviceId: "dev_evil_nocert",
                displayName: "伪造电脑",
                platform: "mac_os",
                canBeControlled: true,
                canControl: true,
                sharingEnabled: true,
                hostPubkeyB64: "EVIL_SERVER_PUBKEY",
                certVersion: 1,
                deviceCertJson: "",
                online: true,
                lastSeenAt: 1733280200,
                isCurrentDevice: false,
              },
              {
                deviceId: "dev_good_mac",
                displayName: "可信电脑",
                platform: "mac_os",
                canBeControlled: true,
                canControl: true,
                sharingEnabled: true,
                hostPubkeyB64: "GOOD_PUBKEY",
                certVersion: 1,
                deviceCertJson: "{\"device_id\":\"dev_good_mac\"}",
                online: true,
                lastSeenAt: 1733280300,
                isCurrentDevice: false,
              },
            ],
            revokedDeviceIds: [],
          },
        }),
        "openuu.account.connectDirectory": () => ({ ok: true }),
        "openuu.account.verifyHostCert": (p: any) => {
          verifiedArgs = p;
          return { hostPubkeyB64: "VERIFIED_HOST_PK" };
        },
        "openuu.attachSession": () => {
          attachCalled = true;
          return { ok: true };
        },
      },
    },
  });

  // C5: clicking connect on a Mac whose deviceCertJson is blank MUST fail closed without calling attachSession!
  await app.waitFor("伪造电脑");
  await app.press("伪造电脑");
  await app.press("连接桌面");
  await app.waitFor("text:/缺少账户身份证书/");
  expect(attachCalled).toBe(false);

  // Return to devices, select dev_good_mac, connect -> M7 verifies expectedDeviceId is passed
  await app.press("断开");
  await app.waitFor("可信电脑");
  await app.press("可信电脑");
  await app.press("连接桌面");
  await new Promise((r) => setTimeout(r, 40));
  expect(verifiedArgs).not.toBeNull();
  expect(verifiedArgs!.expectedDeviceId).toBe("dev_good_mac");
  expect(attachCalled).toBe(true);
});

test("passkey registration with unsupported PRF still completes registration with supportsPrf=false and shows recovery key", async () => {
  let completedPayload: any = null;
  const app = await open("../App.tsx", {
    host: {
      params: {
        formFactor: "desktop",
        initialScreen: "auth",
      },
      handlers: {
        "openuu.account.loadLocalState": () => ({ signedIn: false, state: null }),
        "openuu.account.probeServer": () => ({
          protocolVersion: 2,
          passkeyEnabled: true,
          rpId: "openuu.example.com",
          prfEvalFirstB64: "AAAA",
          signalUrl: "wss://openuu.example.com/ws",
        }),
        "openuu.passkey.capability": () => ({
          supported: true,
          prfSupported: false,
          domainMatched: true,
        }),
        "openuu.passkey.register": () => ({
          prfState: "unsupported",
          challengeId: "ch-noprf",
          credentialIdB64: "cred-noprf",
          clientDataJsonB64: "cdj",
          attestationObjectB64: "att",
        }),
        "openuu.account.completePasskeyRegister": (payload: any) => {
          completedPayload = payload;
          return {
            recoverySecret: "openuu-rk1:TEST-RECOVERY-NO-PRF",
            credIdB64: "cred-noprf",
            hasVaultWrap: false,
            state: {
              ownerId: "a1b2c3d4e5f60718a1b2c3d4e5f60718",
              ownerShortId: "A1B2·C3D4",
              ownerPubkeyB64: "AAAA",
              displayName: "旧款 Mac",
              deviceId: "dev_noprf",
              signalUrl: "wss://openuu.example.com/ws",
              certVersion: 1,
              deviceCertJson: "{}",
              sharingEnabled: false,
              canBeControlled: false,
              maxRevocationSeq: 0,
              cachedDevices: [],
              revokedDeviceIds: [],
            },
          };
        },
        "openuu.account.connectDirectory": () => ({ ok: true }),
      },
    },
  });

  await app.waitFor("登录或创建账户");
  await app.press("连接服务器");
  await app.waitFor("使用通行密钥创建账户");
  await app.press("使用通行密钥创建账户");
  await app.waitFor("text:/openuu-rk1:TEST-RECOVERY-NO-PRF/");
  expect(completedPayload).not.toBeNull();
  expect(completedPayload.supportsPrf).toBe(false);
  expect(completedPayload.challengeId).toBe("ch-noprf");
});

test("live revocation event updates maxRevocationSeq used on subsequent connection", async () => {
  let lastKnownRevSeq: number | undefined;
  const app = await open("../App.tsx", {
    host: {
      params: {
        formFactor: "desktop",
        initialScreen: "devices",
      },
      handlers: {
        "openuu.account.loadLocalState": () => ({
          signedIn: true,
          state: {
            ownerId: "a1b2c3d4e5f60718a1b2c3d4e5f60718",
            ownerShortId: "A1B2·C3D4",
            ownerPubkeyB64: "AAAA",
            displayName: "控制端 Mac",
            deviceId: "dev_ctrl_m6",
            signalUrl: "wss://openuu.example.com/ws",
            certVersion: 1,
            deviceCertJson: "{}",
            sharingEnabled: false,
            canBeControlled: false,
            maxRevocationSeq: 1,
            cachedDevices: [
              {
                deviceId: "dev_mac_alive",
                displayName: "在线电脑",
                platform: "mac_os",
                canBeControlled: true,
                canControl: true,
                sharingEnabled: true,
                hostPubkeyB64: "PK1",
                certVersion: 1,
                deviceCertJson: "{\"device_id\":\"dev_mac_alive\"}",
                online: true,
                lastSeenAt: 1733280200,
                isCurrentDevice: false,
              },
              {
                deviceId: "dev_mac_revoked",
                displayName: "被移除电脑",
                platform: "mac_os",
                canBeControlled: true,
                canControl: true,
                sharingEnabled: true,
                hostPubkeyB64: "PK2",
                certVersion: 1,
                deviceCertJson: "{\"device_id\":\"dev_mac_revoked\"}",
                online: true,
                lastSeenAt: 1733280100,
                isCurrentDevice: false,
              },
            ],
            revokedDeviceIds: [],
          },
        }),
        "openuu.account.connectDirectory": () => ({ ok: true }),
        "openuu.account.verifyHostCert": () => ({ hostPubkeyB64: "VERIFIED_PK" }),
        "openuu.attachSession": (params: any) => {
          lastKnownRevSeq = params.knownRevocationSeq;
          return { ok: true };
        },
      },
    },
  });

  await app.waitFor("被移除电脑");
  await app.host.send("accountEvent", {
    type: "revocation",
    revokedDeviceIds: ["dev_mac_revoked"],
    maxRevocationSeq: 7,
  });
  await new Promise((r) => setTimeout(r, 30));
  expect(app.shows("被移除电脑")).toBe(false);

  await app.press("连接桌面");
  await new Promise((r) => setTimeout(r, 40));
  expect(lastKnownRevSeq).toBe(7);
});

test("signing out clears previous account recovery secret banner before switching accounts", async () => {
  let accountStage: "a" | "b" = "a";
  const app = await open("../App.tsx", {
    host: {
      params: {
        formFactor: "desktop",
        initialScreen: "auth",
      },
      handlers: {
        "openuu.account.loadLocalState": () => ({ signedIn: false, state: null }),
        "openuu.account.registerWithRecoveryKey": () => ({
          recoverySecret: "openuu-rk1:ACCOUNT_A_SECRET_MUST_NOT_LEAK",
          state: {
            ownerId: "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            ownerShortId: "AAAA·AAAA",
            ownerPubkeyB64: "AAAA",
            displayName: "账号A Mac",
            deviceId: "dev_a_1",
            signalUrl: "wss://openuu.example.com/ws",
            certVersion: 1,
            deviceCertJson: "{}",
            sharingEnabled: false,
            canBeControlled: false,
            maxRevocationSeq: 0,
            cachedDevices: [
              {
                deviceId: "dev_a_1",
                displayName: "账号A Mac",
                platform: "mac_os",
                canBeControlled: true,
                canControl: true,
                sharingEnabled: false,
                certVersion: 1,
                deviceCertJson: "{}",
                online: true,
                lastSeenAt: 1733280000,
                isCurrentDevice: true,
              },
            ],
            revokedDeviceIds: [],
          },
        }),
        "openuu.account.loginWithRecoveryKey": () => {
          accountStage = "b";
          return {
            state: {
              ownerId: "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
              ownerShortId: "BBBB·BBBB",
              ownerPubkeyB64: "BBBB",
              displayName: "账号B Mac",
              deviceId: "dev_b_1",
              signalUrl: "wss://openuu.example.com/ws",
              certVersion: 1,
              deviceCertJson: "{}",
              sharingEnabled: false,
              canBeControlled: false,
              maxRevocationSeq: 0,
              cachedDevices: [
                {
                  deviceId: "dev_b_1",
                  displayName: "账号B Mac",
                  platform: "mac_os",
                  canBeControlled: true,
                  canControl: true,
                  sharingEnabled: false,
                  certVersion: 1,
                  deviceCertJson: "{}",
                  online: true,
                  lastSeenAt: 1733280100,
                  isCurrentDevice: true,
                },
              ],
              revokedDeviceIds: [],
            },
          };
        },
        "openuu.account.signOut": () => ({ ok: true }),
        "openuu.account.connectDirectory": () => ({ ok: true }),
        "openuu.account.disconnectDirectory": () => ({ ok: true }),
        "openuu.account.listPasskeys": () => ({ passkeys: [] }),
      },
    },
  });

  await app.waitFor("登录或创建账户");
  await app.press("使用恢复密钥登录");
  await app.press("生成新恢复密钥并创建账户");
  await app.waitFor("text:/ACCOUNT_A_SECRET_MUST_NOT_LEAK/");

  // Sign out without dismissing the backup banner, then log into Account B
  await app.press("账户与安全");
  await app.waitFor("退出当前设备");
  await app.press("退出当前设备");
  await app.waitFor("登录或创建账户");
  await app.press("使用恢复密钥登录");
  await app.type("text:openuu-rk1:...", "openuu-rk1:ACCOUNT_B_SECRET");
  await app.press("登录已有账户");
  await app.waitFor("账号B Mac");
  expect(accountStage).toBe("b");
  expect(app.shows("text:/ACCOUNT_A_SECRET_MUST_NOT_LEAK/")).toBe(false);
});

test("account security add-passkey auto-probes server on relaunch and stays on security screen", async () => {
  let probedUrl = "";
  let listCount = 0;
  let passkeyItems: Array<Record<string, unknown>> = [];
  const app = await open("../App.tsx", {
    host: {
      params: {
        formFactor: "desktop",
        initialScreen: "account_security",
      },
      handlers: {
        "openuu.account.loadLocalState": () => ({
          signedIn: true,
          state: {
            ownerId: "a1b2c3d4e5f60718a1b2c3d4e5f60718",
            ownerShortId: "A1B2·C3D4",
            ownerPubkeyB64: "AAAA",
            displayName: "办公室 Mac",
            deviceId: "dev_mac_1",
            signalUrl: "wss://openuu.example.com/ws",
            certVersion: 1,
            deviceCertJson: "{}",
            sharingEnabled: true,
            canBeControlled: true,
            maxRevocationSeq: 0,
            cachedDevices: [],
            revokedDeviceIds: [],
          },
        }),
        "openuu.account.probeServer": (p: any) => {
          probedUrl = String(p?.signalUrl ?? "");
          return {
            protocolVersion: 2,
            passkeyEnabled: true,
            rpId: "openuu.example.com",
            prfEvalFirstB64: "AAAA",
            signalUrl: "wss://openuu.example.com/ws",
          };
        },
        "openuu.passkey.capability": () => ({
          supported: true,
          prfSupported: true,
          domainMatched: true,
        }),
        "openuu.passkey.register": () => ({
          prfState: "wrapped_immediate",
          challengeId: "ch-add-pk",
          credentialIdB64: "cred-added-1",
          clientDataJsonB64: "cdj",
          attestationObjectB64: "att",
          prfOutputB64: "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=",
        }),
        "openuu.account.completePasskeyRegister": () => {
          passkeyItems = [
            {
              cred_id_b64: "cred-added-1",
              label: "办公室 Mac 通行密钥",
              supports_prf: true,
              has_vault_wrap: true,
              created_at: 1733280500,
              last_used_at: 1733280500,
            },
          ];
          return {
            recoverySecret: "openuu-rk1:UNUSED",
            credIdB64: "cred-added-1",
            hasVaultWrap: true,
            state: null,
          };
        },
        "openuu.account.listPasskeys": () => {
          listCount += 1;
          return { passkeys: passkeyItems };
        },
      },
    },
  });

  await app.waitFor("账户与安全");
  await app.press("添加新通行密钥");
  await app.waitFor("已添加新通行密钥");
  expect(probedUrl).toBe("wss://openuu.example.com/ws");
  expect(app.shows("账户与安全")).toBe(true);
  expect(app.shows("办公室 Mac 通行密钥")).toBe(true);
  expect(listCount).toBeGreaterThanOrEqual(2);
});

test("cancelling control session before async verifyHostCert resolves prevents zombie attach", async () => {
  let attachCalls = 0;
  let verifyStarted = false;
  let verifyResolved = false;
  let cancelledDuringVerify = false;
  let appRef: Awaited<ReturnType<typeof open>> | null = null;
  const app = await open("../App.tsx", {
    host: {
      params: {
        formFactor: "desktop",
        initialScreen: "devices",
      },
      handlers: {
        "openuu.account.loadLocalState": () => ({
          signedIn: true,
          state: {
            ownerId: "a1b2c3d4e5f60718a1b2c3d4e5f60718",
            ownerShortId: "A1B2·C3D4",
            ownerPubkeyB64: "AAAA",
            displayName: "控制端 Mac",
            deviceId: "dev_ctrl_zombie",
            signalUrl: "wss://openuu.example.com/ws",
            certVersion: 1,
            deviceCertJson: "{}",
            sharingEnabled: false,
            canBeControlled: false,
            maxRevocationSeq: 0,
            cachedDevices: [
              {
                deviceId: "dev_mac_slow_verify",
                displayName: "慢校验电脑",
                platform: "mac_os",
                canBeControlled: true,
                canControl: true,
                sharingEnabled: true,
                hostPubkeyB64: "PK_SLOW",
                certVersion: 1,
                deviceCertJson: "{\"device_id\":\"dev_mac_slow_verify\"}",
                online: true,
                lastSeenAt: 1733280200,
                isCurrentDevice: false,
              },
            ],
            revokedDeviceIds: [],
          },
        }),
        "openuu.account.connectDirectory": () => ({ ok: true }),
        "openuu.account.verifyHostCert": async () => {
          verifyStarted = true;
          // User cancels (presses 断开) while verifyHostCert is still in flight
          await appRef!.waitFor("断开");
          await appRef!.press("断开");
          cancelledDuringVerify = true;
          verifyResolved = true;
          return { hostPubkeyB64: "VERIFIED_AFTER_CANCEL" };
        },
        "openuu.attachSession": () => {
          attachCalls += 1;
          return { ok: true };
        },
        "openuu.disconnectSession": () => ({ ok: true }),
        "openuu.focusIme": () => ({ ok: true }),
      },
    },
  });
  appRef = app;

  await app.waitFor("慢校验电脑");
  await app.press("连接桌面");
  await app.waitFor("连接桌面");
  await new Promise((r) => setTimeout(r, 40));
  expect(verifyStarted).toBe(true);
  expect(cancelledDuringVerify).toBe(true);
  expect(verifyResolved).toBe(true);
  expect(attachCalls).toBe(0);
});

test("auth_required directory state shows retry button and restarts stream on press", async () => {
  let connectCount = 0;
  const app = await open("../App.tsx", {
    host: {
      params: {
        formFactor: "desktop",
        initialScreen: "devices",
      },
      handlers: {
        "openuu.account.loadLocalState": () => ({
          signedIn: true,
          state: {
            ownerId: "a1b2c3d4e5f60718a1b2c3d4e5f60718",
            ownerShortId: "A1B2·C3D4",
            ownerPubkeyB64: "AAAA",
            displayName: "控制端 Mac",
            deviceId: "dev_ctrl_auth",
            signalUrl: "wss://openuu.example.com/ws",
            certVersion: 1,
            deviceCertJson: "{}",
            sharingEnabled: false,
            canBeControlled: false,
            maxRevocationSeq: 0,
            cachedDevices: [],
            revokedDeviceIds: [],
          },
        }),
        "openuu.account.connectDirectory": () => {
          connectCount += 1;
          return { ok: true };
        },
        "openuu.account.disconnectDirectory": () => ({ ok: true }),
      },
    },
  });

  await app.waitFor("账户 A1B2·C3D4");
  const initialConnects = connectCount;
  await app.host.send("accountEvent", {
    type: "connection_state",
    state: "auth_required",
  });
  await app.waitFor("重新验证");
  await app.press("重新验证");
  await new Promise((r) => setTimeout(r, 30));
  expect(connectCount).toBeGreaterThan(initialConnects);
});

