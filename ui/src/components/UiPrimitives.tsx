import { Text, View, type JSX } from "nsh";
import { Input as BaseInput, type InputProps as BaseInputProps } from "nsh/base";

export function Card(props: { children?: JSX.Element }) {
  return (
    <View class="rounded-(--radius-container) border border-border bg-card p-4">
      {props.children}
    </View>
  );
}

export function CardHeader(props: { children?: JSX.Element }) {
  return <View style={{ marginBottom: 10 }}>{props.children}</View>;
}

export function CardTitle(props: { children?: JSX.Element }) {
  return (
    <Text class="text-foreground" style={{ fontSize: 16, fontWeight: "700" }}>
      {props.children}
    </Text>
  );
}

export function CardPanel(props: { children?: JSX.Element }) {
  return <View>{props.children}</View>;
}

export function Field(props: { children?: JSX.Element }) {
  return <View style={{ gap: 6 }}>{props.children}</View>;
}

export function FieldLabel(props: { children?: JSX.Element }) {
  return (
    <Text class="text-muted-foreground" style={{ fontSize: 12, fontWeight: "600" }}>
      {props.children}
    </Text>
  );
}

export function Badge(props: {
  variant?: "success" | "warning" | "secondary";
  children?: JSX.Element;
}) {
  const cls =
    props.variant === "success"
      ? "rounded-full bg-success-tint px-2.5 py-0.5"
      : props.variant === "warning"
        ? "rounded-full bg-warn-tint px-2.5 py-0.5"
        : "rounded-full bg-secondary px-2.5 py-0.5";
  const textCls =
    props.variant === "success"
      ? "text-success-foreground"
      : props.variant === "warning"
        ? "text-warning-foreground"
        : "text-secondary-foreground";
  return (
    <View class={cls}>
      <Text class={textCls} style={{ fontSize: 11, fontWeight: "600" }}>
        {props.children}
      </Text>
    </View>
  );
}

export function Button(props: {
  variant?: "default" | "outline";
  disabled?: boolean;
  large?: boolean;
  onPress?: () => void;
  children?: JSX.Element;
}) {
  const isOutline = props.variant === "outline";
  return (
    <View
      role="button"
      disabled={props.disabled}
      onPress={() => { if (!props.disabled) props.onPress?.(); }}
      class={
        isOutline
          ? "rounded-(--radius-control) border border-border bg-secondary px-3.5 py-2"
          : "rounded-(--radius-control) bg-primary px-3.5 py-2"
      }
      style={{
        alignSelf: props.large ? "stretch" : "flex-start",
        minHeight: props.large ? 44 : undefined,
        justifyContent: "center",
        alignItems: "center",
        opacity: props.disabled ? 0.5 : 1,
      }}
    >
      <Text
        class={isOutline ? "text-foreground" : "text-primary-foreground"}
        style={{ fontSize: props.large ? 15 : 13, fontWeight: "600" }}
      >
        {props.children}
      </Text>
    </View>
  );
}

export function ThemedInput(props: BaseInputProps) {
  return (
    <BaseInput
      {...props}
      class="rounded-(--radius-control) border border-input bg-field px-3 py-2 text-foreground"
      style={[{ minHeight: 36 }, props.style]}
    />
  );
}
