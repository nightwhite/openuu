import { cleanup, computed, effect, lifecycle, signal, Text, untracked, View } from "nsh";
import type { Service } from "../../state/service";
import { Badge, Card, Notice, Switch } from "../UiPrimitives";
import { sharingBadge, sharingState, syncSharingApproval, turnSharing, OPENING_MS, type SharingContext } from "./sharingActions";
import { SharingManageFooter, SharingStateSections } from "./SharingSections";
import { SshAccess } from "./SshAccess";

/** Lets other devices control this Mac. Off, it asks for nothing and checks nothing. */
export function SharingCard(props: { service: Service; onManage: () => void }) {
  const error = signal("");
  const showing = signal(false);
  const triedPrivacy = signal(false);
  const opening = signal<"screenRecording" | "accessibility" | null>(null);
  const verifying = signal(false);
  const ctx: SharingContext = {
    service: props.service, error, showing, triedPrivacy, opening, verifying,
    flow: { approvedUntil: 0, disposed: false },
  };
  const state = computed(() => sharingState(ctx.service.settings()));

  effect(() => {
    if (!opening()) return;
    // System Settings is in front now, or it is not coming.
    if (lifecycle() !== "active") return opening.set(null);
    const timer = setTimeout(() => opening.set(null), OPENING_MS);
    return () => clearTimeout(timer);
  });

  effect(() => {
    const local = ctx.service.settings();
    if (ctx.service.pending()) return;
    untracked(() => syncSharingApproval(ctx, local));
  });

  cleanup(() => { ctx.flow.disposed = true; });

  return (
    <Card>
      <View style={{ gap: 14 }}>
        <View style={{ flexDirection: "row", alignItems: "center", gap: 12 }}>
          <View style={{ flex: 1, minWidth: 0, flexDirection: "row", flexWrap: "wrap", alignItems: "center", gap: 8 }}>
            <Text role="header" class="text-foreground" style={{ fontSize: 18, fontWeight: "700" }}>共享这台 Mac</Text>
            <If when={sharingBadge(ctx.service, state(), verifying())}>{(text) => <Badge variant={state() === "ready" ? "success" : "warning"}>{text()}</Badge>}</If>
          </View>
          <Switch checked={ctx.service.settings().sharing} label="共享这台 Mac" disabled={Boolean(ctx.service.pending())} onChange={(on) => turnSharing(ctx, on)} />
        </View>

        <If when={verifying()}>
          <Text class="text-muted-foreground" style={{ fontSize: 14 }}>请在系统弹出的验证框里确认。看不到验证框？它可能被别的窗口挡住了。</Text>
        </If>

        <SharingStateSections ctx={ctx} state={state} />

        <If when={ctx.service.settings().ssh}><SshAccess ctx={ctx} /></If>

        <If when={ctx.error()}>{(text) => <Notice>{text()}</Notice>}</If>

        {/* Read from this Mac's own records, so it also opens while sharing and the background service are off. */}
        <SharingManageFooter busy={Boolean(ctx.service.pending())} onManage={props.onManage} />
      </View>
    </Card>
  );
}
