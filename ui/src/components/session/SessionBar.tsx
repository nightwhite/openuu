import { type JSX, Text, View } from "nsh";
import { Button as Pressable } from "nsh/base";
import { ChevronDown, Eye, type IconNode, LoaderCircle, MousePointerClick, Unplug } from "lucide";
import { activeHostName } from "../../state/sessionStore";
import { connectingText, routeText, type SessionView, sessionView } from "../../state/sessionView";
import { Icon } from "../Icon";

const looks: Record<SessionView, { icon: IconNode; text: string; tint: string }> = {
  connecting: { icon: LoaderCircle, text: "text-info-foreground", tint: "tint-info-foreground animate-spin motion-reduce:animate-none" },
  viewing: { icon: Eye, text: "text-warning-foreground", tint: "tint-warning-foreground" },
  ready: { icon: MousePointerClick, text: "text-success-foreground", tint: "tint-success-foreground" },
  ended: { icon: Unplug, text: "text-destructive-foreground", tint: "tint-destructive-foreground" },
};

/** Whether the Mac can be used right now, then how the picture travels. */
function SessionStatus(props: { detailed: boolean }) {
  const words = () => {
    switch (sessionView()) {
      case "connecting": return connectingText();
      case "viewing": return "只能看";
      case "ready": return "可以操作";
      case "ended": return "已断开";
    }
  };
  return (
    <View class="flex-row items-center gap-1.5" accessibilityLiveRegion="polite">
      {() => <Icon icon={looks[sessionView()].icon} size={14} class={looks[sessionView()].tint} />}
      <Text class={looks[sessionView()].text} style={{ fontSize: 13, fontWeight: "600", numberOfLines: 1 }}>{words()}</Text>
      <If when={sessionView() === "ready"}>
        <Text class="text-muted-foreground" style={{ flexShrink: 1, fontSize: 13, numberOfLines: 1, fontVariant: ["tabular-nums"] }}>
          {routeText(props.detailed)}
        </Text>
      </If>
    </View>
  );
}

/** A control of the session toolbar: always an icon with a name, and the name in words where there is room. */
export function BarButton(props: { icon: IconNode; label: string; detail?: string; named?: boolean; on?: boolean; disabled?: boolean; onPress?: () => void }) {
  return (
    <Pressable accessibilityLabel={props.label} accessibilityDescription={props.detail} accessibilityState={{ pressed: props.on }} disabled={props.disabled}
      onPress={() => props.onPress?.()}
      class={`h-11 min-w-11 items-center justify-center rounded-(--radius-control) px-2.5 transition-colors duration-120 motion-reduce:transition-none hover:bg-hover focus-visible:bg-hover active:bg-track ${props.on ? "bg-info-tint" : ""}`}
      style={{ opacity: props.disabled ? 0.4 : 1 }}>
      {/* One view for both: a base button loses its other children when one of them comes or goes. */}
      <View class="flex-row items-center gap-1.5">
        <Icon icon={props.icon} size={20} class={props.on ? "tint-info-foreground" : "tint-foreground"} />
        <If when={props.named}>
          <Text class={props.on ? "text-info-foreground" : "text-foreground"} style={{ fontSize: 14, fontWeight: "600", numberOfLines: 1 }}>
            {props.label}
          </Text>
        </If>
      </View>
    </Pressable>
  );
}

/** The Mac on screen. Where there is another one to go to, pressing the name lists them. */
function MacName(props: { onPress?: () => void }) {
  const Name = () => (
    <Text class="text-foreground" style={{ flexShrink: 1, fontSize: 14, fontWeight: "700", numberOfLines: 1 }}>{activeHostName()}</Text>
  );
  return (
    <If when={props.onPress} else={<Name />}>
      <Pressable accessibilityLabel="换一台 Mac" accessibilityValue={{ text: activeHostName() }} onPress={() => props.onPress?.()}
        hitSlop={{ top: 8, bottom: 20, left: 6, right: 12 }} class="rounded-(--radius-control) active:bg-track"
        style={{ alignSelf: "flex-start", maxWidth: "100%" }}>
        <View class="flex-row items-center gap-1">
          <Name />
          <Icon icon={ChevronDown} size={14} class="tint-muted-foreground" />
        </View>
      </Pressable>
    </If>
  );
}

/** The toolbar of a session. It has a place of its own above the picture. */
export function SessionBar(props: { height: number; detailed?: boolean; leading?: JSX.Element; children?: JSX.Element; onName?: () => void }) {
  return (
    <View class="border-b border-border bg-background" style={{
      paddingTop: "env(safe-area-inset-top)",
      paddingLeft: "calc(env(safe-area-inset-left) + 4px)",
      paddingRight: "calc(env(safe-area-inset-right) + 4px)",
    }}>
      <View class="flex-row items-center gap-1" style={{ minHeight: props.height - 1 }}>
        {props.leading}
        <View style={{ flex: 1, minWidth: 0, paddingHorizontal: 6 }}>
          <MacName onPress={props.onName} />
          <SessionStatus detailed={props.detailed ?? false} />
        </View>
        {props.children}
      </View>
    </View>
  );
}
