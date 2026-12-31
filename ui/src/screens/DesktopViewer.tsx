import { effect, nativeComponent, signal, View, windowSize } from "nsh";
import { AppWindow, ClipboardCheck, ClipboardX, Command, EyeOff, Terminal, Volume2, VolumeX, X } from "lucide";
import { CLIPBOARD_DETAIL, VideoModeMenu } from "../components/session/MoreMenu";
import { BarButton, SessionBar } from "../components/session/SessionBar";
import { CopyCardLayer } from "../components/session/CopyCard";
import { SessionOverlay } from "../components/session/SessionOverlay";
import { SshSheet } from "../components/session/SshSheet";
import { UnlockSheet } from "../components/session/UnlockSheet";
import { WindowPicker } from "../components/session/WindowPicker";
import {
  activeHostPlatform,
  activeSession,
  audioEnabled,
  clipboardOffered,
  clipboardSync,
  drawerOpen,
  endControlSession,
  pairOpen,
  privacyScreen,
  SESSION_BAR,
  shortcutPassthrough,
  toggleClipboardSync,
  togglePrivacyScreen,
  toggleRemoteAudio,
  unlockSheetOpen,
  windowsLocked,
} from "../state/sessionStore";
import { sessionView } from "../state/sessionView";

const OpenuuVideo = nativeComponent<{ streamId: string; keyboard: boolean }>("openuu.video", {
  props: ["streamId", "keyboard"],
});

/** A session on a Mac. The mouse and keyboard over the picture are the remote ones, handled natively. */
export function DesktopViewer() {
  const ready = () => sessionView() === "ready";
  /** Words beside every icon only where the status keeps room beside them. */
  const named = () => windowSize().width >= 960;
  /** A window for one remote app can be smaller than the buttons: some then move into one menu. */
  const folded = () => windowSize().width < 440 && activeHostPlatform() !== "windows";
  const choosingPicture = signal(false);
  const sshOpen = signal(false);
  effect(() => {
    const session = activeSession();
    if (!session || !ready() || !shortcutPassthrough()) return;
    session.setShortcutPassthrough(true);
    return () => session.setShortcutPassthrough(false);
  });
  return (
    <View class="flex-1 bg-background">
      <SessionBar height={SESSION_BAR} detailed leading={<BarButton icon={X} label="断开" named={named()} onPress={endControlSession} />}>
        <BarButton icon={AppWindow} label="窗口" named={named()} on={drawerOpen()} disabled={!ready() || windowsLocked()} onPress={() => drawerOpen.set(true)} />
        <BarButton icon={Terminal} label="SSH" detail="用终端登录这台 Mac" named={named()} on={sshOpen()} onPress={() => sshOpen.set(!sshOpen())} />
        <If when={!folded()}>
          <BarButton icon={audioEnabled() ? Volume2 : VolumeX} label={audioEnabled() ? "关掉对方声音" : "播放对方声音"}
            disabled={!ready()} onPress={toggleRemoteAudio} />
        </If>
        <If when={clipboardOffered() && !folded()}>
          <BarButton icon={clipboardSync() ? ClipboardCheck : ClipboardX} label="同步剪贴板" detail={CLIPBOARD_DETAIL}
            named={named()} on={clipboardSync()} onPress={toggleClipboardSync} />
        </If>
        <If when={activeHostPlatform() !== "windows"}>
          <If when={!folded()}>
            <BarButton icon={EyeOff} label="防窥屏" detail="那台 Mac 的屏幕变黑，只有这里看得到画面"
              named={named()} on={privacyScreen()} disabled={!ready() || pairOpen()} onPress={togglePrivacyScreen} />
          </If>
          <VideoModeMenu disabled={!ready()} folded={folded()} onOpen={(open) => choosingPicture.set(open)}
            trigger={(icon, label) => <BarButton icon={icon} label={label} named={named()} disabled={!ready()} />} />
        </If>
        <BarButton icon={Command} label={ready() && shortcutPassthrough() ? "快捷键发给对方" : "快捷键留在本机"} named={named()}
          on={ready() && shortcutPassthrough()} disabled={!ready()} onPress={() => shortcutPassthrough.set(!shortcutPassthrough())} />
      </SessionBar>
      <View style={{ flex: 1 }} class="bg-media">
        {() => <OpenuuVideo streamId={activeSession()?.streamId ?? "stream-local"} keyboard={!drawerOpen() && !choosingPicture() && !sshOpen() && !unlockSheetOpen()} style={{ flex: 1 }} />}
        <SessionOverlay />
        <CopyCardLayer />
      </View>
      <WindowPicker />
      <SshSheet open={sshOpen()} onOpenChange={(open) => sshOpen.set(open)} />
      <UnlockSheet />
    </View>
  );
}
