import { effect, signal, Text, untracked, View } from "nsh";
import { Circle, CircleCheck, ChevronRight } from "lucide";
import { Button as Pressable } from "nsh/base";
import type { ServiceSettings } from "../../state/bridge";
import { Icon } from "../Icon";
import { Button } from "../UiPrimitives";
import { showSharingCode, openSharingPrivacy, revealSharingApp, type Sharing, type SharingContext } from "./sharingActions";

const muted = { fontSize: 14 } as const;

/** One system permission. Only the next one to give has a button, so there is never a choice to make. */
export function Permission(props: { name: string; why: string; granted: boolean; next: boolean; opening: boolean; disabled: boolean; onOpen: () => void }) {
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

function PermissionsBody(props: { ctx: SharingContext }) {
  const now = (): ServiceSettings => props.ctx.service.settings();
  return (
    <View style={{ gap: 6 }}>
      <Permission name="屏幕录制" why="让对方看到画面" granted={now().screenRecording === true}
        next={now().screenRecording !== true} opening={props.ctx.opening() === "screenRecording"} disabled={Boolean(props.ctx.service.pending())}
        onOpen={() => openSharingPrivacy(props.ctx, true)} />
      <Permission name="辅助功能" why="让对方操作鼠标和键盘" granted={now().accessibility === true}
        next={now().screenRecording === true && now().accessibility !== true} opening={props.ctx.opening() === "accessibility"} disabled={Boolean(props.ctx.service.pending())}
        onOpen={() => openSharingPrivacy(props.ctx, false)} />
      <Text class="text-muted-foreground" style={muted}>
        在打开的系统设置里，把 OpenUU 的开关打开，回来后这里会自动更新。列表里没有 OpenUU，就把浮窗里的图标拖进去。系统提示重新打开时，照做就行。
      </Text>
      <Text class="text-muted-foreground" style={muted}>
        系统问能否查找本地网络上的设备时，点「允许」，同一网络里的设备才能直接连接。点过不允许，就到「系统设置 › 隐私与安全性 › 本地网络」打开 OpenUU。
      </Text>
      <If when={props.ctx.triedPrivacy()}>
        <Text class="text-muted-foreground" style={muted}>开关已经开了这里却没变？再点一次「去开启」，OpenUU 会重新登记。</Text>
        <View style={{ marginLeft: -14 }}>
          <Button variant="ghost" disabled={Boolean(props.ctx.service.pending())} onPress={() => revealSharingApp(props.ctx)}>在访达中显示 OpenUU</Button>
        </View>
      </If>
    </View>
  );
}

function ReadyBody(props: { ctx: SharingContext }) {
  return (
    <View style={{ gap: 14 }}>
      <Text class="text-muted-foreground" style={muted}>关掉窗口后，其他设备仍能连接。关闭共享后，后台程序会一起退出。</Text>
      <If when={props.ctx.showing()} else={
        <View style={{ gap: 14 }}>
          <Text class="text-muted-foreground" style={muted}>配对过的设备点这台 Mac 的名字就能连，不用再输授权码。</Text>
          <Button variant="outline" disabled={Boolean(props.ctx.service.pending()) || props.ctx.service.settings().publishing}
            onPress={() => showSharingCode(props.ctx)}>
            {props.ctx.service.pending() === "code" && !props.ctx.verifying() ? "正在准备授权码…" : "显示授权码"}
          </Button>
        </View>
      }>
        <If when={!props.ctx.service.settings().publishing && props.ctx.service.settings().code}
          else={<Text class="text-muted-foreground" style={muted}>正在准备授权码…</Text>}>
          <CodePanel code={props.ctx.service.settings().code ?? ""} expiresAt={props.ctx.service.settings().expiresAt ?? 0}
            onExpire={() => props.ctx.showing.set(false)} />
          <Button variant="outline" disabled={Boolean(props.ctx.service.pending())} onPress={() => props.ctx.showing.set(false)}>收起授权码</Button>
        </If>
      </If>
      <LocalNetworkHint />
    </View>
  );
}

/** macOS gives no way to read this permission, so where to allow it is said whether or not it was refused. */
function LocalNetworkHint() {
  return (
    <Text class="text-muted-foreground" style={muted}>
      同一网络里连不上？到「系统设置 › 隐私与安全性 › 本地网络」打开 OpenUU。
    </Text>
  );
}

export function SharingStateSections(props: { ctx: SharingContext; state: () => Sharing }) {
  return (
    <View style={{ gap: 14 }}>
      <If when={props.state() === "off"}>
        <Text class="text-muted-foreground" style={muted}>
          打开后，你的 iPhone、iPad 和其他 Mac 就能控制这台 Mac。只用它控制别的 Mac，不用打开。
        </Text>
      </If>
      <If when={props.state() === "permissions"}><PermissionsBody ctx={props.ctx} /></If>
      <If when={props.state() === "locked"}>
        <Text class="text-muted-foreground" style={muted}>解锁这台 Mac 后会自动恢复。</Text>
      </If>
      <If when={props.state() === "offline"}>
        <Text class="text-muted-foreground" style={muted}>正在连接服务器，连上后其他设备就能控制这台 Mac。</Text>
        <LocalNetworkHint />
      </If>
      <If when={props.state() === "ready"}><ReadyBody ctx={props.ctx} /></If>
    </View>
  );
}

export function SharingManageFooter(props: { busy: boolean; onManage: () => void }) {
  return (
    <Pressable disabled={props.busy} onPress={props.onManage}
      class="flex-row items-center gap-3 rounded-b-(--radius-container) border-t border-border px-4 hover:bg-hover focus-visible:bg-hover active:bg-track"
      style={{ minHeight: 48, marginHorizontal: -16, marginBottom: -16 }}>
      <View class="flex-row items-center gap-3" style={{ flex: 1, minWidth: 0 }}>
        <Text class="text-foreground" style={{ flex: 1, minWidth: 0, fontSize: 15 }}>允许控制这台 Mac 的设备</Text>
        <Icon icon={ChevronRight} size={18} class="tint-muted-foreground" />
      </View>
    </Pressable>
  );
}
