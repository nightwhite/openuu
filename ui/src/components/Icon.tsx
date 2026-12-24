import { Image } from "nsh";
import type { IconNode } from "lucide";

const sources = new Map<IconNode, string>();

/** Lucide ships an icon as `[tag, attributes]` pairs; the image element takes a drawing. */
function source(icon: IconNode): string {
  let uri = sources.get(icon);
  if (!uri) {
    const shapes = icon.map(([tag, attrs]) =>
      `<${tag} ${Object.entries(attrs).map(([name, value]) => `${name}="${value}"`).join(" ")}/>`).join("");
    uri = `data:image/svg+xml,${encodeURIComponent(
      `<svg xmlns="http://www.w3.org/2000/svg" width="24" height="24" viewBox="0 0 24 24" fill="none" stroke="#000" stroke-width="2" stroke-linecap="round" stroke-linejoin="round">${shapes}</svg>`,
    )}`;
    sources.set(icon, uri);
  }
  return uri;
}

/** One icon family for the whole app. It is decoration: the text or label beside it says what it means. */
export function Icon(props: { icon: IconNode; size?: number; class?: string }) {
  return (
    <Image src={source(props.icon)} accessible={false} class={props.class ?? "tint-foreground"}
      style={{ width: props.size ?? 20, height: props.size ?? 20 }} />
  );
}
