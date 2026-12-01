import { Combobox } from "@base-ui/react/combobox";
import { CheckIcon, ChevronDownIcon } from "lucide-react";
import { useEffect, useId, useMemo, useState } from "react";
import { htmlLangTag, useLang, useT } from "~/i18n";
import { getDesktopChrome, listSystemFontFamilies } from "~/lib/desktopChrome";
import { type FontStyle, normalizeFontFamily, setCustomFontFamily, setFontStyle, usePrefs } from "~/state/prefs";
import { Button } from "../ui/button";
import { Input } from "../ui/primitives";

const PRESETS = ["sans", "serif", "mono"] as const;

type FontOption = { label: string } & ({ preset: FontStyle } | { family: string });

function optionKey(option: FontOption) {
  return "preset" in option ? option.preset : `family:${option.family}`;
}

export function FontPicker({ labelId }: { labelId: string }) {
  const t = useT();
  const lang = htmlLangTag(useLang());
  const preset = usePrefs((state) => state.fontStyle);
  const family = usePrefs((state) => state.customFontFamily);
  const desktop = getDesktopChrome().chrome !== "web";
  const [open, setOpen] = useState(false);
  const [query, setQuery] = useState("");
  const [families, setFamilies] = useState<string[] | null>(null);
  const valueId = useId();

  useEffect(() => {
    if (!open || !desktop || families !== null) return;
    let active = true;
    void listSystemFontFamilies().then(
      (result) => {
        if (active) setFamilies(result);
      },
      () => {
        if (active) setFamilies([]);
      },
    );
    return () => {
      active = false;
    };
  }, [open, desktop, families]);

  const installed = useMemo<FontOption[]>(() => {
    if (!families?.length) return [];
    const names = new Map<string, string>();
    for (const name of families) {
      const family = normalizeFontFamily(name);
      if (family) names.set(family.toLowerCase(), family);
    }
    return [...names.values()]
      .sort(new Intl.Collator(lang).compare)
      .map((family) => ({ label: family, family }));
  }, [families, lang]);
  const loading = desktop && families === null;
  const unavailable = desktop && !loading && installed.length === 0;
  const manual = !desktop || unavailable;
  const typedFamily = manual ? normalizeFontFamily(query) : null;
  const presets = PRESETS.map((id) => ({ label: t(`settings.font.${id}`), preset: id }));
  const options: FontOption[] = [...presets, ...installed];
  if (typedFamily) options.unshift({ label: t("settings.fontSaveFamily", { family: typedFamily }), family: typedFamily });
  const selected: FontOption = family ? { label: family, family } : { label: t(`settings.font.${preset}`), preset };
  const inputLabel = t(manual ? "settings.fontEnterFamily" : "settings.fontSearch");

  return (
    <Combobox.Root<FontOption>
      open={open}
      onOpenChange={(next) => {
        if (next) setQuery("");
        setOpen(next);
      }}
      inputValue={query}
      onInputValueChange={setQuery}
      items={options}
      filter={(option, search) => option.label.toLowerCase().includes(search.trim().toLowerCase())}
      autoHighlight={manual}
      value={selected}
      itemToStringLabel={(option) => option.label}
      isItemEqualToValue={(option, value) => optionKey(option) === optionKey(value)}
      onValueChange={(option) => {
        if (!option) return;
        if ("preset" in option) setFontStyle(option.preset);
        else setCustomFontFamily(option.family);
      }}
    >
      <Combobox.Trigger
        aria-labelledby={`${labelId} ${valueId}`}
        render={<Button variant="outline" size="sm" className="w-48 max-w-[calc(100vw-4rem)] justify-between font-normal" />}
      >
        <span id={valueId} className="truncate">{selected.label}</span>
        <Combobox.Icon><ChevronDownIcon className="size-3.5 text-muted-foreground" /></Combobox.Icon>
      </Combobox.Trigger>
      <Combobox.Portal>
        <Combobox.Positioner align="end" sideOffset={4} collisionPadding={8} className="z-[130]">
          <Combobox.Popup aria-labelledby={labelId} className="dropdown-glass flex max-h-(--available-height) w-72 max-w-[calc(100vw-1rem)] flex-col rounded-lg p-1 shadow-lg outline-none">
            <div className="p-1">
              <Combobox.Input aria-label={inputLabel} placeholder={inputLabel} render={<Input />} />
            </div>
            {loading || unavailable ? (
              <p role="status" className="px-2 py-1 text-xs text-muted-foreground">
                {t(loading ? "settings.fontLoading" : "settings.fontListUnavailable")}
              </p>
            ) : null}
            {!loading ? (
              <Combobox.Empty className="px-2 py-1.5 text-xs text-muted-foreground empty:hidden">
                {t("settings.fontNoMatches")}
              </Combobox.Empty>
            ) : null}
            <Combobox.List className="min-h-0 overflow-y-auto overscroll-contain">
              {(option: FontOption) => (
                <Combobox.Item key={optionKey(option)} value={option} className="flex min-h-7 cursor-pointer items-center justify-between gap-2 rounded-sm px-2 py-1 text-sm outline-none data-highlighted:bg-accent data-highlighted:text-accent-foreground">
                  <span className="truncate" title={option.label}>{option.label}</span>
                  <Combobox.ItemIndicator className="shrink-0"><CheckIcon className="size-3.5" /></Combobox.ItemIndicator>
                </Combobox.Item>
              )}
            </Combobox.List>
          </Combobox.Popup>
        </Combobox.Positioner>
      </Combobox.Portal>
    </Combobox.Root>
  );
}
