import { cleanup, computed, effect, lifecycle, Scroll, signal, Text, View } from "nsh";
import { Button, Field, FieldLabel, ThemedInput as Input } from "../components/UiPrimitives";
import { openuuBridge, type PairedHost, type PairedHostStatus, serviceOrigin, type ServiceSettings } from "../state/bridge";
import { initialFormFactor, screen, startControlSession } from "../state/sessionStore";

const pollMs = 4_000;
const row = { flexDirection: "row", alignItems: "center", justifyContent: "space-between", gap: 12 } as const;
const inputStyle = { minWidth: 0, minHeight: 44, fontSize: 16 };

// A native diagnostic may contain user input. Only present fixed messages.
function setupError(cause: unknown): string {
  switch (cause instanceof Error ? cause.message : "") {
    case "service_timeout": return "连接超时，请检查网络和服务器端口";
    case "service_unreachable": case "无法连接服务，请检查地址、证书和网络":
      return "无法连接服务器，请检查地址、端口和网络";
    case "service_tls": case "无法创建安全连接":
      return "无法建立安全连接，请核对 HTTPS 地址、证书和系统时间";
    case "服务密钥不正确": case "服务密钥无效": case "服务密钥无效，请重新配置":
      return "服务密钥无效，请从已配置的 Mac 重新复制";
    case "service_incompatible": case "服务未启用授权码配对或版本不兼容":
      return "此地址没有返回可用的 OpenUU 服务，请核对地址和端口";
    case "service_storage": return "服务器验证通过，但未能保存设置，请检查本机存储和文件权限";
    case "service_busy": return "服务器暂时不可用，请稍后重试";
    case "尝试次数过多，请稍后再试": return "尝试次数过多，请稍后再试";
    case "更换服务器或密钥前，请先关闭本机共享": return "更改服务器或密钥前，请先关闭本机共享";
    default: return "连接服务器失败，请检查服务器地址和服务密钥";
  }
}

function serviceError(cause: unknown, fallback: string): string {
  const message = cause instanceof Error ? cause.message : "";
  if (/401|403|服务密钥(不正确|无效)/.test(message)) return "服务密钥无效，请重新设置";
  if (/429|频繁|次数过多/.test(message)) return "尝试次数过多，请稍后再试";
  if (/404|授权码无效|已过期/.test(message)) return "授权码无效或已过期，请在 Mac 上重新生成";
  if (message.includes("已绑定旧账户")) return "本机已绑定旧账户，请先从原账户关闭共享";
  const otherCopy = /OpenUU 需要安装到「应用程序」才能共享这台 Mac|请打开 OpenUU 来共享这台 Mac/.exec(message);
  return otherCopy ? otherCopy[0] : fallback;
}

function canIssueCode(local: ServiceSettings): boolean {
  return local.sharing && local.online && !local.screenLocked
    && local.screenRecording === true && local.accessibility === true;
}

function hasLiveCode(local: ServiceSettings) {
  return /^\d{8}$/.test(local.code ?? "") && Number.isSafeInteger(local.expiresAt)
    && (local.expiresAt ?? 0) * 1000 > Date.now();
}

function LocalCode(props: { settings: ServiceSettings; onExpire: () => void }) {
  const { code, expiresAt, publishing } = props.settings;
  if (publishing) return <Text class="text-muted-foreground">正在确认授权码…</Text>;
  if (!code || !expiresAt || !hasLiveCode(props.settings)) return null;
  const deadline = expiresAt * 1000;
  const seconds = signal(0);
  let timer: ReturnType<typeof setTimeout>;
  function tick() {
    const left = deadline - Date.now();
    if (left <= 0) return props.onExpire();
    seconds.set(Math.ceil(left / 1000));
    timer = setTimeout(tick, Math.min(1000, left));
  }
  tick();
  cleanup(() => clearTimeout(timer));
  return (
    <View style={{ gap: 4 }}>
      <FieldLabel>本机授权码</FieldLabel>
      <Text class="text-foreground" style={{ fontSize: 34, fontWeight: "700", letterSpacing: 2, fontVariant: ["tabular-nums"] }}>
        {`${code.slice(0, 4)} ${code.slice(4)}`}
      </Text>
      <Text class="text-muted-foreground" style={{ fontSize: 13, fontVariant: ["tabular-nums"] }}>
        {() => `在另一台设备的「添加新设备」中输入 · 剩余 ${Math.floor(seconds() / 60)}:${String(seconds() % 60).padStart(2, "0")} · 只能使用一次`}
      </Text>
    </View>
  );
}

export function ServiceScreen(props: { onMore: () => void }) {
  const mac = initialFormFactor === "desktop" && !openuuBridge.isEmbeddedMobile();
  const settings = signal<ServiceSettings | null>(null);
  const editing = signal(false);
  const setup = computed(() => editing() || !settings()?.configured);
  const address = signal("");
  const key = signal("");
  const code = signal("");
  const panel = signal<"home" | "add" | "allow">("home");
  const status = signal<Record<string, PairedHostStatus>>({});
  const pending = signal("loading");
  const loading = computed(() => pending() === "loading");
  const error = signal("");
  const busy = () => Boolean(pending());
  let disposed = false;
  let lastUpdate = 0;
  cleanup(() => {
    disposed = true;
    key.set("");
    code.set("");
  });

  function setPanel(next: "home" | "add" | "allow") {
    code.set("");
    error.set("");
    panel.set(next);
  }

  function apply(next: ServiceSettings) {
    if (disposed) return;
    if (panel() === "allow" && (!canIssueCode(next) || (!next.publishing && !hasLiveCode(next)))) {
      panel.set("home");
    }
    lastUpdate = Date.now();
    settings.set(next);
  }

  // Local permission/code polls return a fresh profile even when no target changed.
  const devices = computed(() => settings()?.hosts ?? [], {
    equals: (a, b) => a.length === b.length && a.every((h, i) =>
      h.hostId === b[i].hostId && h.hostName === b[i].hostName && h.deviceId === b[i].deviceId
      && h.hostPubkeyB64 === b[i].hostPubkeyB64 && h.fingerprint === b[i].fingerprint && h.signalUrl === b[i].signalUrl),
  });
  effect(() => {
    if (setup() || lifecycle() !== "active") return;
    const targets = devices();
    if (!targets.length) return;
    let cancelled = false;
    let timer: ReturnType<typeof setTimeout> | undefined;
    const active = () => !cancelled && !disposed && lifecycle() === "active" && !setup() && targets === devices();
    async function refresh() {
      let next = 0;
      async function worker() {
        while (active() && next < targets.length) {
          const id = targets[next++].hostId;
          const value = await openuuBridge.pairedHostStatus(id);
          if (active()) status.update(previous => previous[id] === value ? previous : { ...previous, [id]: value });
        }
      }
      await Promise.all([worker(), worker()]);
      if (active()) timer = setTimeout(refresh, 15_000);
    }
    status.set({});
    void refresh();
    return () => {
      cancelled = true;
      clearTimeout(timer);
    };
  });

  void openuuBridge.serviceSettings().then(apply).catch(() => {
    error.set("无法读取已保存的服务器，请重新连接");
  }).finally(() => pending.set(""));

  // Schedule from the last completed read. A mutation or navigation invalidates
  // even a read that has already left the UI thread.
  effect(() => {
    const current = settings();
    if (!mac || !current?.sharing || editing() || busy() || lifecycle() !== "active") return;
    let cancelled = false;
    const canRead = () => !cancelled && !disposed && !busy() && current === settings() && lifecycle() === "active";
    const timer = setTimeout(async () => {
      if (!canRead()) return;
      try {
        const next = await openuuBridge.serviceSettings();
        if (canRead()) apply(next);
      } catch {
        if (canRead()) apply({ ...current, online: false, code: undefined, expiresAt: undefined });
      }
    }, Math.max(0, lastUpdate + (current.publishing ? 700 : !current.online ? 1500 : pollMs) - Date.now()));
    return () => {
      cancelled = true;
      clearTimeout(timer);
    };
  });

  function editServer(open: boolean) {
    if (open && mac && settings()?.sharing) {
      error.set("更改服务器或密钥前，请先关闭本机共享");
      return;
    }
    address.set(settings()?.serverUrl ?? "");
    key.set("");
    setPanel("home");
    editing.set(open);
  }

  async function configure() {
    if (busy()) return;
    const serverUrl = serviceOrigin(address());
    const serviceKey = key().trim();
    if (!serverUrl || (serviceKey.length >= 24 && serverUrl.toLowerCase().includes(serviceKey.toLowerCase()))) {
      error.set("请填写 HTTPS 服务器地址，例如 https://服务器IP:9443");
      return;
    }
    if (/^\d{4}\s?\d{4}$/.test(serviceKey)) {
      error.set("请先输入服务密钥，8 位授权码在「添加新设备」中填写");
      return;
    }
    if (!/^[a-zA-Z0-9_-]{24,128}$/.test(serviceKey)) {
      error.set("服务密钥需为 24 至 128 位，只能包含英文字母、数字、下划线和短横线");
      return;
    }
    pending.set("configure");
    error.set("");
    try {
      const saved = openuuBridge.configureService(serverUrl, serviceKey);
      key.set("");
      apply(await saved);
      editing.set(false);
    } catch (cause) {
      error.set(setupError(cause));
    } finally {
      pending.set("");
    }
  }

  function rejectLocalCode() {
    code.set("");
    error.set("这是本机的授权码，请在另一台设备输入");
  }

  async function connect(saved?: PairedHost) {
    if (busy() || disposed || (!saved && panel() !== "add")) return;
    const digits = saved ? "" : code().replace(/\s/g, "");
    if (!saved && !/^\d{8}$/.test(digits)) {
      error.set("请输入 8 位数字的 Mac 授权码");
      return;
    }
    if (!saved && settings()?.code === digits) return rejectLocalCode();
    pending.set(saved ? `reconnect:${saved.hostId}` : "connect");
    error.set("");
    try {
      const target = saved ?? await openuuBridge.pairByCode(digits);
      if (disposed) return;
      const profile = settings();
      const pin = profile?.hosts.find(h => h.hostId === target?.hostId);
      if (!profile?.configured || !target?.hostId?.trim() || !target.deviceId?.trim() || !target.hostPubkeyB64?.trim()
        || target.signalUrl !== `${profile.serverUrl.replace(/^http/, "ws")}/ws`
        || (saved && !pin) || (pin && (pin.hostPubkeyB64 !== target.hostPubkeyB64 || pin.deviceId !== target.deviceId))) {
        error.set("无法确认配对设备的身份，请重新配对");
        return;
      }
      const { hostId, hostName, hostPubkeyB64, fingerprint, signalUrl, deviceId } = target;
      setPanel("home");
      const online = !saved || status()[hostId] === "online";
      startControlSession({ hostId, hostName, hostPubkeyB64, fingerprint, signalUrl, deviceId, online, lastLatencyMs: null }, true);
    } catch (cause) {
      // The native identity check can catch a code issued between status refreshes.
      if (!saved && cause instanceof Error && cause.message.includes("本机的授权码")) return rejectLocalCode();
      error.set(serviceError(cause, saved ? "连接失败，请检查 Mac 是否在线" : "连接失败，请确认 Mac 已在线且授权码未过期"));
    } finally {
      pending.set("");
    }
  }

  async function showKey() {
    if (!mac || busy() || !settings()?.configured) return;
    pending.set("showKey");
    error.set("");
    try {
      if (!await openuuBridge.showServiceKey()) error.set("未显示密钥，请确认本机身份验证已通过");
    } catch {
      error.set("无法打开服务密钥窗口");
    } finally {
      pending.set("");
    }
  }

  function openPrivacy(action: "screen" | "accessibility" | "finder") {
    if (!mac || busy() || !settings()?.sharing) return;
    error.set("");
    try {
      const opened = action === "finder" ? openuuBridge.revealHostApp() : openuuBridge.openPrivacyPane(action === "screen");
      if (opened) return;
    } catch {
      // Keep instructions local even if the native call fails.
    }
    error.set(action === "finder" ? "请在访达中找到这份 OpenUU 应用" : "请打开系统设置中的「隐私与安全性」，手动添加 OpenUU");
  }

  async function share(action: "enable" | "disable" | "renew") {
    const local = settings();
    if (busy() || !mac || !local?.configured) return;
    if (action === "renew" && (!canIssueCode(local) || local.publishing)) return;
    pending.set(action);
    error.set("");
    try {
      if (action !== "disable") {
        const reason = action === "enable" ? "允许其他设备控制这台 Mac" : "生成新的本机授权码";
        const allowed = await openuuBridge.authorizeOwner(reason);
        if (disposed) return;
        if (allowed !== true) {
          error.set("未通过本机身份验证");
          return;
        }
      }
      const next = action === "renew" ? await openuuBridge.newPairingCode()
        : await openuuBridge.setServiceSharing(action === "enable");
      if (disposed) return;
      if (action === "renew") setPanel("allow");
      apply(next);
      if (next.sharing !== (action !== "disable")) error.set("本机共享状态未更新，请重试");
      else if (action === "renew" && panel() !== "allow") error.set("生成授权码失败，请检查本机共享状态");
    } catch (cause) {
      error.set(serviceError(cause, action === "renew" ? "生成授权码失败，请检查本机共享状态" : "无法更改本机共享，请检查系统权限后重试"));
      // The native setting may have changed before registration failed.
      if (!disposed) {
        try {
          apply(await openuuBridge.serviceSettings());
        } catch {
          error.set("无法确认共享状态，请检查本机共享服务");
        }
      }
    } finally {
      pending.set("");
    }
  }

  function deviceRow(item: PairedHost) {
    const state = () => status()[item.hostId];
    const label = () => state() === "online" ? "在线" : state() === "offline" ? "离线"
      : state() === "unknown" ? "状态未知" : "正在检查…";
    return (
      <View role="button" accessible accessibilityLabel={item.hostName} accessibilityHint="连接这台 Mac"
        accessibilityValue={{ text: label() }} disabled={busy()} onPress={() => void connect(item)}
        class="rounded-(--radius-container) border border-border bg-card hover:bg-info-tint focus-visible:border-info active:bg-info-tint"
        style={{ ...row, padding: mac ? 18 : 12, minHeight: 76 }}>
        <View style={{ alignItems: "center", width: 36 }}>
          <View class="bg-info-tint border-info" style={{ width: 34, height: 23, borderWidth: 2, borderRadius: 4 }} />
          <View class="bg-info" style={{ width: 4, height: 4 }} />
          <View class="bg-info" style={{ width: 16, height: 2, borderRadius: 1 }} />
        </View>
        <View style={{ flex: 1, minWidth: 0, gap: 5 }}>
          <Text class="text-foreground" style={{ fontSize: mac ? 19 : 16, fontWeight: "600", numberOfLines: 1 }}>{item.hostName}</Text>
          <View style={{ flexDirection: "row", alignItems: "center", gap: 6 }}>
            <View class={state() === "online" ? "bg-success" : "bg-faint"} style={{ width: 7, height: 7, borderRadius: 4 }} />
            <Text class={state() === "online" ? "text-success-foreground" : "text-muted-foreground"} style={{ fontSize: 13 }}>{label()}</Text>
            <Text class="text-muted-foreground" style={{ flex: 1, minWidth: 0, fontSize: 12, numberOfLines: 1 }}>{item.fingerprint}</Text>
          </View>
        </View>
        <Text class="text-info-foreground" style={{ fontSize: 15, fontWeight: "600" }}>
          {() => pending() === `reconnect:${item.hostId}` ? "连接中…" : "连接"}
        </Text>
      </View>
    );
  }

  function sharingPanel(local: ServiceSettings) {
    const ready = canIssueCode(local);
    const permitted = local.screenRecording === true && local.accessibility === true;
    const label = !local.sharing ? "已关闭" : local.screenLocked ? "本机已锁屏"
      : local.screenRecording == null || local.accessibility == null ? "等待检查"
      : !permitted ? "等待授权" : !local.online ? "正在上线…"
      : local.controlling ? "正在被控制" : "可连接";
    return (
      <View class="bg-muted rounded-(--radius-container)" style={{ gap: 14, padding: 18 }}>
        <View style={{ ...row, flexWrap: "wrap" }}>
          <View style={row}>
            <Text style={{ fontSize: 18, fontWeight: "700" }}>共享这台 Mac</Text>
            <Text class={ready ? "text-success-foreground" : local.sharing ? "text-warning-foreground" : "text-muted-foreground"}
              style={{ fontSize: 13, fontWeight: "600" }}>{label}</Text>
          </View>
          <View style={{ ...row, flexWrap: "wrap", gap: 8 }}>
            {ready ? (
              <Button variant="outline" disabled={busy() || local.publishing} onPress={() => void share("renew")}>
                {() => pending() === "renew" ? "正在生成…" : panel() === "allow" ? "重新生成授权码" : "允许新设备"}
              </Button>
            ) : null}
            <Button variant="outline" disabled={busy()} onPress={() => screen.set("trusted")}>管理已配对设备</Button>
            <Button variant="outline" disabled={busy()} onPress={() => void share(local.sharing ? "disable" : "enable")}>
              {() => pending() === "enable" ? "正在开启…" : pending() === "disable" ? "正在关闭…" : local.sharing ? "关闭共享" : "开启共享"}
            </Button>
          </View>
        </View>
        {!local.sharing ? (
          <Text class="text-muted-foreground" style={{ fontSize: 14 }}>需要从其他设备控制这台 Mac 时，再开启共享。</Text>
        ) : local.screenLocked ? (
          <Text>解锁这台 Mac 后即可恢复共享。</Text>
        ) : !permitted ? (
          <View style={{ gap: 12 }}>
            <Text style={{ fontSize: 14 }}>
              {local.screenRecording == null || local.accessibility == null ? "暂时无法确认系统权限，请检查本机共享服务。"
                : local.screenRecording ? "屏幕录制已开启，还需开启辅助功能才能操作这台 Mac。"
                : local.accessibility ? "辅助功能已开启，还需开启屏幕录制才能看到画面。"
                : "请为 OpenUU 开启屏幕录制和辅助功能。"}
            </Text>
            <Text class="text-muted-foreground" style={{ fontSize: 13 }}>只用这台 Mac 控制其他设备时不需要授权，可以关闭共享。</Text>
            <View style={{ gap: 8 }}>
              {local.screenRecording !== true ? <Button large disabled={busy()} onPress={() => openPrivacy("screen")}>设置屏幕录制</Button> : null}
              {local.accessibility !== true ? <Button large variant={local.screenRecording ? "default" : "outline"} disabled={busy()} onPress={() => openPrivacy("accessibility")}>设置辅助功能</Button> : null}
            </View>
            <Text class="text-muted-foreground" style={{ fontSize: 13 }}>在系统设置里打开 OpenUU 的开关。若系统提示重新打开，请按提示操作。</Text>
            <Button variant="outline" disabled={busy()} onPress={() => openPrivacy("finder")}>在访达中显示</Button>
          </View>
        ) : !ready ? <Text class="text-muted-foreground">正在连接服务器…</Text>
          : <Text class="text-muted-foreground" style={{ fontSize: 14 }}>关掉窗口后，其他设备仍能连接。关闭共享后，后台程序会一起退出。</Text>}
        {() => ready && panel() === "allow" ? (
          <View class="border-t border-border" style={{ ...row, paddingTop: 14, flexWrap: "wrap" }}>
            <LocalCode settings={local} onExpire={() => panel.set("home")} />
            <Button variant="outline" disabled={busy()} onPress={() => setPanel("home")}>收起</Button>
          </View>
        ) : null}
      </View>
    );
  }

  return (
    <Scroll style={{ flex: 1 }} keyboardShouldPersistTaps="handled" keyboardDismissMode="on-drag">
      <View style={{
        width: "100%", maxWidth: mac && !setup() ? 936 : 536, alignSelf: "center", gap: 20,
        paddingLeft: "calc(env(safe-area-inset-left) + 20px)",
        paddingRight: "calc(env(safe-area-inset-right) + 20px)",
        paddingTop: "calc(env(safe-area-inset-top) + 24px)",
        paddingBottom: "calc(env(safe-area-inset-bottom) + 28px)",
      }}>
        <View style={row}>
          <Text class="text-foreground" style={{ fontSize: 26, fontWeight: "700" }}>
            {() => setup() ? "设置服务器" : "已配对设备"}
          </Text>
          <Button variant="outline" disabled={busy()} onPress={props.onMore}>更多</Button>
        </View>
        {() => error() ? <Text class="text-destructive-foreground" style={{ fontSize: 14 }}>{error()}</Text>
          : !setup() && settings()?.hostReloadFailed ? <Text class="text-warning-foreground" style={{ fontSize: 14 }}>服务器已连接。本机共享服务未响应，仍可连接其他 Mac。</Text> : null}
        {() => loading() ? <Text class="text-muted-foreground">正在读取服务器设置…</Text> : setup() ? (
          <View style={{ gap: 16 }}>
            <Text class="text-muted-foreground" style={{ fontSize: 14 }}>两台设备使用相同的服务器地址和密钥。连接后，可添加新设备或直接使用已配对设备。</Text>
            <Field>
              <FieldLabel>服务器地址</FieldLabel>
              <Input accessibilityLabel="服务器地址" placeholder="https://服务器IP:9443" keyboardType="url"
                autoCapitalize="none" autoCorrect={false} style={inputStyle} readonly={busy()}
                value={address()} onChange={(e) => address.set(e.value)} />
            </Field>
            <Field>
              <FieldLabel>服务密钥</FieldLabel>
              <Input accessibilityLabel="服务密钥" placeholder="请输入服务密钥" masked autoComplete="off"
                autoCapitalize="none" autoCorrect={false} style={inputStyle} readonly={busy()}
                value={key()} onChange={(e) => key.set(e.value)} returnKeyType="go" onSubmit={() => void configure()} />
            </Field>
            <Button large disabled={busy()} onPress={() => void configure()}>
              {() => pending() === "configure" ? "正在连接…" : "连接服务器"}
            </Button>
            {() => editing() ? <Button variant="outline" disabled={busy()} onPress={() => editServer(false)}>取消</Button> : null}
          </View>
        ) : (
          <View style={{ gap: 24 }}>
            <View style={{ gap: 14 }}>
              {() => devices().map(deviceRow)}
              {() => panel() === "add" ? (
                <View style={{ gap: 12 }}>
                  <View style={row}>
                    <Text style={{ fontSize: 18, fontWeight: "600" }}>添加新设备</Text>
                    <Button variant="outline" disabled={busy()} onPress={() => setPanel("home")}>取消</Button>
                  </View>
                  <Text class="text-muted-foreground" style={{ fontSize: 14 }}>在要控制的 Mac 上开启共享，点「允许新设备」。</Text>
                  <Field>
                    <FieldLabel>Mac 授权码</FieldLabel>
                    <View style={{ ...row, gap: 8, maxWidth: 440 }}>
                      <Input accessibilityLabel="Mac 授权码" placeholder="对方的 8 位数字" keyboardType="number-pad"
                        autoCorrect={false} autoComplete="off" readonly={busy()} style={{ ...inputStyle, flex: 1, fontSize: 18 }}
                        value={code()} onChange={(e) => code.set(e.value)} returnKeyType="go" onSubmit={() => void connect()} />
                      <Button large disabled={busy()} onPress={() => void connect()}>
                        {() => pending() === "connect" ? "配对中…" : "配对并连接"}
                      </Button>
                    </View>
                  </Field>
                </View>
              ) : (
                <View style={{ gap: 14 }}>
                  {() => !settings()?.hosts.length ? (
                    <Text class="text-muted-foreground" style={{ fontSize: 15 }}>添加要控制的 Mac，配对后点电脑名称即可连接。</Text>
                  ) : null}
                  <Button large={!mac} variant={settings()?.hosts.length ? "outline" : "default"} disabled={busy()} onPress={() => setPanel("add")}>
                    添加新设备
                  </Button>
                </View>
              )}
            </View>
            {() => mac && settings()?.configured ? sharingPanel(settings()!) : null}
            <View class="border-t border-border" style={{ ...row, paddingTop: 14 }}>
              <View style={{ flex: 1, minWidth: 0, gap: 4 }}>
                <FieldLabel>服务器地址</FieldLabel>
                <Text class="text-muted-foreground" style={{ fontSize: 13, numberOfLines: 1 }}>{() => settings()?.serverUrl}</Text>
              </View>
              {mac ? <Button variant="outline" disabled={busy()} onPress={() => void showKey()}>查看服务密钥</Button> : null}
              <Button variant="outline" disabled={busy()} onPress={() => editServer(true)}>更改</Button>
            </View>
          </View>
        )}
      </View>
    </Scroll>
  );
}
