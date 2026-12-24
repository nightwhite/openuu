import { cleanup, effect, signal, Text, View } from "nsh";
import { OtpInput, type OtpInputRef } from "nsh/base";
import { Button, Notice } from "../UiPrimitives";

export interface PairOutcome {
  error: string;
  /** Sending the same code again cannot help, so it is cleared for the next one. */
  spent?: boolean;
}

/** Eight cells for the code a Mac shows. The last digit connects, so there is nothing else to press. */
export function CodeEntry(props: { busy: boolean; pairing: boolean; onPair: (code: string) => Promise<PairOutcome | null> }) {
  const code = signal("");
  const error = signal("");
  let field: OtpInputRef | undefined;
  cleanup(() => code.set(""));
  effect(() => field?.focus());

  async function submit(digits: string) {
    if (props.busy || digits.length !== 8) return;
    error.set("");
    const failure = await props.onPair(digits);
    if (!failure) return;
    if (failure.spent) code.set("");
    error.set(failure.error);
  }

  return (
    <View style={{ gap: 14, maxWidth: 440 }}>
      <OtpInput ref={(ref) => { field = ref; }} length={8} groups={2} value={code()} disabled={props.pairing}
        accessibilityLabel="Mac 授权码"
        onChange={({ value }) => { error.set(""); code.set(value); }} onComplete={({ value }) => void submit(value)}
        class="flex-row gap-3" groupClass="flex-1 flex-row gap-1.5"
        cellClass="flex-1 h-13 items-center justify-center rounded-(--radius-control) border border-input bg-field text-foreground focus:border-ring data-filled:border-ring disabled:opacity-50"
        cellStyle={{ fontSize: 22, fontWeight: "600", fontVariant: ["tabular-nums"] }}
        caretClass="h-6 w-0.5 bg-foreground" />
      <If when={props.pairing} else={
        <Text class="text-muted-foreground" style={{ fontSize: 15 }}>
          在要控制的 Mac 上打开 OpenUU，开启「共享这台 Mac」，就会看到 8 位授权码。输完自动连接，以后点名字就能连，不用再输。
        </Text>
      }>
        <Text class="text-foreground" accessibilityLiveRegion="polite" style={{ fontSize: 15, fontWeight: "600" }}>正在连接…</Text>
      </If>
      <If when={error()}>{(text) => <Notice>{text()}</Notice>}</If>
      <If when={error() && code().length === 8}>
        <Button large disabled={props.busy} onPress={() => void submit(code())}>再试一次</Button>
      </If>
    </View>
  );
}
