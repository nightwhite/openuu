import { Text, View } from "nsh";
import { canRetryControl, endControlSession, retryControlSession, sessionStats } from "../state/sessionStore";

const labels = {
  idle: "准备连接…", probing_direct: "正在连接…", switching_relay: "正在尝试中继…",
  waiting_video: "正在等待画面…", locked: "对方已锁屏", ended: "连接已结束", failed: "连接失败",
};

export function SessionIndicator(props: { desktop?: boolean }) {
  return (
    <Text style={{ fontSize: props.desktop ? 12 : 11, numberOfLines: 1, fontWeight: "600", color: "#bae6fd" }}>
      {() => {
        const stats = sessionStats();
        if (stats.phase !== "connected") return labels[stats.phase] ?? "正在连接…";
        const path = stats.path === "relay" ? "中继" : "直连";
        const metrics = [stats.rttMs > 0 ? `${stats.rttMs} ms` : "", stats.fps > 0 ? `${stats.fps} fps` : "",
          props.desktop && stats.bitrateKbps > 0 ? `${(stats.bitrateKbps / 1000).toFixed(1)} Mbps` : ""].filter(Boolean);
        return metrics.length ? `${path} ${metrics.join(" · ")}` : `已连接 · ${path}`;
      }}
    </Text>
  );
}

export function SessionNotice() {
  return <>{() => {
    const { phase, reason } = sessionStats();
    if (phase === "connected") return null;
    const ended = phase === "failed" || phase === "ended";
    const message = ended ? (reason || "请确认对方已开启共享，再重新连接。")
      : phase === "waiting_video" ? "正在获取远程画面，显示后即可操作"
      : phase === "locked" ? "Mac 已锁屏，请在 Mac 上解锁后继续操作"
      : phase === "switching_relay" ? "无法直连，正在建立中继连接" : "正在建立远程会话";
    return (
      <View style={{ position: "absolute", top: "38%", left: 20, right: 20, alignItems: "center" }}>
        <View style={{ backgroundColor: "rgba(29, 35, 49, 0.97)", borderRadius: 14, padding: 18, gap: 14, maxWidth: "100%", alignItems: "center" }}>
          <Text style={{ color: "#ffffff", fontSize: 15, fontWeight: "600", textAlign: "center" }}>{message}</Text>
          {ended ? (
            <View style={{ flexDirection: "row", gap: 12, flexWrap: "wrap", justifyContent: "center" }}>
              <View role="button" onPress={endControlSession} style={{ borderRadius: 8, padding: 12, backgroundColor: "#384254" }}>
                <Text style={{ color: "#ffffff", fontWeight: "600" }}>返回设备</Text>
              </View>
              {canRetryControl() ? (
                <View role="button" onPress={retryControlSession} style={{ borderRadius: 8, padding: 12, backgroundColor: "#2563eb" }}>
                  <Text style={{ color: "#ffffff", fontWeight: "600" }}>重新连接</Text>
                </View>
              ) : null}
            </View>
          ) : null}
        </View>
      </View>
    );
  }}</>;
}
