export function questionShortcutIndex(
  event: Pick<KeyboardEvent, "key" | "composedPath">,
  card: EventTarget,
): number | null {
  // React events can bubble through a portal even when focus is outside the card's DOM.
  if (!event.composedPath().includes(card) || !/^[1-9]$/.test(event.key)) return null;
  return Number(event.key) - 1;
}
