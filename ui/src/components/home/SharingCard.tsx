import { cleanup, computed, effect, lifecycle, signal, Text, untracked, View } from "nsh";
import { Button as Pressable } from "nsh/base";
import { ChevronRight, Circle, CircleCheck } from "lucide";
import { openuuBridge, type ServiceSettings } from "../../state/bridge";
import { canIssueCode, hasLiveCode, type Service } from "../../state/service";
import { serviceError } from "../../state/serviceErrors";
import type { TrustedDevice } from "../../state/sessionStore";
import { Icon } from "../Icon";
import { Badge, Button, Card, Notice, Switch } from "../UiPrimitives";

type Sharing = "off" | "locked" | "permissions" | "offline" | "ready";

/** Turning sharing on is approved once; for this long that also covers the first code, which has to wait for the permissions. */
const APPROVAL_MS = 10 * 60_000;
/** System Settings usually comes up within a second, at worst in about ten. */
const OPENING_MS = 10_000;

const muted = { fontSize: 14 } as const;

function sharingState(now: ServiceSettings): Sharing {
  if (!now.sharing) return "off";
  if (now.screenLocked) return "locked";
  if (now.screenRecording !== true || now.accessibility !== true) return "permissions";
  return now.online ? "ready" : "offline";
}

/** One system permission. Only the next one to give has a button, so there is never a choice to make. */
function Permission(props: { name: string; why: string; granted: boolean; next: boolean; opening: boolean; disabled: boolean; onOpen: () => void }) {
  return (
    <View style={{ flexDirection: "row", alignItems: "center", gap: 12, minHeight: 52 }}>
      <Icon icon={props.granted ? CircleCheck : Circle} size={22} class={props.granted ? "tint-success-foreground" : "tint-muted-foreground"} />
      <View style={{ flex: 1, minWidth: 0, gap: 2 }}>
        <Text class="text-foreground" style={{ fontSize: 15, fontWeight: "600" }}>{props.name}</Text>
        <Text class="text-muted-foreground" style={{ fontSize: 13 }}>{props.granted ? "已开启" : props.why}</Text>
      </View>
      {props.next ? (
        <View>
          <Button disabled={props.disabled || props.opening} accessibilityLabel={props.opening ? "正在打开系统设置" : `去开启${props.name}`} onPress={props.onOpen}>
            {props.opening ? "正在打开…" : "去开启"}
          </Button>
        </View>
      ) : null}
    </View>
  );
}

function CodePanel(props: { code: string; expiresAt: number; onExpire: () => void }) {
  const seconds = signal(0);
  effect(() => {
    const deadline = props.expiresAt * 1000;
    let timer: ReturnType<typeof setTimeout>;
    const tick = () => {
      const left = deadline - Date.now();
      if (left <= 0) return props.onExpire();
      seconds.set(Math.ceil(left / 1000));
      timer = setTimeout(tick, Math.min(1000, left));
    };
    untracked(tick);
    return () => clearTimeout(timer);
  });
  return (
    <View style={{ gap: 4 }}>
      <Text class="text-muted-foreground" style={{ fontSize: 13, fontWeight: "600" }}>授权码</Text>
      <Text class="text-foreground" accessibilityLabel={`授权码 ${props.code.split("").join(" ")}`}
        style={{ fontSize: 38, fontWeight: "700", letterSpacing: 2, fontVariant: ["tabular-nums"] }}>
        {`${props.code.slice(0, 4)} ${props.code.slice(4)}`}
      </Text>
      <Text class="text-muted-foreground" style={{ ...muted, fontVariant: ["tabular-nums"] }}>
        {`在另一台设备上输入，就能控制这台 Mac。${Math.floor(seconds() / 60)}:${String(seconds() % 60).padStart(2, "0")} 后失效，只能用一次。`}
      </Text>
    </View>
  );
}

/** Lets other devices control this Mac. Off, it asks for nothing and checks nothing. */
export function SharingCard(props: { service: Service; onManage: () => void }) {
  const now = () => props.service.settings();
  const busy = () => Boolean(props.service.pending());
  const state = computed(() => sharingState(now()));
  const granted = (which: "screenRecording" | "accessibility") => now()[which] === true;
  const error = signal("");
  // A code is only on screen after someone asked for it here.
  const showing = signal(false);
  const triedPrivacy = signal(false);
  const opening = signal<"screenRecording" | "accessibility" | null>(null);
  effect(() => {
    if (!opening()) return;
    // System Settings is in front now, or it is not coming.
    if (lifecycle() !== "active") return opening.set(null);
    const timer = setTimeout(() => opening.set(null), OPENING_MS);
    return () => clearTimeout(timer);
  });
  let approvedUntil = 0;
  let disposed = false;
  cleanup(() => { disposed = true; });

  effect(() => {
    const local = now();
    if (busy()) return;
    untracked(() => {
      if (!local.sharing || local.screenLocked) approvedUntil = 0;
      if (showing() && (!canIssueCode(local) || (!local.publishing && !hasLiveCode(local)))) showing.set(false);
      if (!approvedUntil || !canIssueCode(local)) return;
      const approved = Date.now() < approvedUntil;
      approvedUntil = 0;
      if (approved) void showFirstCode();
    });
  });

  function turn(on: boolean) {
    void props.service.run(on ? "enable" : "disable", async () => {
      error.set("");
      showing.set(false);
      approvedUntil = 0;
      try {
        if (on && await openuuBridge.authorizeOwner("允许其他设备控制这台 Mac") !== true) {
          error.set("没有通过本机身份验证，共享还没打开");
          return;
        }
        if (disposed) return;
        const next = await openuuBridge.setServiceSharing(on);
        if (disposed) return;
        if (next.sharing !== on) error.set("共享状态没有变，请再试一次");
        else if (on) approvedUntil = Date.now() + APPROVAL_MS;
        props.service.apply(next);
      } catch (cause) {
        error.set(serviceError(cause, "没能更改共享，请再试一次"));
        // The native setting may have changed before registration failed.
        try {
          props.service.apply(await openuuBridge.serviceSettings());
        } catch {
          error.set("无法确认共享状态，请重新打开 OpenUU");
        }
      }
    });
  }

  /** Nobody can control this Mac yet, so the next step is always a code: show it without asking again. */
  async function showFirstCode() {
    try {
      const devices = JSON.parse(await openuuBridge.listTrustedDevices()) as TrustedDevice[];
      if (!disposed && Array.isArray(devices) && devices.every((device) => device.revoked)) showCode(true);
    } catch {
      // Unknown is not "none": leave it to the button.
    }
  }

  function showCode(approved = false) {
    if (!canIssueCode(now()) || now().publishing) return;
    void props.service.run("code", async () => {
      error.set("");
      try {
        if (!approved && await openuuBridge.authorizeOwner("显示这台 Mac 的授权码") !== true) {
          error.set("没有通过本机身份验证");
          return;
        }
        if (disposed) return;
        const next = await openuuBridge.newPairingCode();
        if (disposed) return;
        showing.set(true);
        props.service.apply(next);
        if (!next.publishing && !hasLiveCode(next)) error.set("没能生成授权码，请再试一次");
      } catch (cause) {
        error.set(serviceError(cause, "没能生成授权码，请再试一次"));
      }
    });
  }

  function openPrivacy(screenCapture: boolean) {
    if (busy() || !now().sharing) return;
    error.set("");
    triedPrivacy.set(true);
    try {
      if (openuuBridge.openPrivacyPane(screenCapture)) return opening.set(screenCapture ? "screenRecording" : "accessibility");
    } catch {
      // Say what to do by hand even if the native call fails.
    }
    error.set(`没能打开系统设置。请自己打开「系统设置 › 隐私与安全性 › ${screenCapture ? "屏幕录制" : "辅助功能"}」，添加 OpenUU`);
  }

  function revealApp() {
    error.set("");
    try {
      if (openuuBridge.revealHostApp()) return;
    } catch {
      // Same instruction either way.
    }
    error.set("请在访达的「应用程序」里找到 OpenUU，拖进权限列表");
  }

  const badge = () => {
    if (props.service.pending() === "enable") return "正在打开…";
    if (props.service.pending() === "disable") return "正在关闭…";
    switch (state()) {
      case "locked": return "已锁屏";
      case "permissions": return granted("screenRecording") || granted("accessibility") ? "还差 1 项权限" : "还差 2 项权限";
      case "offline": return "正在上线…";
      case "ready": return now().controlling ? "正在被控制" : "可以被控制";
      default: return "";
    }
  };

  return (
    <Card>
      <View style={{ gap: 14 }}>
        <View style={{ flexDirection: "row", alignItems: "center", gap: 12 }}>
          <View style={{ flex: 1, minWidth: 0, flexDirection: "row", flexWrap: "wrap", alignItems: "center", gap: 8 }}>
            <Text role="header" class="text-foreground" style={{ fontSize: 18, fontWeight: "700" }}>共享这台 Mac</Text>
            <If when={badge()}>{(text) => <Badge variant={state() === "ready" ? "success" : "warning"}>{text()}</Badge>}</If>
          </View>
          <Switch checked={now().sharing} label="共享这台 Mac" disabled={busy()} onChange={turn} />
        </View>

        <If when={state() === "off"}>
          <Text class="text-muted-foreground" style={muted}>
            打开后，你的 iPhone、iPad 和其他 Mac 就能控制这台 Mac。只用它控制别的 Mac，不用打开。
          </Text>
        </If>

        <If when={state() === "permissions"}>
          <View style={{ gap: 6 }}>
            <Permission name="屏幕录制" why="让对方看到画面" granted={granted("screenRecording")}
              next={!granted("screenRecording")} opening={opening() === "screenRecording"} disabled={busy()} onOpen={() => openPrivacy(true)} />
            <Permission name="辅助功能" why="让对方操作鼠标和键盘" granted={granted("accessibility")}
              next={granted("screenRecording") && !granted("accessibility")} opening={opening() === "accessibility"} disabled={busy()} onOpen={() => openPrivacy(false)} />
            <Text class="text-muted-foreground" style={muted}>
              在打开的系统设置里，把 OpenUU 的开关打开，回来后这里会自动更新。列表里没有 OpenUU，就把浮窗里的图标拖进去。系统提示重新打开时，照做就行。
            </Text>
            <If when={triedPrivacy()}>
              <Text class="text-muted-foreground" style={muted}>开关已经开了这里却没变？再点一次「去开启」，OpenUU 会重新登记。</Text>
              <View style={{ marginLeft: -14 }}>
                <Button variant="ghost" disabled={busy()} onPress={revealApp}>在访达中显示 OpenUU</Button>
              </View>
            </If>
          </View>
        </If>

        <If when={state() === "locked"}>
          <Text class="text-muted-foreground" style={muted}>解锁这台 Mac 后会自动恢复。</Text>
        </If>
        <If when={state() === "offline"}>
          <Text class="text-muted-foreground" style={muted}>正在连接服务器，连上后其他设备就能控制这台 Mac。</Text>
        </If>

        <If when={state() === "ready"}>
          <View style={{ gap: 14 }}>
            <Text class="text-muted-foreground" style={muted}>关掉窗口后，其他设备仍能连接。关闭共享后，后台程序会一起退出。</Text>
            <If when={showing()} else={
              <View style={{ gap: 14 }}>
                <Text class="text-muted-foreground" style={muted}>配对过的设备点这台 Mac 的名字就能连，不用再输授权码。</Text>
                <Button variant="outline" disabled={busy() || now().publishing} onPress={() => showCode()}>
                  {props.service.pending() === "code" ? "正在准备授权码…" : "显示授权码"}
                </Button>
              </View>
            }>
              <If when={!now().publishing && now().code} else={<Text class="text-muted-foreground" style={muted}>正在准备授权码…</Text>}>
                <CodePanel code={now().code ?? ""} expiresAt={now().expiresAt ?? 0} onExpire={() => showing.set(false)} />
                <Button variant="outline" disabled={busy()} onPress={() => showing.set(false)}>收起授权码</Button>
              </If>
            </If>
          </View>
        </If>

        <If when={error()}>{(text) => <Notice>{text()}</Notice>}</If>

        {/* Trusted devices can be listed and removed also while sharing is off: they are read from this Mac's own records. */}
        <Pressable disabled={busy()} onPress={props.onManage}
          class="flex-row items-center gap-3 rounded-b-(--radius-container) border-t border-border px-4 hover:bg-hover focus-visible:bg-hover active:bg-track"
          style={{ minHeight: 48, marginHorizontal: -16, marginBottom: -16 }}>
          {/* One view: a base button loses its other children when one of them comes or goes. */}
          <View class="flex-row items-center gap-3" style={{ flex: 1, minWidth: 0 }}>
            <Text class="text-foreground" style={{ flex: 1, minWidth: 0, fontSize: 15 }}>允许控制这台 Mac 的设备</Text>
            <Icon icon={ChevronRight} size={18} class="tint-muted-foreground" />
          </View>
        </Pressable>
      </View>
    </Card>
  );
}
