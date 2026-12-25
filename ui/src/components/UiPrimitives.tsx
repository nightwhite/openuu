import { Text, View, type JSX } from "nsh";
import {
  Button as BaseButton,
  Input as BaseInput,
  type InputProps as BaseInputProps,
  Switch as BaseSwitch,
} from "nsh/base";
import { CircleAlert, type IconNode, Info } from "lucide";
import { Icon } from "./Icon";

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
    <Text class="text-muted-foreground" style={{ fontSize: 13, fontWeight: "600" }}>
      {props.children}
    </Text>
  );
}

type BadgeVariant = "success" | "warning" | "secondary";

function badgeBoxClass(variant?: BadgeVariant): string {
  if (variant === "success") return "rounded-full bg-success-tint px-2.5 py-0.5";
  if (variant === "warning") return "rounded-full bg-warn-tint px-2.5 py-0.5";
  return "rounded-full bg-secondary px-2.5 py-0.5";
}

function badgeTextClass(variant?: BadgeVariant): string {
  if (variant === "success") return "text-success-foreground";
  if (variant === "warning") return "text-warning-foreground";
  return "text-secondary-foreground";
}

export function Badge(props: { variant?: BadgeVariant; children?: JSX.Element }) {
  return (
    <View class={badgeBoxClass(props.variant)}>
      <Text class={badgeTextClass(props.variant)} style={{ fontSize: 12, fontWeight: "600" }}>
        {props.children}
      </Text>
    </View>
  );
}

const FOCUS = "focus-visible:border-ring transition-colors duration-120 motion-reduce:transition-none";
const BUTTONS = {
  default: { box: `bg-primary border border-primary hover:opacity-90 active:opacity-80 ${FOCUS}`, text: "text-primary-foreground", icon: "tint-primary-foreground" },
  outline: { box: `border border-border bg-secondary hover:bg-hover active:bg-track ${FOCUS}`, text: "text-foreground", icon: "tint-foreground" },
  ghost: { box: `border border-transparent hover:bg-hover active:bg-track ${FOCUS}`, text: "text-info-foreground", icon: "tint-info-foreground" },
} as const;

/** `large` is the one main action of a surface. Every size keeps a 44 point touch target. */
export function Button(props: {
  variant?: keyof typeof BUTTONS;
  disabled?: boolean;
  large?: boolean;
  icon?: IconNode;
  accessibilityLabel?: string;
  onPress?: () => void;
  children?: JSX.Element;
}) {
  return (
    <BaseButton
      disabled={props.disabled}
      accessibilityLabel={props.accessibilityLabel}
      onPress={() => props.onPress?.()}
      hitSlop={props.large ? undefined : { top: 4, bottom: 4 }}
      class={`rounded-(--radius-control) flex-row items-center justify-center gap-1.5 ${BUTTONS[props.variant ?? "default"].box}`}
      style={{
        alignSelf: props.large ? "stretch" : "flex-start",
        minHeight: props.large ? 48 : 36,
        paddingHorizontal: props.large ? 18 : 14,
        paddingVertical: 6,
        opacity: props.disabled ? 0.5 : 1,
      }}
    >
      {props.icon ? <Icon icon={props.icon} size={16} class={BUTTONS[props.variant ?? "default"].icon} /> : null}
      <Text class={BUTTONS[props.variant ?? "default"].text} style={{ fontSize: props.large ? 16 : 14, fontWeight: "600", numberOfLines: 1 }}>
        {props.children}
      </Text>
    </BaseButton>
  );
}

/** A button that is only an icon. The label is what assistive technologies say and what a tooltip would. */
export function IconButton(props: { icon: IconNode; label: string; disabled?: boolean; onPress: () => void }) {
  return (
    <BaseButton accessibilityLabel={props.label} disabled={props.disabled} onPress={() => props.onPress()}
      class={`size-11 items-center justify-center rounded-(--radius-control) ${BUTTONS.ghost.box}`}
      style={{ opacity: props.disabled ? 0.5 : 1 }}>
      <Icon icon={props.icon} size={20} class="tint-muted-foreground" />
    </BaseButton>
  );
}

export function Switch(props: { checked: boolean; label: string; disabled?: boolean; onChange: (checked: boolean) => void }) {
  return (
    <BaseSwitch checked={props.checked} disabled={props.disabled} accessibilityLabel={props.label}
      onChange={({ checked }) => props.onChange(checked)} hitSlop={10}
      trackClass="w-12 rounded-full bg-track p-0.5 transition-colors duration-180 motion-reduce:transition-none checked:bg-success disabled:opacity-50"
      thumbClass="size-6 rounded-full bg-knob shadow-sm transition-transform duration-180 motion-reduce:transition-none checked:translate-x-5" />
  );
}

/** Something to know (`info`) or to act on (`error`), said by an icon and words as well as the color. */
export function Notice(props: { kind?: "error" | "info"; children?: JSX.Element }) {
  const error = props.kind !== "info";
  return (
    <View role={error ? "alert" : undefined} accessibilityLiveRegion="polite"
      class={`flex-row items-center gap-2.5 rounded-(--radius-control) px-3 py-2.5 ${error ? "bg-destructive-tint" : "bg-info-tint"}`}>
      <Icon icon={error ? CircleAlert : Info} size={18} class={error ? "tint-destructive-foreground" : "tint-info-foreground"} />
      <Text class={error ? "text-destructive-foreground" : "text-info-foreground"} style={{ flex: 1, minWidth: 0, fontSize: 14 }}>
        {props.children}
      </Text>
    </View>
  );
}

export function ThemedInput(props: BaseInputProps) {
  return (
    <BaseInput
      {...props}
      class="rounded-(--radius-control) border border-input bg-field px-3 py-2 text-foreground focus:border-ring"
      style={[{ minHeight: 44, fontSize: 16 }, props.style]}
    />
  );
}
