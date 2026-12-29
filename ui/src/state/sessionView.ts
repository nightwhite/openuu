import { computed } from "nsh";
import { activeHostName, awaitingPicture, sessionStats, windowsList, windowSwitchState } from "./sessionStore";

/** The four things a session can be. Each has its own words, icon and color wherever it shows. */
export type SessionView = "connecting" | "viewing" | "ready" | "ended";

export const sessionView = computed<SessionView>(() => {
  switch (sessionStats().phase) {
    case "connected": return awaitingPicture() ? "connecting" : "ready";
    case "locked": return "viewing";
    case "ended": case "failed": return "ended";
    default: return "connecting";
  }
});

export const connectingText = computed(() => {
  switch (sessionStats().phase) {
    case "switching_relay": return "正在改走中转…";
    case "reconnecting": return "网络中断，正在重连…";
    case "waiting_video": case "connected": return "正在等画面…";
    default: return "正在连接…";
  }
});

/** How the picture travels and how fast. It comes second to whether the Mac can be used. */
export function routeText(): string {
  const { path, rttMs } = sessionStats();
  return [path === "relay" ? "中转" : "直连", rttMs > 0 ? `${rttMs} ms` : ""].filter(Boolean).join(" ");
}

/** What follows `routeText` where there is room for it. */
export function routeDetail(): string {
  const { fps, bitrateKbps } = sessionStats();
  return [fps > 0 ? `· ${fps} fps` : "", bitrateKbps > 0 ? `· ${(bitrateKbps / 1000).toFixed(1)} Mbps` : ""].filter(Boolean).join(" ");
}

/** The app is putting a window on screen. The picture is still empty, so say what is coming. */
export const openingText = computed(() => {
  const state = windowSwitchState();
  if (state?.phase !== "switching") return "";
  const name = windowsList().find((w) => w.window_id === state.windowId)?.app_name;
  return name ? `正在打开「${name}」…` : "正在打开窗口…";
});

/** What to do next for each way a session ends. `retry` is false when trying again cannot work. */
const endings: Array<[pattern: RegExp, advice: string, retry?: false]> = [
  [/解锁|锁屏/, "那台 Mac 锁着屏。先在那台 Mac 上解锁，再重新连接。"],
  [/暂停远程共享/, "那台 Mac 关掉了共享。在那台 Mac 上打开「共享这台 Mac」，再重新连接。"],
  [/屏幕录制|辅助功能/, "那台 Mac 还没给够系统权限。在那台 Mac 的「共享这台 Mac」里按提示开好，再重新连接。"],
  [/接管/, "另一台设备正在控制那台 Mac。要换回这台，点「重新连接」。"],
  [/停止了屏幕共享/, "那台 Mac 上的屏幕共享停止了。需要继续时，点「重新连接」。"],
  [/撤销|未获.*授权/, "那台 Mac 不再允许这台设备控制它。在那台 Mac 上显示一个新的授权码，回首页点「添加 Mac」。", false],
  [/未在线或已关闭/, "那台 Mac 现在不在线。确认它开着、没有睡眠，并且打开了「共享这台 Mac」，再重新连接。"],
  [/连接还没结束/, "服务器还留着这台设备上一次的连接。过一会儿，再重新连接。"],
  [/拒绝连接|设备认证失败/, "那台 Mac 拒绝了连接。确认它打开了「共享这台 Mac」，再重新连接。还是不行，就在那台 Mac 上显示新的授权码，重新添加。"],
  [/服务密钥/, "服务密钥已经失效。回首页打开「设置」，点「更改服务器」重新填写。", false],
  [/身份公钥|身份不一致|身份已改变|目标电脑身份|配对记录不符/, "那台 Mac 的身份和配对时不一样，为了安全没有连接。在那台 Mac 上显示一个新的授权码，回首页点「添加 Mac」。", false],
  [/未配置中继/, "两边的网络不能直连，服务器也没有开中转。让两台设备连同一个 Wi-Fi，再重新连接。"],
  [/未能显示远程画面/, "连上了，但一直没有画面。在那台 Mac 上检查屏幕录制权限，再重新连接。"],
  [/离线|未响应|认证超时/, "那台 Mac 没有回应。确认它开着、连着网，并且打开了「共享这台 Mac」，再重新连接。"],
  [/信令|连接配置|连接节点|连接服务/, "连不上服务器。检查这台设备的网络，再重新连接。"],
  [/中继/, "中转没有接通。检查两边的网络，再重新连接。"],
  [/连接已(中断|断开)|控制(通道|请求)/, "连接断了。检查两边的网络，再重新连接。"],
];

export const ending = computed(() => {
  const reason = sessionStats().reason?.trim() ?? "";
  const known = endings.find(([pattern]) => pattern.test(reason));
  return {
    title: `和「${activeHostName()}」断开了`,
    advice: known?.[1] ?? (reason || "确认那台 Mac 打开了「共享这台 Mac」，再重新连接。"),
    retry: known?.[2] ?? true,
  };
});
