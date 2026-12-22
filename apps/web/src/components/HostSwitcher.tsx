import { ChevronDownIcon, MonitorIcon, ServerIcon, SettingsIcon } from "lucide-react";
import { useState } from "react";
import { client } from "~/api/client";
import { hostId } from "~/api/hosts";
import { useT } from "~/i18n";
import { openHostWindow } from "~/lib/desktopChrome";
import { cn } from "~/lib/utils";
import { activityOf, useHostName, useHosts } from "~/state/hosts";
import { actions, switchHost, useRemoteDevice, useStore } from "~/state/store";
import { errorMessage, toast } from "~/state/toast";
import { Button } from "./ui/button";
import { Menu, MenuPopup, MenuRadioGroup, MenuRadioItem, MenuSeparator, MenuItem, MenuTrigger } from "./ui/overlay";
import { Badge, Input } from "./ui/primitives";

/** Whether this window can show more than one machine. Nothing about hosts appears before that. */
export function useHasHosts() {
  const remote = useRemoteDevice();
  return useHosts((s) => s.hosts.length > 0) && !remote || hostId !== null;
}

function Waiting({ id }: { id: string | null }) {
  const t = useT();
  const { connection, awaiting, unread } = useHosts((s) => activityOf(s.activity, id));
  const count = awaiting + unread;
  if (id !== null && connection === "closed") return <span className="text-xs text-muted-foreground">{t("host.offline")}</span>;
  if (count === 0) return null;
  return <Badge variant={awaiting > 0 ? "warning" : "info"} aria-label={t("host.waiting", { n: count })}>{count}</Badge>;
}

/** Names the machine whose threads are shown, and changes it. */
export function HostSwitcher({ className }: { className?: string }) {
  const t = useT();
  const hosts = useHosts((s) => s.hosts);
  const name = useHostName();
  const current = hostId === null ? t("host.thisComputer") : (name ?? "…");
  const others = useHosts((s) => Object.values(s.activity).reduce((sum, host) => sum + host.awaiting + host.unread, 0));
  const urgent = useHosts((s) => Object.values(s.activity).some((host) => host.awaiting > 0));
  return (
    <Menu>
      <MenuTrigger
        aria-label={`${t("host.switch")}: ${current}`}
        className={cn(
          "inline-flex h-7 min-w-0 cursor-pointer items-center gap-1.5 rounded-(--control-radius) px-1.5 text-sm font-medium tracking-tight outline-none transition-colors hover:bg-sidebar-row-hover focus-visible:ring-2 focus-visible:ring-inset focus-visible:ring-ring data-popup-open:bg-sidebar-row-active",
          className,
        )}
      >
        <span className="min-w-0 truncate" title={current}>{current}</span>
        <ChevronDownIcon className="size-3.5 shrink-0 text-sidebar-muted-foreground" />
        {others > 0 ? (
          <span role="status" aria-label={t("host.waiting", { n: others })} className={cn("size-1.5 shrink-0 rounded-full", urgent ? "bg-warning" : "bg-info")} />
        ) : null}
      </MenuTrigger>
      <MenuPopup align="start" className="w-64">
        <MenuRadioGroup value={hostId ?? ""} onValueChange={(value) => void switchHost(String(value) || null)}>
          <MenuRadioItem value="">
            <MonitorIcon />
            <span className="min-w-0 flex-1 truncate">{t("host.thisComputer")}</span>
            {hostId !== null ? <Waiting id={null} /> : null}
          </MenuRadioItem>
          {hosts.map((host) => (
            <MenuRadioItem key={host.id} value={host.id} title={host.address}>
              <ServerIcon />
              <span className="min-w-0 flex-1 truncate">{host.name}</span>
              {host.id !== hostId ? <Waiting id={host.id} /> : null}
            </MenuRadioItem>
          ))}
        </MenuRadioGroup>
        <MenuSeparator />
        <MenuItem onClick={() => actions.navigate({ view: "settings", section: "remote" })}>
          <SettingsIcon />
          {t("host.manage")}
        </MenuItem>
      </MenuPopup>
    </Menu>
  );
}

/** Says that what is next to it happens on another machine. Renders nothing on this computer. */
export function HostTag({ className }: { className?: string }) {
  const name = useHostName();
  if (hostId === null || !name) return null;
  return (
    <span title={name} className={cn("inline-flex h-6 min-w-0 max-w-40 shrink items-center gap-1 rounded-md bg-info/10 px-1.5 text-xs font-medium text-info-foreground", className)}>
      <ServerIcon className="size-3 shrink-0" />
      <span className="truncate">{name}</span>
    </span>
  );
}

/** What to do about a host that answered but would not let this computer in. */
export function HostProblem() {
  const t = useT();
  const check = useHosts((s) => s.check);
  const host = useHosts((s) => s.hosts.find((entry) => entry.id === hostId));
  const local = useStore((s) => s.device?.version ?? "");
  const [code, setCode] = useState("");
  const [busy, setBusy] = useState(false);
  if (!check || !host) return null;
  const unpaired = check.state === "unpaired";
  const pair = async () => {
    setBusy(true);
    try {
      await client().request("hosts.add", { address: host.address, code: code.trim() });
      location.reload();
    } catch (error) {
      toast.error(errorMessage(error));
      setBusy(false);
    }
  };
  return (
    <div className="flex min-h-0 flex-1 items-center justify-center overflow-y-auto px-(--workspace-gutter) py-10">
      <form
        className="flex w-full max-w-md flex-col gap-4 rounded-2xl border bg-card/80 p-6 shadow-composer"
        onSubmit={(event) => {
          event.preventDefault();
          if (unpaired && code.trim() && !busy) void pair();
        }}
      >
        <div className="flex flex-col gap-1.5">
          <h1 className="text-lg font-semibold">
            {unpaired ? t("host.unpairedTitle", { host: host.name }) : t("host.incompatibleTitle", { host: host.name, version: check.version ?? "?" })}
          </h1>
          <p className="text-pretty text-sm text-muted-foreground">
            {unpaired ? t("host.unpairedBody") : t("host.incompatibleBody", { local })}
          </p>
        </div>
        {unpaired ? (
          <Input
            autoFocus
            aria-label={t("settings.hostCode")}
            placeholder={t("settings.hostCode")}
            autoCapitalize="none"
            autoComplete="off"
            spellCheck={false}
            value={code}
            disabled={busy}
            onChange={(event) => setCode(event.target.value)}
          />
        ) : null}
        <div className="flex flex-wrap justify-end gap-2">
          <Button type="button" variant="ghost" onClick={() => void switchHost(null)}>{t("host.back")}</Button>
          {unpaired ? (
            <Button type="submit" disabled={!code.trim() || busy}>{t("settings.connectHost")}</Button>
          ) : (
            <Button type="button" onClick={() => void openHostWindow(host.address).catch((error) => toast.error(errorMessage(error)))}>
              {t("host.openOwn")}
            </Button>
          )}
        </div>
      </form>
    </div>
  );
}

