import { type JSX, Scroll, Text, View } from "nsh";
import { ChevronLeft } from "lucide";
import { Button } from "./UiPrimitives";

/** The frame of every screen outside a session: a title, an optional way back, and what scrolls below. */
export function Page(props: {
  title: string;
  /** A short line above the title, such as which step this is. */
  above?: string;
  onBack?: () => void;
  action?: JSX.Element;
  /** For a page that only asks for something: a column as wide as what is typed in it. */
  narrow?: boolean;
  children?: JSX.Element;
}) {
  return (
    <Scroll style={{ flex: 1 }} keyboardShouldPersistTaps="handled" keyboardDismissMode="on-drag">
      <View style={{
        width: "100%", maxWidth: props.narrow ? 480 : 720, alignSelf: "center", gap: 20,
        paddingLeft: "calc(env(safe-area-inset-left) + 20px)",
        paddingRight: "calc(env(safe-area-inset-right) + 20px)",
        paddingTop: "calc(env(safe-area-inset-top) + 24px)",
        paddingBottom: "calc(env(safe-area-inset-bottom) + 28px)",
      }}>
        <If when={props.onBack}>
          <View style={{ marginLeft: -14, marginBottom: -12 }}>
            <Button variant="ghost" icon={ChevronLeft} onPress={() => props.onBack?.()}>返回</Button>
          </View>
        </If>
        <View style={{ flexDirection: "row", alignItems: "center", gap: 12, minHeight: 44 }}>
          <View style={{ flex: 1, minWidth: 0, gap: 4 }}>
            <If when={props.above}>
              <Text class="text-muted-foreground" style={{ fontSize: 13, fontWeight: "600" }}>{props.above}</Text>
            </If>
            <Text role="header" class="text-foreground" style={{ fontSize: 26, fontWeight: "700" }}>{props.title}</Text>
          </View>
          <View>{props.action}</View>
        </View>
        {props.children}
      </View>
    </Scroll>
  );
}
