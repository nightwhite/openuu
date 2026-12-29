// A native diagnostic may contain user input. Only present fixed messages.

/** Why the server could not be set up, and what to check next. */
export function setupError(cause: unknown): string {
  switch (cause instanceof Error ? cause.message : "") {
    case "service_timeout": return "连接超时，请检查网络和服务器端口";
    case "service_unreachable": case "无法连接服务，请检查地址、证书和网络":
      return "无法连接服务器，请检查地址、端口和网络";
    case "service_tls": case "无法创建安全连接":
      return "无法建立安全连接，请核对 HTTPS 地址、证书和系统时间";
    case "服务密钥不正确": case "服务密钥无效": case "服务密钥无效，请重新配置":
      return "服务密钥无效，请从已配置的 Mac 重新复制";
    case "service_incompatible": case "服务未启用授权码配对或版本不兼容":
      return "此地址没有返回可用的 OpenUU 服务，请核对地址和端口";
    case "service_storage": return "服务器验证通过，但未能保存设置，请检查本机存储和文件权限";
    case "service_busy": return "服务器暂时不可用，请稍后重试";
    case "尝试次数过多，请稍后再试": return "尝试次数过多，请稍后再试";
    case "更换服务器或密钥前，请先关闭本机共享": return "更改服务器或密钥前，请先关闭「共享这台 Mac」";
    default: return "连接服务器失败，请检查服务器地址和服务密钥";
  }
}

/** The Mac was removed from those allowed here, which only allowing it again undoes. */
export const REMOVED_HERE = "这台 Mac 在本机被移除过授权";

/** What the native side says about SSH, which holds nothing a person typed. */
const SSH_ERRORS = [
  "没有通过本机身份验证",
  "这台 Mac 还不在设备网络里。两台要用同一个服务器，并且配对过",
  "本机后台服务没有回应，请重启 OpenUU 后再试",
  "共享服务不可用，请解锁本机并确认使用同一版本",
  REMOVED_HERE,
  "只有两台 Mac 之间能用 SSH",
  "设备网络没有启动",
  "本机端口被占用",
];

export function sshError(cause: unknown): string {
  const message = cause instanceof Error ? cause.message : "";
  // Starting the background service fails for the same reasons as sharing does.
  return SSH_ERRORS.includes(message) ? message : serviceError(cause, "没能完成，请重启 OpenUU 后再试");
}

/** Why pairing, connecting or sharing failed. `fallback` names the next step for everything else. */
export function serviceError(cause: unknown, fallback: string): string {
  const message = cause instanceof Error ? cause.message : "";
  // What starting the background service says names paths and codes, which are none of the below.
  if (/openuu-hostd|launchctl|LaunchAgent|本机共享服务尚未启动|共享服务响应无效/.test(message)) {
    return "本机后台服务没能启动，请重新安装 OpenUU 后再试";
  }
  if (/401|403|服务密钥(不正确|无效)/.test(message)) return "服务密钥无效，请在「设置」里重新填写";
  if (/429|频繁|次数过多/.test(message)) return "尝试次数过多，请稍后再试";
  if (/404|授权码无效|已过期/.test(message)) return "授权码不对或已过期，请在那台 Mac 上重新显示一个";
  if (message.includes("已绑定旧账户")) return "这台 Mac 还绑着旧版账户，请先从旧账户里关闭共享";
  // Said by the app itself when this copy cannot share or its background service fails, word for word.
  const own = /OpenUU 需要安装到「应用程序」才能共享这台 Mac|「应用程序」里有另一款同名的 OpenUU，请先给它改名|请打开 OpenUU 来共享这台 Mac|这是 Intel 版 OpenUU，这台 Mac 请用苹果芯片版|后台服务没能启动（(?:系统错误 \d+|系统没有响应)）。请重启这台 Mac 再试|后台服务没能停下（(?:系统错误 \d+|系统没有响应)）。请重启这台 Mac，再打开 OpenUU/.exec(message);
  return own ? own[0] : fallback;
}
