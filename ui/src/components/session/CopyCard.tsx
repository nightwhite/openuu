import { Text, View } from "nsh";
import { ClipboardCheck, ClipboardCopy, ClipboardX, LoaderCircle } from "lucide";
import { type CopyCard, copyCard } from "../../state/sessionStore";
import { Icon } from "../Icon";

/** A size in words a person reads at a glance: 512 KB, 12.3 MB. */
function sizeText(bytes: number): string {
  if (bytes >= 1_000_000_000) return `${(bytes / 1_000_000_000).toFixed(1)} GB`;
  if (bytes >= 1_000_000) return `${(bytes / 1_000_000).toFixed(1)} MB`;
  if (bytes >= 1_000) return `${Math.round(bytes / 1_000)} KB`;
  return `${Math.round(bytes)} B`;
}

/** The time left, rounded to what is worth reading. */
function leftText(seconds: number): string {
  if (seconds < 60) return `约 ${Math.max(1, Math.round(seconds))} 秒`;
  return `约 ${Math.round(seconds / 60)} 分钟`;
}

function percentOf(card: CopyCard): number {
  return Math.min(100, Math.floor((card.done * 100) / Math.max(card.total, 1)));
}

/** The card at the edge of the picture. It takes no pointer and no keyboard, and it fades once a copy is over. */
export function CopyCardLayer() {
  return (
    <View class="absolute inset-x-0 bottom-0 items-end p-4" style={{ pointerEvents: "none" }}>
      <If when={copyCard()}>{(card) => <Panel card={card} />}</If>
    </View>
  );
}

function Progress(props: { card: CopyCard }) {
  const percent = () => percentOf(props.card);
  return (
    <View class="flex-row overflow-hidden rounded-full bg-track" style={{ height: 6 }}>
      <View class="bg-primary" style={{ flex: percent() }} />
      <View style={{ flex: 100 - percent() }} />
    </View>
  );
}

function Panel(props: { card: () => CopyCard }) {
  const card = () => props.card();
  const title = () => {
    switch (card().state) {
      case "moving": return `${card().sending ? "发送" : "接收"}剪贴板`;
      case "waiting": return "等待对方允许粘贴";
      case "done": return "可以粘贴了";
      case "failed": return card().reason;
    }
  };
  const detail = () => {
    const current = card();
    switch (current.state) {
      case "moving": return `${sizeText(current.done)} / ${sizeText(current.total)} · ${percentOf(current)}%`;
      case "waiting": return "那台 Mac 在问能不能粘贴，允许后就会继续。";
      case "done": return current.sending ? "在那台 Mac 上粘贴就行。" : "在这台电脑上粘贴就行。";
      case "failed": return "";
    }
  };
  const speed = () => {
    const current = card();
    if (current.state !== "moving") return "";
    if (current.perSecond <= 0) return "算速度中…";
    return `${sizeText(current.perSecond)}/秒 · ${leftText((current.total - current.done) / current.perSecond)}`;
  };
  const tone = () => {
    switch (card().state) {
      case "moving": return { icon: ClipboardCopy, tint: "tint-foreground", text: "text-foreground" };
      case "waiting": return { icon: LoaderCircle, tint: "tint-info-foreground animate-spin motion-reduce:animate-none", text: "text-foreground" };
      case "done": return { icon: ClipboardCheck, tint: "tint-success-foreground", text: "text-foreground" };
      case "failed": return { icon: ClipboardX, tint: "tint-destructive-foreground", text: "text-destructive-foreground" };
    }
  };
  return (
    <View class="rounded-(--radius-container) border border-border bg-popover p-3 shadow-lg transition-opacity duration-300 motion-reduce:transition-none"
      accessibilityLiveRegion="polite" style={{ width: 300, maxWidth: "100%", gap: 8, opacity: card().fading ? 0 : 1 }}>
      <View class="flex-row items-center gap-2">
        <Icon icon={tone().icon} size={18} class={tone().tint} />
        <Text class={tone().text} style={{ flex: 1, minWidth: 0, fontSize: 14, fontWeight: "600" }}>{title()}</Text>
      </View>
      <If when={card().state === "moving"}>
        <Progress card={card()} />
        <Text class="text-foreground" style={{ fontSize: 13, fontVariant: ["tabular-nums"] }}>{detail()}</Text>
        <Text class="text-muted-foreground" style={{ fontSize: 13, fontVariant: ["tabular-nums"] }}>{speed()}</Text>
        <Text class="text-muted-foreground" style={{ fontSize: 13 }}>传完才能粘贴，现在粘贴的还是之前的内容。</Text>
      </If>
      <If when={detail() !== "" && card().state !== "moving"}>
        <Text class="text-muted-foreground" style={{ fontSize: 13 }}>{detail()}</Text>
      </If>
    </View>
  );
}
