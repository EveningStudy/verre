import { Combobox } from "@base-ui/react/combobox";
import { CheckIcon, ChevronDownIcon, FolderPlusIcon, FolderXIcon, MessageSquareIcon, PinIcon, SearchIcon } from "lucide-react";
import { useMemo, useState } from "react";
import type { Project } from "~/api/types";
import { useT } from "~/i18n";
import { basename, samePath, tildePath } from "~/lib/format";
import { cn } from "~/lib/utils";
import { useStore } from "~/state/store";
import { ProjectMonogram } from "../ProjectMonogram";
import { composerControlClass } from "./OptionPicker";

const DAY = 86_400_000;

type PickerOption =
  | { kind: "quick"; key: string; label: string }
  | { kind: "project"; key: string; label: string; project: Project };

type PickerGroup = {
  value: string;
  label?: string;
  separator?: boolean;
  items: PickerOption[];
};

export function projectActivityAt(project: Project): number | null {
  return project.threadCount === 0 ? project.lastActivityAt : project.lastRootActivityAt;
}

/** Project folder for a new thread: "Quick chat" or a searchable workspace folder. */
export function ProjectPicker({
  projects,
  allProjects,
  value,
  home,
  activityDays,
  onChange,
  onAddFolder,
}: {
  projects: Project[];
  allProjects?: Project[];
  value: string | null;
  home: string | null | undefined;
  activityDays: number;
  onChange: (path: string | null) => void;
  onAddFolder: () => void;
}) {
  const t = useT();
  const [open, setOpen] = useState(false);
  const [query, setQuery] = useState("");
  const [openedAt, setOpenedAt] = useState(() => Date.now());
  const remoteClient = useStore((s) => s.app?.remoteClient ?? false);

  const current = useMemo(() => {
    if (!value) return undefined;
    return projects.find((project) => samePath(project.path, value)) ?? allProjects?.find((project) => samePath(project.path, value));
  }, [projects, allProjects, value]);

  const currentName = value ? (current?.name ?? (basename(value) || tildePath(value, home))) : t("composer.quickChat");
  const quickOption = useMemo<PickerOption>(() => ({ kind: "quick", key: "__quick__", label: t("composer.quickChat") }), [t]);
  const projectOptions = useMemo<PickerOption[]>(
    () => projects.map((project) => ({ kind: "project", key: project.path, label: project.name, project })),
    [projects],
  );

  const allGroups = useMemo<PickerGroup[]>(() => {
    const groups: PickerGroup[] = [{ value: "quick", items: [quickOption] }];
    if (projectOptions.length > 0) groups.push({ value: "projects", separator: true, items: projectOptions });
    return groups;
  }, [quickOption, projectOptions]);

  const filteredGroups = useMemo<PickerGroup[]>(() => {
    const terms = query.trim().toLowerCase().split(/\s+/).filter(Boolean);
    if (terms.length > 0) {
      const quickMatch = terms.every((term) => `${t("composer.quickChat")} quick scratch`.toLowerCase().includes(term));
      const matched = projectOptions.filter((option) => {
        if (option.kind !== "project") return false;
        const hay = `${option.project.name} ${option.project.path} ${tildePath(option.project.path, home)}`.toLowerCase();
        return terms.every((term) => hay.includes(term));
      });
      const groups: PickerGroup[] = [];
      if (quickMatch) groups.push({ value: "quick", items: [quickOption] });
      if (matched.length > 0) groups.push({ value: "projects", separator: quickMatch, items: matched });
      return groups;
    }

    const groups: PickerGroup[] = [{ value: "quick", items: [quickOption] }];
    if (projectOptions.length === 0) return groups;

    const cutoff = activityDays === 0 ? null : openedAt - activityDays * DAY;
    if (cutoff === null) {
      groups.push({ value: "projects", separator: true, items: projectOptions });
      return groups;
    }

    const recent: PickerOption[] = [];
    const older: PickerOption[] = [];
    for (const option of projectOptions) {
      if (option.kind !== "project") continue;
      const { project } = option;
      const latest = projectActivityAt(project);
      const active =
        project.pinned ||
        (value !== null && samePath(project.path, value)) ||
        project.threadCount === 0 ||
        (latest !== null && latest >= cutoff);
      if (active) recent.push(option);
      else older.push(option);
    }

    if (recent.length > 0) groups.push({ value: "recent", separator: true, items: recent });
    if (older.length > 0) groups.push({ value: "older", separator: true, label: t("sidebar.olderProjects", { n: older.length }), items: older });
    return groups;
  }, [query, projectOptions, quickOption, activityDays, openedAt, value, home, t]);

  const selected = useMemo<PickerOption | null>(() => {
    if (value === null) return quickOption;
    return projectOptions.find((option) => option.kind === "project" && samePath(option.project.path, value)) ?? null;
  }, [value, quickOption, projectOptions]);

  return (
    <Combobox.Root<PickerOption>
      open={open}
      onOpenChange={(next) => {
        if (next) {
          setQuery("");
          setOpenedAt(Date.now());
        }
        setOpen(next);
      }}
      inputValue={query}
      onInputValueChange={setQuery}
      items={allGroups}
      filteredItems={filteredGroups}
      filter={null}
      autoHighlight={query.trim().length > 0}
      value={selected}
      itemToStringLabel={(option) => option.label}
      isItemEqualToValue={(a, b) =>
        a.kind === b.kind && (a.kind === "quick" || (b.kind === "project" && samePath(a.project.path, b.project.path)))
      }
      onValueChange={(option) => {
        if (!option) return;
        onChange(option.kind === "quick" ? null : option.project.path);
      }}
    >
      <Combobox.Trigger
        className={cn(composerControlClass, "min-w-0 max-w-full shrink font-normal text-muted-foreground")}
        aria-label={t("composer.project")}
      >
        {value ? (
          current && !current.exists ? (
            <FolderXIcon className="size-3.5 shrink-0 text-muted-foreground/70" />
          ) : (
            <ProjectMonogram name={currentName} className="size-3.5 shrink-0" />
          )
        ) : (
          <MessageSquareIcon />
        )}
        <span className={cn("min-w-0 truncate", value && "font-medium text-foreground/85 sm:max-w-[12rem] sm:shrink-0")}>
          {currentName}
        </span>
        {value ? (
          <span className="hidden min-w-0 truncate font-mono text-[11px] text-muted-foreground/70 sm:inline">
            {tildePath(value, home)}
          </span>
        ) : null}
        <ChevronDownIcon className="size-3 shrink-0 opacity-70" />
      </Combobox.Trigger>
      <Combobox.Portal>
        <Combobox.Positioner side="top" align="start" sideOffset={6} collisionPadding={8} className="z-[130]">
          <Combobox.Popup className="dropdown-glass flex max-h-[min(22rem,var(--available-height))] w-[min(24rem,calc(100vw-2rem))] origin-(--transform-origin) flex-col overflow-hidden rounded-lg shadow-[0_16px_40px_-18px_rgb(0_0_0/55%)] outline-none dark:shadow-[0_18px_44px_-18px_rgb(0_0_0/80%)] transition-[scale,opacity] duration-100 data-ending-style:scale-98 data-ending-style:opacity-0 data-starting-style:scale-98 data-starting-style:opacity-0">
            <div className="flex shrink-0 items-center gap-2 border-b border-border/70 px-3">
              <SearchIcon className="size-3.5 shrink-0 text-muted-foreground" />
              <Combobox.Input
                aria-label={t("sidebar.search")}
                placeholder={`${t("composer.project")}…`}
                className="h-9 min-w-0 flex-1 bg-transparent text-sm outline-none placeholder:text-placeholder"
              />
            </div>
            <Combobox.Empty className="text-center text-xs text-muted-foreground not-empty:px-3 not-empty:py-3">
              {t("composer.noProjects")}
            </Combobox.Empty>
            <Combobox.List className="min-h-0 flex-1 overflow-y-auto overscroll-contain p-1 empty:hidden">
              {(group: PickerGroup) => (
                <Combobox.Group key={group.value} items={group.items}>
                  {group.separator ? <Combobox.Separator className="my-1 h-px bg-border/70" /> : null}
                  {group.label ? (
                    <Combobox.GroupLabel className="px-2 pt-1.5 pb-1 text-xs font-medium text-muted-foreground">
                      {group.label}
                    </Combobox.GroupLabel>
                  ) : null}
                  <Combobox.Collection>
                    {(option: PickerOption) => (
                      <Combobox.Item
                        key={option.key}
                        value={option}
                        title={option.kind === "project" ? option.project.path : undefined}
                        className="flex w-full min-w-0 cursor-pointer select-none items-center gap-2.5 rounded-sm px-2 py-1.5 text-left text-sm outline-none data-highlighted:bg-accent data-highlighted:text-accent-foreground"
                      >
                        {option.kind === "quick" ? (
                          <>
                            <MessageSquareIcon className="size-4 shrink-0 text-muted-foreground" />
                            <span className="min-w-0 flex-1 truncate">{option.label}</span>
                          </>
                        ) : (
                          <>
                            <ProjectMonogram name={option.project.name} className="size-4 shrink-0" />
                            <span className="flex min-w-0 flex-1 flex-col">
                              <span className="truncate font-medium text-foreground">{option.project.name}</span>
                              <span className="truncate font-mono text-[11px] text-muted-foreground">{tildePath(option.project.path, home)}</span>
                            </span>
                            {option.project.pinned ? <PinIcon className="size-3 shrink-0 text-muted-foreground/60" aria-label={t("sidebar.pin")} /> : null}
                          </>
                        )}
                        <Combobox.ItemIndicator className="shrink-0">
                          <CheckIcon className="size-3.5" />
                        </Combobox.ItemIndicator>
                      </Combobox.Item>
                    )}
                  </Combobox.Collection>
                </Combobox.Group>
              )}
            </Combobox.List>
            <div className="shrink-0 border-t border-border/70 p-1">
              <button
                type="button"
                disabled={remoteClient}
                onClick={() => {
                  setOpen(false);
                  onAddFolder();
                }}
                className="flex w-full cursor-pointer items-center gap-2 rounded-sm px-2 py-1.5 text-left text-sm outline-none hover:bg-accent focus-visible:bg-accent disabled:cursor-default disabled:opacity-60 disabled:hover:bg-transparent"
              >
                <FolderPlusIcon className="size-4 shrink-0 text-muted-foreground" />
                <span className="flex min-w-0 flex-col">
                  <span>{t("composer.addFolder")}</span>
                  {remoteClient ? <span className="text-xs text-muted-foreground">{t("remote.addFolderLocal")}</span> : null}
                </span>
              </button>
            </div>
          </Combobox.Popup>
        </Combobox.Positioner>
      </Combobox.Portal>
    </Combobox.Root>
  );
}
