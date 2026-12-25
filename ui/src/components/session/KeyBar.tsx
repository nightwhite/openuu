import { Text, View } from "nsh";
import { Button as Pressable } from "nsh/base";
import { ChevronDown, ChevronUp, type IconNode } from "lucide";
import { clickMouseButton, dragLocked, sendShortcutKey, sendWheelDelta, toggleDragLock } from "../../state/sessionStore";
import { sessionView } from "../../state/sessionView";
import { Icon } from "../Icon";

const COMMAND = 0x10_0000;
const keys: Array<{ label: string; name: string; code: number; mods?: number }> = [
  { label: "esc", name: "Esc 键", code: 0x35 },
  { label: "tab", name: "Tab 键", code: 0x30 },
  { label: "⌘C", name: "拷贝", code: 0x08, mods: COMMAND },
  { label: "⌘V", name: "粘贴", code: 0x09, mods: COMMAND },
  { label: "⌘Z", name: "撤销", code: 0x06, mods: COMMAND },
  { label: "⌘W", name: "关闭窗口", code: 0x0d, mods: COMMAND },
  { label: "⏎", name: "回车键", code: 0x24 },
];

function Key(props: { label?: string; icon?: IconNode; name: string; on?: boolean; onPress: () => void }) {
  const disabled = () => sessionView() !== "ready";
  return (
    <Pressable accessibilityLabel={props.name} accessibilityState={{ pressed: props.on }} disabled={disabled()} onPress={() => props.onPress()}
      class={`h-11 min-w-10 flex-1 items-center justify-center rounded-(--radius-control) border px-1.5 active:bg-track ${props.on ? "border-info bg-info-tint" : "border-border bg-secondary"}`}
      style={{ opacity: disabled() ? 0.4 : 1 }}>
      {props.icon ? <Icon icon={props.icon} size={20} />
        : <Text class={props.on ? "text-info-foreground" : "text-foreground"} style={{ fontSize: 14, fontWeight: "600", numberOfLines: 1 }}>{props.label}</Text>}
    </Pressable>
  );
}

/** The mouse and the keys as buttons, for when a gesture is hard to do. Off until asked for in 「更多」. */
export function KeyBar() {
  return (
    <View class="flex-row flex-wrap gap-1.5 border-t border-border bg-background p-1.5">
      <View class="flex-row gap-1.5" style={{ flexGrow: 1, flexBasis: 300 }}>
        <Key label="左键" name="左键" onPress={() => clickMouseButton("left")} />
        <Key label="右键" name="右键" onPress={() => clickMouseButton("right")} />
        <Key label={dragLocked() ? "松开左键" : "按住左键"} name={dragLocked() ? "松开左键" : "按住左键"} on={dragLocked()} onPress={toggleDragLock} />
        <Key icon={ChevronUp} name="向上滚动" onPress={() => sendWheelDelta(0, 60)} />
        <Key icon={ChevronDown} name="向下滚动" onPress={() => sendWheelDelta(0, -60)} />
      </View>
      <View class="flex-row gap-1.5" style={{ flexGrow: 1, flexBasis: 300 }}>
        {keys.map((key) => <Key label={key.label} name={key.name} onPress={() => sendShortcutKey(key.code, key.mods ?? 0)} />)}
      </View>
    </View>
  );
}
