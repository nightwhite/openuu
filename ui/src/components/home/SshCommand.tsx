import { Clipboard, computed, effect, signal, Text, View } from "nsh";
import { openuuBridge, type PairedHost } from "../../state/bridge";
import { prefs } from "../../state/prefs";
import { REMOVED_HERE, sshError } from "../../state/serviceErrors";
import { Button, Card, Notice } from "../UiPrimitives";

/** The command that reaches a paired Mac over SSH, ready to copy. */
export function SshCommand(props: { asked: () => PairedHost; onClose: () => void }) {
  const command = signal("");
  const error = signal("");
  const copied = signal(false);
  /** The login name there, once it was filled in for this Mac. */
  const username = computed(() => prefs().macs[props.asked().hostId]?.username ?? "");
  /** Only the answer to what was asked last is shown. */
  let asking = 0;
  const ask = (way: Promise<string>) => {
    const mine = ++asking;
    command.set("");
    error.set("");
    copied.set(false);
    way.then(
      (next) => { if (mine === asking) command.set(next); },
      (cause) => { if (mine === asking) error.set(sshError(cause)); },
    );
  };
  effect(() => {
    ask(openuuBridge.sshCommand(props.asked().hostId, username()));
    return () => { asking++; };
  });
  const allow = () => ask(openuuBridge.allowSshCommand(props.asked().hostId, username()));
  const copy = () => {
    const mine = asking;
    const notCopied = () => {
      if (mine !== asking) return;
      copied.set(false);
      error.set("没能复制，请手动选中命令复制");
    };
    void Clipboard.writeText(command()).then((result) => {
      if (result === "failed" || mine !== asking) return notCopied();
      error.set("");
      copied.set(true);
    }, notCopied);
  };

  return (
    <Card>
      <View style={{ gap: 10 }}>
        <Text role="header" class="text-foreground" style={{ fontSize: 16, fontWeight: "700" }}>用 SSH 连接 {props.asked().hostName}</Text>
        <If when={command()}>
          <View selectable class="rounded-(--radius-control) bg-track px-3 py-2">
            <Text class="text-foreground" style={{ fontSize: 13, fontFamily: "monospace" }}>{command()}</Text>
          </View>
          <Text class="text-muted-foreground" style={{ fontSize: 14 }}>
            {command().includes("用户名") ? "把“用户名”换成那台 Mac 的登录名。" : ""}连不上时检查：那台开着“共享这台 Mac”，打开了 SSH 开关和系统的“远程登录”。
          </Text>
        </If>
        <If when={error()}>{(text) => <Notice>{text()}</Notice>}</If>
        <If when={error() === REMOVED_HERE}>
          <Text class="text-muted-foreground" style={{ fontSize: 14 }}>重新允许后才能连它。它仍然不能控制这台 Mac。</Text>
        </If>
        <View style={{ flexDirection: "row", gap: 8 }}>
          <If when={error() === REMOVED_HERE}>
            <Button onPress={allow}>重新允许</Button>
          </If>
          <If when={command()}>
            <Button onPress={copy}>{copied() ? "已复制" : "复制命令"}</Button>
          </If>
          <Button variant="outline" onPress={props.onClose}>收起</Button>
        </View>
      </View>
    </Card>
  );
}
