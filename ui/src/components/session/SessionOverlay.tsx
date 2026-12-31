import { effect, type JSX, keyboardFrame, safeArea, signal, Text, View } from "nsh";
import { Eye, LoaderCircle, LockKeyhole } from "lucide";
import { prefs, savePrefs } from "../../state/prefs";
import { activeHostName, activeSession, canRetryControl, endControlSession, lockScreen, pointerMode, retryControlSession, sessionNote, sessionStats, unlocking, unlockOffered, unlockSheetOpen } from "../../state/sessionStore";
import { connectingText, ending, openingText, sessionView } from "../../state/sessionView";
import { Icon } from "../Icon";
import { Button } from "../UiPrimitives";

/** Longer than a healthy connection takes, so the wait is worth explaining. */
const SLOW_MS = 10_000;

function Panel(props: { children?: JSX.Element }) {
  return (
    <View class="absolute inset-0 items-center justify-center p-5" style={{ pointerEvents: "box-none" }}>
      <View class="rounded-(--radius-modal) border border-border bg-popover p-5 shadow-lg" style={{ width: "100%", maxWidth: 380, gap: 14 }}>
        {props.children}
      </View>
    </View>
  );
}

function Connecting() {
  const slow = signal(false);
  // Each attempt has a wait of its own, also when another Mac is chosen during one.
  effect(() => {
    activeSession();
    slow.set(false);
    const timer = setTimeout(() => slow.set(true), SLOW_MS);
    return () => clearTimeout(timer);
  });
  const detail = () => {
    if (slow()) return "等得有点久。确认那台 Mac 没有睡眠，也可以取消，过一会儿再试。";
    switch (sessionStats().phase) {
      case "switching_relay": return "两边不能直连，改走中转，可能要多等几秒。";
      case "reconnecting": return "等网络恢复。一直恢复不了会提示重新连接。";
      case "waiting_video": case "connected": return "已经连上，画面马上就到。";
      default: return `正在找「${activeHostName()}」。`;
    }
  };
  return (
    <Panel>
      <View class="flex-row items-center gap-2.5">
        <Icon icon={LoaderCircle} size={22} class="tint-info-foreground animate-spin motion-reduce:animate-none" />
        <Text class="text-foreground" style={{ flex: 1, minWidth: 0, fontSize: 17, fontWeight: "700" }}>{connectingText()}</Text>
      </View>
      <Text class="text-muted-foreground" accessibilityLiveRegion="polite" style={{ fontSize: 15 }}>{detail()}</Text>
      <Button variant="outline" onPress={endControlSession}>取消</Button>
    </Panel>
  );
}

function Ended() {
  const retry = () => ending().retry && canRetryControl();
  return (
    <Panel>
      <Text role="header" class="text-foreground" style={{ fontSize: 17, fontWeight: "700" }}>{ending().title}</Text>
      <Text class="text-muted-foreground" accessibilityLiveRegion="polite" style={{ fontSize: 15 }}>{ending().advice}</Text>
      <If when={retry()}><Button large onPress={retryControlSession}>重新连接</Button></If>
      <Button large variant={retry() ? "outline" : "default"} onPress={endControlSession}>返回首页</Button>
    </Panel>
  );
}

/** Said once, the first time a picture can be touched: fingers have no labels. */
function GestureHint() {
  return (
    <View class="flex-row items-center gap-3 rounded-(--radius-container) border border-border bg-popover py-2 pl-4 pr-2 shadow-lg" style={{ maxWidth: 520 }}>
      <Text class="text-popover-foreground" style={{ flex: 1, minWidth: 0, fontSize: 14 }}>
        {pointerMode() === "direct"
          ? "轻点是点击，单指滑动是滚动，长按后松开是右键。想当触控板用，在「更多」里换。"
          : "单指滑动移动指针，轻点是点击，双指滑动是滚动，长按后松开是右键。"}
      </Text>
      <Button variant="ghost" onPress={() => savePrefs({ hinted: true })}>知道了</Button>
    </View>
  );
}

/** What a session has to say on top of the picture. It only covers the picture when there is nothing to do on it. */
export function SessionOverlay(props: { touch?: boolean }) {
  const line = () => openingText() || sessionNote();
  return (
    <>
      <If when={sessionView() === "connecting"}><Connecting /></If>
      <If when={sessionView() === "ended"}><Ended /></If>
      {/* What is typed while nothing gets through is dropped. */}
      <If when={lockScreen() && sessionStats().phase === "connected"}>
        <View class="absolute inset-x-0 top-0 flex-row items-center justify-center gap-2 bg-popover px-4 py-2.5" accessibilityLiveRegion="polite"
          style={{ pointerEvents: "box-none" }}>
          {/* Only the button is in the way of the picture. */}
          <View class="flex-row items-center gap-2" style={{ flexShrink: 1, pointerEvents: "none" }}>
            <Icon icon={LockKeyhole} size={18} class="tint-warning-foreground" />
            <Text class="text-popover-foreground" style={{ flexShrink: 1, fontSize: 14 }}>
              {unlocking() ? "那台 Mac 已锁屏，正在自动解锁…" : "那台 Mac 已锁屏，输入它的登录密码即可解锁"}
            </Text>
          </View>
          <If when={unlockOffered()}><Button variant="ghost" onPress={() => unlockSheetOpen.set(true)}>自动解锁…</Button></If>
        </View>
      </If>
      <If when={sessionView() === "viewing"}>
        <View class="absolute inset-x-0 top-0 flex-row items-center justify-center gap-2 bg-popover px-4 py-2.5" accessibilityLiveRegion="polite"
          style={{ pointerEvents: "none" }}>
          <Icon icon={Eye} size={18} class="tint-warning-foreground" />
          <Text class="text-popover-foreground" style={{ flexShrink: 1, fontSize: 14 }}>对方锁屏了，现在只能看。在那台 Mac 上解锁后会自动恢复。</Text>
        </View>
      </If>
      <If when={sessionView() === "ready"}>
        {/* Above the keyboard, or the bar an iPad shows instead while a real one is attached. */}
        <View class="absolute inset-x-0 items-center gap-2 p-4"
          style={{ pointerEvents: "box-none", bottom: Math.max(0, keyboardFrame().height - safeArea().bottom) }}>
          <If when={line()}>
            {(text) => (
              <View class="rounded-full bg-inverse px-4 py-2" accessibilityLiveRegion="polite" style={{ pointerEvents: "none" }}>
                <Text class="text-inverse-foreground" style={{ fontSize: 14, fontWeight: "600" }}>{text()}</Text>
              </View>
            )}
          </If>
          <If when={props.touch && !prefs().hinted && !openingText()}><GestureHint /></If>
        </View>
      </If>
    </>
  );
}
