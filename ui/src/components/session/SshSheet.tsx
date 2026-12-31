import { Sheet } from "nsh/base";
import { Text, View } from "nsh";
import { X } from "lucide";
import type { PairedHost } from "../../state/bridge";
import { activeHostId, activeHostName, formFactor } from "../../state/sessionStore";
import { SshCommand } from "../home/SshCommand";
import { IconButton } from "../UiPrimitives";

/** The SSH command that reaches the Mac on screen, over the session. */
export function SshSheet(props: { open: boolean; onOpenChange: (open: boolean) => void }) {
  const phone = () => formFactor() === "phone";
  // Only the id and the name of the Mac asked for are read.
  const asked = (): PairedHost => ({ hostId: activeHostId(), hostName: activeHostName() }) as PairedHost;
  return (
    <Sheet open={props.open} onOpenChange={({ open }) => props.onOpenChange(open)} side={phone() ? "bottom" : "right"} closeOnSwipe
      accessibilityLabel="SSH" backdropClass="bg-scrim"
      popupClass={phone() ? "rounded-t-(--radius-modal) bg-popover" : "border-l border-border bg-popover"}
      popupStyle={phone() ? { height: "60%" } : { width: 420, maxWidth: "92%", paddingTop: "env(safe-area-inset-top)" }}>
      <View style={{ flex: 1 }}>
        <View class="flex-row items-center pl-4 pr-1" style={{ minHeight: 52 }}>
          <Text role="header" class="text-foreground" style={{ flex: 1, fontSize: 18, fontWeight: "700" }}>SSH</Text>
          <IconButton icon={X} label="关闭" onPress={() => props.onOpenChange(false)} />
        </View>
        <View style={{ paddingHorizontal: 16, paddingBottom: "calc(env(safe-area-inset-bottom) + 20px)" }}>
          {/* Asked for only while the sheet is open: a way out is made for each ask. */}
          <If when={props.open}>
            <SshCommand asked={asked} onClose={() => props.onOpenChange(false)} />
          </If>
        </View>
      </View>
    </Sheet>
  );
}
