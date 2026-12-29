import { effect, nativeComponent, signal, View, windowSize } from "nsh";
import { AppWindow, Command, EyeOff, Volume2, VolumeX, X } from "lucide";
import { VideoModeMenu } from "../components/session/MoreMenu";
import { BarButton, SessionBar } from "../components/session/SessionBar";
import { SessionOverlay } from "../components/session/SessionOverlay";
import { WindowPicker } from "../components/session/WindowPicker";
import {
  activeHostPlatform,
  activeSession,
  audioEnabled,
  drawerOpen,
  endControlSession,
  pairOpen,
  privacyScreen,
  SESSION_BAR,
  shortcutPassthrough,
  togglePrivacyScreen,
  toggleRemoteAudio,
  windowsLocked,
} from "../state/sessionStore";
import { sessionView } from "../state/sessionView";

const OpenuuVideo = nativeComponent<{ streamId: string; keyboard: boolean }>("openuu.video", {
  props: ["streamId", "keyboard"],
});

/** A session on a Mac. The mouse and keyboard over the picture are the remote ones, handled natively. */
export function DesktopViewer() {
  const ready = () => sessionView() === "ready";
  /** A window for one remote app can be small: the icons alone then leave room for the status. */
  const named = () => windowSize().width >= 640;
  const choosingPicture = signal(false);
  effect(() => {
    const session = activeSession();
    if (!session || !ready() || !shortcutPassthrough()) return;
    session.setShortcutPassthrough(true);
    return () => session.setShortcutPassthrough(false);
  });
  return (
    <View class="flex-1 bg-background">
      <SessionBar height={SESSION_BAR} detailed={named()} leading={<BarButton icon={X} label="断开" named={named()} onPress={endControlSession} />}>
        <BarButton icon={AppWindow} label="窗口" named={named()} on={drawerOpen()} disabled={!ready() || windowsLocked()} onPress={() => drawerOpen.set(true)} />
        <BarButton icon={audioEnabled() ? Volume2 : VolumeX} label={audioEnabled() ? "关掉对方声音" : "播放对方声音"}
          disabled={!ready()} onPress={toggleRemoteAudio} />
        <If when={activeHostPlatform() !== "windows"}>
          <BarButton icon={EyeOff} label="防窥屏" detail="那台 Mac 的屏幕变黑，只有这里看得到画面"
            named={named()} on={privacyScreen()} disabled={!ready() || pairOpen()} onPress={togglePrivacyScreen} />
          <VideoModeMenu disabled={!ready()} onOpen={(open) => choosingPicture.set(open)}
            trigger={(icon, label) => <BarButton icon={icon} label={label} named={named()} disabled={!ready()} />} />
        </If>
        <BarButton icon={Command} label={ready() && shortcutPassthrough() ? "快捷键发给对方" : "快捷键留在本机"} named={named()}
          on={ready() && shortcutPassthrough()} disabled={!ready()} onPress={() => shortcutPassthrough.set(!shortcutPassthrough())} />
      </SessionBar>
      <View style={{ flex: 1 }} class="bg-media">
        {() => <OpenuuVideo streamId={activeSession()?.streamId ?? "stream-local"} keyboard={!drawerOpen() && !choosingPicture()} style={{ flex: 1 }} />}
        <SessionOverlay />
      </View>
      <WindowPicker />
    </View>
  );
}
