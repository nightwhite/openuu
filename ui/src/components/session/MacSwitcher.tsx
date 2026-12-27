import { cleanup, computed, Scroll, signal, Text, View } from "nsh";
import { Sheet } from "nsh/base";
import { X } from "lucide";
import type { PairedHost, PairedHostStatus } from "../../state/bridge";
import { switchableMacs, switchPairedMac } from "../../state/homeActions";
import { watchMacStatus } from "../../state/homePolling";
import { activeHostId, formFactor, macListOpen } from "../../state/sessionStore";
import { MacList } from "../home/MacList";
import { IconButton } from "../UiPrimitives";

function Choices() {
  const status = signal<Record<string, PairedHostStatus>>({});
  let disposed = false;
  cleanup(() => { disposed = true; });
  // Only a new list starts the checks over, not the choice made from it.
  const macs = computed(switchableMacs);
  watchMacStatus({ isDisposed: () => disposed }, macs, () => false, status);

  /** The Mac on screen is the way back: its session stays as it is. */
  function choose(mac: PairedHost) {
    // Switch first: a list that closes hands the keyboard back to whatever Mac is on screen.
    if (mac.hostId !== activeHostId()) switchPairedMac(mac, status());
    macListOpen.set(false);
  }

  return (
    <View style={{ flex: 1 }}>
      <View class="flex-row items-center pl-4 pr-1" style={{ minHeight: 52 }}>
        <Text role="header" class="text-foreground" style={{ flex: 1, fontSize: 18, fontWeight: "700" }}>换一台 Mac</Text>
        <IconButton icon={X} label="关闭" onPress={() => macListOpen.set(false)} />
      </View>
      <Scroll style={{ flex: 1 }} keyboardShouldPersistTaps="handled" keyboardDismissMode="on-drag">
        <View style={{ paddingHorizontal: 16, paddingBottom: "calc(env(safe-area-inset-bottom) + 20px)" }}>
          <MacList macs={macs()} status={status()} busy={false} opening="" current={activeHostId()} onOpen={choose} />
        </View>
      </Scroll>
    </View>
  );
}

/** The paired Macs over a session, which goes on until another one is chosen. */
export function MacSwitcher() {
  const phone = () => formFactor() === "phone";
  return (
    <Sheet open={macListOpen()} onOpenChange={({ open }) => macListOpen.set(open)} side={phone() ? "bottom" : "right"} closeOnSwipe
      accessibilityLabel="换一台 Mac" backdropClass="bg-scrim"
      popupClass={phone() ? "rounded-t-(--radius-modal) bg-popover" : "border-l border-border bg-popover"}
      popupStyle={phone() ? { height: "60%" } : { width: 380, maxWidth: "92%", paddingTop: "env(safe-area-inset-top)" }}>
      <Choices />
    </Sheet>
  );
}
