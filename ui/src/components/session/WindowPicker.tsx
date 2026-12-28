import { effect, type JSX, Scroll, signal, Text, View } from "nsh";
import { Button as Pressable, Sheet } from "nsh/base";
import { AArrowDown, AArrowUp, AppWindow, Check, type IconNode, Monitor, RefreshCw, X } from "lucide";
import { openuuBridge } from "../../state/bridge";
import {
  activeHostId,
  activeHostPlatform,
  appLaunchStatuses,
  appListState,
  canOpenWindowPair,
  changeTextSize,
  currentWindow,
  drawerOpen,
  formFactor,
  launchRemoteApp,
  openWindowPair,
  type RemoteAppEntry,
  refreshWindows,
  remoteAppList,
  requestInstalledApps,
  selectedDisplay,
  showWholeDesktop,
  switchWindowWithConfirmation,
  type WindowEntry,
  windowsList,
  windowsListError,
  windowsLocked,
  windowSwitchState,
} from "../../state/sessionStore";
import { Icon } from "../Icon";
import { Button, IconButton, Notice, ThemedInput } from "../UiPrimitives";

/** Something to show on the picture. The check says it is there now. */
function Row(props: {
  icon: IconNode; title: string; detail?: string; status?: string; failed?: boolean; current?: boolean; disabled?: boolean;
  onPress: () => void; children?: JSX.Element;
}) {
  return (
    <View class={`flex-row items-center gap-1 rounded-(--radius-control) border pr-1.5 ${props.current ? "border-info bg-info-tint" : "border-border bg-card"}`}>
      <Pressable accessibilityLabel={props.title} accessibilityState={{ selected: props.current }} disabled={props.disabled}
        accessibilityValue={{ text: props.status || props.detail }} onPress={() => props.onPress()}
        class="flex-1 rounded-(--radius-control) px-3 py-2 hover:bg-hover focus-visible:bg-hover active:bg-track"
        style={{ minHeight: 52, minWidth: 0, justifyContent: "center", opacity: props.disabled ? 0.5 : 1 }}>
        {/* One view for all of it: a base button loses its other children when one of them comes or goes. */}
        <View class="flex-row items-center gap-3">
          <Icon icon={props.icon} size={20} class={props.current ? "tint-info-foreground" : "tint-muted-foreground"} />
          <View style={{ flex: 1, minWidth: 0, gap: 1 }}>
            <Text class="text-foreground" style={{ fontSize: 15, fontWeight: "600", numberOfLines: 1 }}>{props.title}</Text>
            <If when={props.detail}>
              <Text class="text-muted-foreground" style={{ fontSize: 13, numberOfLines: 1 }}>{props.detail}</Text>
            </If>
            <If when={props.status}>
              <Text class={props.failed ? "text-destructive-foreground" : "text-info-foreground"} accessibilityLiveRegion="polite" style={{ fontSize: 13 }}>{props.status}</Text>
            </If>
          </View>
          <If when={props.current}><Icon icon={Check} size={20} class="tint-info-foreground" /></If>
        </View>
      </Pressable>
      {props.children}
    </View>
  );
}

function Windows() {
  const windowsHost = () => activeHostPlatform() === "windows";
  const locked = () => windowsLocked();
  const isCurrent = (w: WindowEntry) => currentWindow()?.window_id === w.window_id;

  /** The window on screen and the chosen one, next to each other. One press is enough. */
  function openBeside(w: WindowEntry) {
    const beside = currentWindow() ?? windowsList().find((other) => other.window_id !== w.window_id);
    if (beside) void openWindowPair(beside, w);
  }

  const status = (w: WindowEntry) => {
    const state = windowSwitchState();
    if (state?.windowId !== w.window_id) return "";
    return state.phase === "switching" ? "正在打开…" : state.message ?? "没能打开这个窗口";
  };

  return (
    <View style={{ gap: 8 }}>
      <If when={!windowsHost()}>
        <Row icon={Monitor} title="整个桌面" current={selectedDisplay() === "main"} disabled={locked()}
          onPress={() => { showWholeDesktop(); drawerOpen.set(false); }} />
      </If>
      <If when={!windowsList().length}>
        <Text class={windowsListError() ? "text-destructive-foreground" : "text-muted-foreground"} style={{ fontSize: 14 }}>
          {windowsListError() ?? "对方没有打开的窗口。可以在下面打开一个应用。"}
        </Text>
      </If>
      <Each of={windowsList()} key={(w) => w.window_id}>{(w) => (
        <Row icon={AppWindow} title={w().app_name} detail={w().title} current={isCurrent(w())} status={status(w())}
          failed={windowSwitchState()?.phase === "error"} disabled={locked()}
          onPress={() => isCurrent(w()) ? drawerOpen.set(false) : switchWindowWithConfirmation(w().window_id)}>
          <If when={!windowsHost() && isCurrent(w())}>
            <IconButton icon={AArrowDown} label="缩小文字" disabled={locked()} onPress={() => changeTextSize(w().window_id, -1)} />
            <IconButton icon={AArrowUp} label="放大文字" disabled={locked()} onPress={() => changeTextSize(w().window_id, 1)} />
          </If>
          <If when={canOpenWindowPair() && !isCurrent(w()) && windowsList().length > 1}>
            <View>
              <Button variant="outline" accessibilityLabel={`并排打开 ${w().app_name}`} disabled={locked()} onPress={() => openBeside(w())}>并排</Button>
            </View>
          </If>
        </Row>
      )}</Each>
    </View>
  );
}

function Apps() {
  const query = signal("");
  const opening = signal("");
  const failure = signal<{ appId: string; message: string } | null>(null);
  const separate = openuuBridge.canOpenRemoteApplication() && activeHostPlatform() === "windows";
  const locked = () => windowsLocked();

  async function openSeparately(app: RemoteAppEntry) {
    if (opening()) return;
    opening.set(app.app_id);
    failure.set(null);
    try {
      await openuuBridge.openRemoteApplication({ hostId: activeHostId(), appId: app.app_id, appName: app.name });
    } catch (error) {
      failure.set({ appId: app.app_id, message: error instanceof Error ? error.message : "无法打开远程应用" });
    } finally {
      opening.set("");
    }
  }

  const matches = () => {
    const text = query().trim().toLowerCase();
    return remoteAppList().filter((app) => app.name.toLowerCase().includes(text) || app.app_id.toLowerCase().includes(text));
  };
  const launch = (app: RemoteAppEntry) => appLaunchStatuses().find((status) => status.appId === app.app_id);
  const status = (app: RemoteAppEntry) => {
    if (failure()?.appId === app.app_id) return failure()!.message;
    switch (launch(app)?.phase) {
      case "launching": return "正在启动…";
      case "confirming": return "正在打开窗口…";
      case "error": return launch(app)!.message ?? "启动失败";
      default: return "";
    }
  };

  return (
    <View style={{ gap: 8 }}>
      <View class="flex-row items-center">
        <Text role="header" class="text-foreground" style={{ flex: 1, fontSize: 16, fontWeight: "700" }}>打开应用</Text>
        <IconButton icon={RefreshCw} label="刷新应用列表" disabled={locked() || appListState().phase === "loading"} onPress={requestInstalledApps} />
      </View>
      <ThemedInput accessibilityLabel="搜索应用" placeholder="搜索应用" autoCorrect={false} value={query()} onChange={(e) => query.set(e.value)} />
      <If when={appListState().phase === "loading"}>
        <Text class="text-muted-foreground" style={{ fontSize: 14 }}>正在获取应用列表…</Text>
      </If>
      <If when={appListState().phase === "error"}><Notice>{appListState().message ?? "获取应用列表失败"}</Notice></If>
      <If when={appListState().phase === "ready" && !matches().length}>
        <Text class="text-muted-foreground" style={{ fontSize: 14 }}>{remoteAppList().length ? "没有匹配的应用" : "对方没有可以打开的应用"}</Text>
      </If>
      <Each of={matches()} key={(app) => app.app_id}>{(app) => (
        <Row icon={AppWindow} title={app().name} detail={app().running ? "运行中" : undefined} status={status(app())}
          failed={failure()?.appId === app().app_id || launch(app())?.phase === "error"} disabled={locked()}
          onPress={() => launchRemoteApp(app().app_id, app().name)}>
          <If when={separate}>
            <View>
              <Button variant="outline" disabled={locked() || Boolean(opening())} onPress={() => void openSeparately(app())}>
                {opening() === app().app_id ? "打开中…" : "在 Mac 单独打开"}
              </Button>
            </View>
          </If>
        </Row>
      )}</Each>
    </View>
  );
}

function Picker() {
  effect(() => {
    if (!drawerOpen()) return;
    // Both lists can be old by now. Keep the host calls outside the render pass.
    const timer = setTimeout(() => {
      if (!drawerOpen() || windowsLocked()) return;
      refreshWindows();
      requestInstalledApps();
    }, 0);
    return () => clearTimeout(timer);
  });
  return (
    <View style={{ flex: 1 }}>
      <View class="flex-row items-center pl-4 pr-1" style={{ minHeight: 52 }}>
        <Text role="header" class="text-foreground" style={{ flex: 1, fontSize: 18, fontWeight: "700" }}>窗口</Text>
        <IconButton icon={X} label="关闭" onPress={() => drawerOpen.set(false)} />
      </View>
      <Scroll style={{ flex: 1 }} keyboardShouldPersistTaps="handled" keyboardDismissMode="on-drag">
        <View style={{ gap: 18, paddingHorizontal: 16, paddingBottom: "calc(env(safe-area-inset-bottom) + 20px)" }}>
          <Windows />
          <Apps />
        </View>
      </Scroll>
    </View>
  );
}

/** Which window, app or desktop the picture shows. */
export function WindowPicker() {
  const phone = () => formFactor() === "phone";
  return (
    <Sheet open={drawerOpen()} onOpenChange={({ open }) => drawerOpen.set(open)} side={phone() ? "bottom" : "right"} closeOnSwipe
      accessibilityLabel="窗口和应用" backdropClass="bg-scrim"
      popupClass={phone() ? "rounded-t-(--radius-modal) bg-popover" : "border-l border-border bg-popover"}
      popupStyle={phone() ? { height: "78%" } : { width: 380, maxWidth: "92%", paddingTop: "env(safe-area-inset-top)" }}>
      <Picker />
    </Sheet>
  );
}
