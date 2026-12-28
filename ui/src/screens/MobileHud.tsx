import { computed, effect, host, lifecycle, nativeComponent, signal, Text, untracked, View } from "nsh";
import { AppWindow, type IconNode, Keyboard, X } from "lucide";
import { KeyBar } from "../components/session/KeyBar";
import { MacSwitcher } from "../components/session/MacSwitcher";
import { MoreMenu } from "../components/session/MoreMenu";
import { BarButton, SessionBar } from "../components/session/SessionBar";
import { SessionOverlay } from "../components/session/SessionOverlay";
import { TouchStage } from "../components/session/TouchStage";
import { WindowPicker } from "../components/session/WindowPicker";
import { Button, ThemedInput } from "../components/UiPrimitives";
import { switchableMacs } from "../state/homeActions";
import { prefs } from "../state/prefs";
import {
  activeSession,
  commitImeText,
  drawerOpen,
  endControlSession,
  formFactor,
  hardwareKeyboard,
  imeOpen,
  macListOpen,
  pairOpen,
  SESSION_BAR,
  setImeOpen,
  usesNativeKeyboard,
  windowsLocked,
} from "../state/sessionStore";
import { sessionView } from "../state/sessionView";

const OpenuuVideo = nativeComponent<{ streamId: string }>("openuu.video", {
  props: ["streamId"],
});

/** Text for a device whose keyboard cannot type into the other side directly. */
function TextEntry() {
  const text = signal("");
  const error = signal("");
  const waiting = () => sessionView() !== "ready";
  function send() {
    // While nothing gets through, the words stay where they are.
    if (waiting()) return;
    const failure = commitImeText(text());
    error.set(failure ?? "");
    if (!failure) text.set("");
  }
  return (
    <View class="gap-1.5 border-t border-border bg-background p-2">
      <View class="flex-row items-center gap-2">
        <View style={{ flex: 1, minWidth: 0 }}>
          <ThemedInput accessibilityLabel="要输入的文字" placeholder="在这里打字，再发给对方" value={text()}
            onChange={(e) => text.set(e.value)} returnKeyType="send" onSubmit={send} />
        </View>
        <View><Button disabled={waiting()} onPress={send}>发送</Button></View>
      </View>
      <If when={error()}>{(words) => <Text class="text-destructive-foreground" style={{ fontSize: 13 }}>{words()}</Text>}</If>
    </View>
  );
}

/** A session on a phone or tablet: a toolbar, the picture, and nothing on top of it. */
export function MobileHud() {
  const named = () => formFactor() === "tablet";
  const off = () => sessionView() !== "ready";
  // A phone or tablet that locks itself takes the session with it.
  const up = computed(() => sessionView() !== "ended");
  effect(() => {
    if (!up()) return;
    host.post("openuu.keepAwake", { on: true });
    return () => host.post("openuu.keepAwake", { on: false });
  });
  effect(() => {
    if (!usesNativeKeyboard()) return;
    // A list over the session needs the room, and what is typed there is not for the Mac.
    if (drawerOpen() || macListOpen()) untracked(() => setImeOpen(false));
    // A real keyboard is there to be typed on: no button to find first, also after coming back to the app.
    else if (hardwareKeyboard() && !off() && !pairOpen() && lifecycle() === "active") untracked(() => setImeOpen(true));
  });
  return (
    <View class="flex-1 bg-background">
      <SessionBar height={SESSION_BAR} detailed={named()} onName={switchableMacs().length ? () => macListOpen.set(true) : undefined}
        leading={<BarButton icon={X} label="断开" named={named()} onPress={endControlSession} />}>
        <BarButton icon={AppWindow} label="窗口" named={named()} on={drawerOpen()} disabled={off() || windowsLocked()} onPress={() => drawerOpen.set(true)} />
        <BarButton icon={Keyboard} label="键盘" named={named()} on={imeOpen()} disabled={off()} onPress={() => setImeOpen(!imeOpen())} />
        <MoreMenu disabled={off()} trigger={(icon: IconNode, label: string) => <BarButton icon={icon} label={label} named={named()} />} />
      </SessionBar>
      <View style={{ flex: 1, marginLeft: "env(safe-area-inset-left)", marginRight: "env(safe-area-inset-right)" }}>
        <TouchStage>
          {() => <OpenuuVideo streamId={activeSession()?.streamId ?? "stream-local"} style={{ flex: 1 }} />}
        </TouchStage>
        <SessionOverlay touch />
      </View>
      <If when={imeOpen() && !usesNativeKeyboard()}><TextEntry /></If>
      <If when={prefs().keyBar}><KeyBar /></If>
      <View style={{ paddingBottom: "env(safe-area-inset-bottom)" }} />
      <WindowPicker />
      <MacSwitcher />
    </View>
  );
}
