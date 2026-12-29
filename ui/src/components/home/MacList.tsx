import { computed, signal, Text, untracked, View } from "nsh";
import { Button as Pressable } from "nsh/base";
import { Monitor } from "lucide";
import type { PairedHost, PairedHostStatus } from "../../state/bridge";
import { prefs } from "../../state/prefs";
import { Icon } from "../Icon";
import { ThemedInput } from "../UiPrimitives";

/** Past this many a list takes longer to scan than a name takes to type. */
const SEARCH_FROM = 8;

const words: Record<PairedHostStatus, string> = { online: "在线", offline: "离线", unknown: "状态未知" };

/** The Macs this device can control. One press on a name connects. */
export function MacList(props: {
  macs: PairedHost[];
  status: Record<string, PairedHostStatus>;
  busy: boolean;
  /** The Mac being opened. */
  opening: string;
  /** The Mac of the session this list is shown over. */
  current?: string;
  onOpen: (mac: PairedHost) => void;
  /** Offered where the device can use a terminal. */
  onSsh?: (mac: PairedHost) => void;
}) {
  const query = signal("");
  // Over a session the order is read once: that session connecting must not move a row.
  const opened = props.current === undefined ? undefined : untracked(() => prefs().macs);
  // The Mac used last comes first. Status never moves a row, so nothing jumps away from a finger.
  const shown = computed(() => {
    const used = opened ?? prefs().macs;
    const text = query().trim().toLowerCase();
    return props.macs.filter((mac) => mac.hostName.toLowerCase().includes(text))
      .sort((a, b) => (used[b.hostId]?.at ?? 0) - (used[a.hostId]?.at ?? 0));
  });
  const twins = computed(() => {
    const seen = new Set<string>();
    return new Set(props.macs.map((mac) => mac.hostName).filter((name) => seen.has(name) || !seen.add(name)));
  });
  const label = (mac: PairedHost) => {
    const status = props.status[mac.hostId];
    return status ? words[status] : "正在检查…";
  };
  const route = (mac: PairedHost) => {
    const path = prefs().macs[mac.hostId]?.path;
    return path ? `上次${path === "relay" ? "中转" : "直连"}` : "";
  };

  return (
    <View style={{ gap: 12 }}>
      <If when={props.macs.length > SEARCH_FROM}>
        <ThemedInput accessibilityLabel="查找 Mac" placeholder="按名称查找" autoCorrect={false}
          value={query()} onChange={(e) => query.set(e.value)} />
      </If>
      <If when={shown().length} else={<Text class="text-muted-foreground" style={{ fontSize: 15 }}>没有叫这个名字的 Mac</Text>}>
        <View class="overflow-hidden rounded-(--radius-container) border border-border bg-card">
          <Each of={shown()} key={(mac) => mac.hostId}>{(mac, index) => (
            <View class={`flex-row items-stretch ${index() ? "border-t border-border" : ""}`}>
            <Pressable accessibilityLabel={mac().hostName} accessibilityHint={mac().hostId === props.current ? undefined : "连接这台 Mac"}
              accessibilityState={{ selected: mac().hostId === props.current }}
              accessibilityValue={{ text: label(mac()) }} disabled={props.busy} onPress={() => props.onOpen(mac())}
              class="flex-row items-center gap-3 px-4 py-3 hover:bg-hover focus-visible:bg-hover active:bg-track"
              style={{ flex: 1, minWidth: 0, minHeight: 68 }}>
              <View class="size-10 items-center justify-center rounded-(--radius-control) bg-info-tint">
                <Icon icon={Monitor} size={20} class="tint-info-foreground" />
              </View>
              <View style={{ flex: 1, minWidth: 0, gap: 3 }}>
                <Text class="text-foreground" style={{ fontSize: 17, fontWeight: "600", numberOfLines: 1 }}>{mac().hostName}</Text>
                <View style={{ flexDirection: "row", alignItems: "center", gap: 6 }}>
                  <View class={props.status[mac().hostId] === "online" ? "size-2 rounded-full bg-success" : "size-2 rounded-full bg-faint"} />
                  <Text class={props.status[mac().hostId] === "online" ? "text-success-foreground" : "text-muted-foreground"}
                    style={{ fontSize: 13 }}>{label(mac())}</Text>
                  <If when={route(mac())}>
                    {(text) => <Text class="text-muted-foreground" style={{ fontSize: 13 }}>{text()}</Text>}
                  </If>
                  <If when={twins().has(mac().hostName)}>
                    <Text class="text-muted-foreground" style={{ flex: 1, minWidth: 0, fontSize: 13, numberOfLines: 1 }}>{mac().fingerprint}</Text>
                  </If>
                </View>
              </View>
              <Text class="text-info-foreground" style={{ fontSize: 15, fontWeight: "600" }}>
                {mac().hostId === props.current ? "当前" : props.opening === mac().hostId ? "连接中…" : "连接"}
              </Text>
            </Pressable>
            <If when={props.onSsh}>
              <Pressable accessibilityLabel={`SSH 连接 ${mac().hostName}`} accessibilityHint="用终端登录这台 Mac"
                disabled={props.busy} onPress={() => props.onSsh?.(mac())}
                class="min-w-14 items-center justify-center border-l border-border px-3 hover:bg-hover focus-visible:bg-hover active:bg-track">
                <Text class="text-muted-foreground" style={{ fontSize: 13, fontWeight: "600" }}>SSH</Text>
              </Pressable>
            </If>
            </View>
          )}</Each>
        </View>
      </If>
    </View>
  );
}
