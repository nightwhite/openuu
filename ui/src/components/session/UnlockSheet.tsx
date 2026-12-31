import { cleanup, Scroll, signal, Text, View } from "nsh";
import { Sheet } from "nsh/base";
import { X } from "lucide";
import { prefs } from "../../state/prefs";
import { activeHostId, activeHostName, forgetUnlockCredentials, saveUnlockCredentials, setAutoUnlock, unlockPasswordSaved, unlockRefused, unlockSheetOpen, unlockUnknown } from "../../state/sessionStore";
import { Button, Field, FieldLabel, IconButton, Notice, Switch, ThemedInput } from "../UiPrimitives";

/** What the SSH command takes as a login name: the short names macOS gives its accounts. */
const LOGIN_NAME = /^(?!-)[A-Za-z0-9._-]{1,64}$/;
const SWITCH = "锁屏时自动解锁";
/** In UTF-8: one message to that Mac carries no more. */
const LONGEST_PASSWORD = 512;

const close = () => unlockSheetOpen.set(false);

function Credentials() {
  const username = signal(prefs().macs[activeHostId()]?.username ?? "");
  const password = signal("");
  const error = signal("");
  const busy = signal(false);
  let disposed = false;
  cleanup(() => {
    disposed = true;
    password.set("");
  });

  async function run(work: () => Promise<void>, failed: string, done?: () => void) {
    if (busy()) return;
    busy.set(true);
    error.set("");
    try {
      await work();
      if (!disposed) done?.();
    } catch {
      if (!disposed) error.set(failed);
    } finally {
      if (!disposed) busy.set(false);
    }
  }

  function save() {
    const name = username().trim();
    if (name && !LOGIN_NAME.test(name)) {
      error.set("登录用户名只能包含英文字母、数字、点、下划线和短横线，而且不能以短横线开头");
      return;
    }
    if (new TextEncoder().encode(password()).length > LONGEST_PASSWORD) {
      error.set("密码太长，没法自动输入");
      return;
    }
    void run(() => saveUnlockCredentials(name, password() || null), "没能把密码存进这台 Mac 的钥匙串，请再试一次", close);
  }

  return (
    <View style={{ gap: 16 }}>
      <Text class="text-muted-foreground" style={{ fontSize: 14 }}>
        连着「{activeHostName()}」时，只要它锁屏，就自动输入登录密码解锁。
      </Text>
      <Field>
        <FieldLabel>登录用户名（可以不填）</FieldLabel>
        <ThemedInput accessibilityLabel="登录用户名" autoComplete="off" autoCapitalize="none" autoCorrect={false} readonly={busy()}
          value={username()} onChange={(e) => username.set(e.value)} onSubmit={save} />
        <Text class="text-muted-foreground" style={{ fontSize: 13 }}>
          只用来补全 SSH 命令。在那台 Mac 的终端里运行 whoami 就能看到。
        </Text>
      </Field>
      <Field>
        <FieldLabel>登录密码</FieldLabel>
        <ThemedInput accessibilityLabel="登录密码" placeholder={unlockPasswordSaved() ? "已保存，不改就留空" : "那台 Mac 的登录密码"}
          autoFocus masked autoComplete="off" autoCapitalize="none" autoCorrect={false} readonly={busy()}
          value={password()} onChange={(e) => password.set(e.value)} onSubmit={save} />
        <Text class="text-muted-foreground" accessibilityLiveRegion="polite" style={{ fontSize: 13 }}>
          {unlockPasswordSaved() ? "密码已保存，只在这台 Mac 的钥匙串里。" : "还没有保存密码。它只会存进这台 Mac 的钥匙串。"}
        </Text>
        <Text class="text-muted-foreground" style={{ fontSize: 13 }}>
          只在锁屏界面输入密码，不输入用户名，两次没解开就停下。如果那台 Mac 锁屏后要先填名字，密码会打进名字框、别人能看见，这种情况请不要用自动解锁。
        </Text>
        <If when={unlockRefused()}>
          <Notice>上次自动输入两次都没解开这台 Mac，已经停下。确认密码没错，再保存一次就会恢复自动解锁。</Notice>
        </If>
        <If when={unlockUnknown()}>
          <Notice>那台 Mac 还是旧版本，要先把它更新到最新版本，才能自动输入密码。</Notice>
        </If>
      </Field>
      <View style={{ flexDirection: "row", alignItems: "center", gap: 12 }}>
        <Text class="text-foreground" style={{ flex: 1, minWidth: 0, fontSize: 15, fontWeight: "600" }}>{SWITCH}</Text>
        <Switch checked={prefs().macs[activeHostId()]?.autoUnlock !== false} label={SWITCH} onChange={setAutoUnlock} />
      </View>
      <If when={error()}>{(text) => <Notice>{text()}</Notice>}</If>
      <Button large disabled={busy()} onPress={save}>保存</Button>
      <If when={unlockPasswordSaved()}>
        <Button large variant="outline" disabled={busy()}
          onPress={() => void run(forgetUnlockCredentials, "没能从这台 Mac 的钥匙串里清除密码，请再试一次")}>清除密码</Button>
      </If>
    </View>
  );
}

/** The login of the Mac on screen, which this one types on its lock screen by itself. */
export function UnlockSheet() {
  return (
    <Sheet open={unlockSheetOpen()} onOpenChange={({ open }) => unlockSheetOpen.set(open)} side="right" closeOnSwipe
      accessibilityLabel="自动解锁" backdropClass="bg-scrim" popupClass="border-l border-border bg-popover"
      popupStyle={{ width: 380, maxWidth: "92%", paddingTop: "env(safe-area-inset-top)" }}>
      <View style={{ flex: 1 }}>
        <View class="flex-row items-center pl-4 pr-1" style={{ minHeight: 52 }}>
          <Text role="header" class="text-foreground" style={{ flex: 1, fontSize: 18, fontWeight: "700" }}>自动解锁</Text>
          <IconButton icon={X} label="关闭" onPress={close} />
        </View>
        <Scroll style={{ flex: 1 }} keyboardShouldPersistTaps="handled">
          <View style={{ paddingHorizontal: 16, paddingBottom: 20 }}>
            <Credentials />
          </View>
        </Scroll>
      </View>
    </Sheet>
  );
}
