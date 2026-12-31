import { type JSX, Text, View } from "nsh";
import { Menu, MenuItem, MenuSeparator } from "nsh/base";
import { Check, ClipboardCopy, Ellipsis, Gauge, type IconNode, LockKeyholeOpen } from "lucide";
import { type PointerMode, prefs, savePrefs, type VideoMode } from "../../state/prefs";
import { activeHostPlatform, audioEnabled, chooseVideoMode, clipboardOffered, clipboardSync, formFactor, hardwareKeyboard, pairOpen, pointerMode, privacyScreen, sendDeviceClipboard, setImeOpen, toggleClipboardSync, togglePrivacyScreen, toggleRemoteAudio, unlockOffered, unlockSheetOpen, videoMode, windowsLocked } from "../../state/sessionStore";
import { Icon } from "../Icon";

const row = "flex-row items-center gap-3 rounded-(--radius-control) px-3 py-2.5 min-h-11 hover:bg-hover focus:bg-hover active:bg-track disabled:opacity-40";

function Words(props: { title: string; detail?: string }) {
  return (
    <View style={{ flex: 1, minWidth: 0, gap: 2 }}>
      <Text class="text-popover-foreground" style={{ fontSize: 15, fontWeight: "600" }}>{props.title}</Text>
      <If when={props.detail}>
        <Text class="text-muted-foreground" style={{ fontSize: 13 }}>{props.detail}</Text>
      </If>
    </View>
  );
}

/** One thing that is on or off, or one of a choice. The check says which, so it is not told by color. */
function Option(props: { title: string; detail?: string; checked: boolean; choice?: boolean; disabled?: boolean; onSelect: () => void }) {
  return (
    <MenuItem class={row} role={props.choice ? "menuitemradio" : undefined} checked={props.checked} disabled={props.disabled}
      accessibilityLabel={props.title} accessibilityDescription={props.detail} onSelect={props.onSelect}
      indicatorClass="size-5 opacity-0 checked:opacity-100" indicator={<Icon icon={Check} size={20} class="tint-info-foreground" />}>
      <Words title={props.title} detail={props.detail} />
    </MenuItem>
  );
}

function Action(props: { icon: IconNode; title: string; disabled?: boolean; onSelect: () => void }) {
  return (
    <MenuItem class={row} disabled={props.disabled} accessibilityLabel={props.title} onSelect={props.onSelect}>
      <Icon icon={props.icon} size={20} class="tint-muted-foreground" />
      <Words title={props.title} />
    </MenuItem>
  );
}

const modes: Array<{ mode: PointerMode; title: string; detail: string }> = [
  { mode: "direct", title: "直接点", detail: "点哪里就是哪里，单指滑动是滚动" },
  { mode: "trackpad", title: "当触控板用", detail: "单指滑动移动指针，轻点是点击" },
];

const videoModes: Array<{ mode: VideoMode; title: string; detail: string }> = [
  { mode: "auto", title: "自动", detail: "能传无损就传无损，不能时随网速缩放" },
  { mode: "sharp", title: "高清", detail: "画面不缩小，网速慢时帧数会变少" },
  { mode: "standard", title: "标准", detail: "画面缩到四分之三，最多占 3 Mbps" },
  { mode: "smooth", title: "流畅", detail: "画面缩小一半，放视频和动画更流畅" },
];

/** What gives way when the network is slow. */
function VideoModes(props: { disabled: boolean }) {
  return (
    <>
      <Text class="text-muted-foreground" style={{ fontSize: 13, fontWeight: "600", paddingHorizontal: 12, paddingVertical: 6 }}>画面</Text>
      {videoModes.map(({ mode, title, detail }) => (
        <Option title={title} detail={detail} choice checked={videoMode() === mode} disabled={props.disabled} onSelect={() => chooseVideoMode(mode)} />
      ))}
    </>
  );
}

export const CLIPBOARD_DETAIL = "一台电脑上复制的文字、图片和文件，到另一台上直接粘贴";

/** The picture choice, for a toolbar with room for a button of its own, and how the Mac is unlocked,
 * for which it has none. A window too narrow for every button keeps those switches in here too. */
export function VideoModeMenu(props: { disabled: boolean; folded?: boolean; trigger: (icon: IconNode, label: string) => JSX.Element; onOpen: (open: boolean) => void }) {
  return (
    <Menu align="end" offset={6} trigger={props.trigger(props.folded ? Ellipsis : Gauge, props.folded ? "画面和声音" : "画面")}
      onOpenChange={({ open }) => props.onOpen(open)}
      popupClass="rounded-(--radius-container) border border-border bg-popover p-1.5 shadow-lg" popupStyle={{ width: 320 }}>
      <If when={props.folded}>
        <Option title="防窥屏" checked={privacyScreen()} disabled={props.disabled || pairOpen()} onSelect={togglePrivacyScreen} />
        <Option title="播放对方的声音" checked={audioEnabled()} disabled={props.disabled} onSelect={toggleRemoteAudio} />
        <If when={clipboardOffered()}>
          <Option title="同步剪贴板" detail={CLIPBOARD_DETAIL} checked={clipboardSync()} onSelect={toggleClipboardSync} />
        </If>
        <MenuSeparator class="my-1.5 h-px bg-border" />
      </If>
      <VideoModes disabled={props.disabled} />
      <If when={unlockOffered()}>
        <MenuSeparator class="my-1.5 h-px bg-border" />
        <Action icon={LockKeyholeOpen} title="自动解锁…" onSelect={() => unlockSheetOpen.set(true)} />
      </If>
    </Menu>
  );
}

/** Everything about a session that is set now and then, so the toolbar can stay short. */
export function MoreMenu(props: { disabled: boolean; trigger: (icon: IconNode, label: string) => JSX.Element }) {
  const line = "my-1.5 h-px bg-border";
  return (
    <Menu align="end" offset={6} trigger={props.trigger(Ellipsis, "更多")}
      // A keyboard on screen would leave too little room for all of it.
      onOpenChange={({ open }) => { if (open && !hardwareKeyboard()) setImeOpen(false); }}
      popupClass={formFactor() === "phone" ? "rounded-t-(--radius-modal) bg-popover p-3" : "rounded-(--radius-container) border border-border bg-popover p-1.5 shadow-lg"}
      popupStyle={formFactor() === "phone" ? { paddingBottom: "calc(env(safe-area-inset-bottom) + 12px)" } : { width: 320 }}
      backdropClass="bg-scrim">
      <Text class="text-muted-foreground" style={{ fontSize: 13, fontWeight: "600", paddingHorizontal: 12, paddingVertical: 6 }}>手指怎么用</Text>
      {modes.map(({ mode, title, detail }) => (
        <Option title={title} detail={detail} choice checked={pointerMode() === mode} onSelect={() => savePrefs({ pointer: mode })} />
      ))}
      <Text class="text-muted-foreground" style={{ fontSize: 13, paddingHorizontal: 12, paddingVertical: 6 }}>
        两种都一样：双指滑动是滚动，双指轻点或长按后松开是右键，长按后移动是拖动。
      </Text>
      <MenuSeparator class={line} />
      <Option title="显示鼠标按钮和快捷键" checked={prefs().keyBar === true} onSelect={() => savePrefs({ keyBar: !prefs().keyBar })} />
      <Option title="播放对方的声音" checked={audioEnabled()} disabled={props.disabled} onSelect={toggleRemoteAudio} />
      <If when={activeHostPlatform() !== "windows"}>
        <Option title="防窥屏" detail="那台 Mac 的屏幕变黑，只有这里看得到画面" checked={privacyScreen()}
          disabled={props.disabled || pairOpen()} onSelect={togglePrivacyScreen} />
      </If>
      <MenuSeparator class={line} />
      <If when={activeHostPlatform() !== "windows"}>
        <VideoModes disabled={props.disabled} />
        <MenuSeparator class={line} />
      </If>
      <Action icon={ClipboardCopy} title="把剪贴板发给对方" disabled={props.disabled || windowsLocked()} onSelect={() => void sendDeviceClipboard()} />
    </Menu>
  );
}
