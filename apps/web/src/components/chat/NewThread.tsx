import { ChevronDownIcon, FolderGit2Icon, FolderXIcon, KeyRoundIcon, RefreshCwIcon, SettingsIcon, SlidersHorizontalIcon } from "lucide-react";
import { useEffect, useMemo, useRef, useState } from "react";
import { client } from "~/api/client";
import type { AgentInfo, ConfigOption, SlashCommand, WorktreeInfo } from "~/api/types";
import { useT } from "~/i18n";
import { basename, samePath, shortVersion, tildePath } from "~/lib/format";
import { cn } from "~/lib/utils";
import { getPrefs, rememberAgentOption, resolveSavedAgentOptions, savePrefs, usePrefs } from "~/state/prefs";
import { actions, newDraftKey, useStore, shownOutgoing } from "~/state/store";
import { errorMessage, toast } from "~/state/toast";
import { AgentIcon } from "../AgentIcon";
import { HostTag } from "../HostSwitcher";
import { ProjectMonogram } from "../ProjectMonogram";
import { SignInMethods } from "../SignIn";
import { FolderBrowser } from "../FolderBrowser";
import { MobileSidebarButton, useSidebarCollapsed } from "../Shell";
import { isQuickChatFolder, isScratchOrTempPath } from "~/lib/quickChats";
import { Menu, MenuGroupLabel, MenuItem, MenuPopup, MenuRadioGroup, MenuRadioItem, MenuSeparator, MenuTrigger } from "../ui/overlay";
import { Spinner } from "../ui/primitives";
import { useHeaderChromeClass, useIntegratedTitleBar, useWindowDragProps } from "../WindowChrome";
import { Composer } from "./Composer";
import { OutgoingMessage } from "./OutgoingMessage";
import { ProjectPicker, projectActivityAt } from "./ProjectPicker";
import { composerControlClass } from "./OptionPicker";


function usable(agent: AgentInfo) {
  return agent.installed && !agent.error;
}

export function NewThread({ projectPath, agentId: routeAgent }: { projectPath: string | null; agentId: string | null }) {
  const t = useT();
  const agents = useStore((s) => s.agents);
  const agentsLoading = useStore((s) => s.agentsLoading);
  const settings = useStore((s) => s.settings);
  const projects = useStore((s) => s.projects);
  const home = useStore((s) => s.app?.homeDir);
  const app = useStore((s) => s.app);
  const [agentId, setAgentId] = useState<string | null>(routeAgent ?? getPrefs().lastAgent ?? null);
  const isEnabled = (id: string) => settings?.agents[id]?.enabled !== false;
  const enabledInstalled = agents.filter((a) => isEnabled(a.id) && a.installed);
  const pickerAgents = enabledInstalled.length > 0 ? enabledInstalled : agents.filter((a) => isEnabled(a.id));
  const [baseOptions, setBaseOptions] = useState<ConfigOption[]>([]);
  const [commands, setCommands] = useState<SlashCommand[]>([]);
  const [overrides, setOverrides] = useState<Record<string, string>>({});
  const [defaults, setDefaults] = useState<Record<string, string>>({});
  const [needsSession, setNeedsSession] = useState(false);
  const [optionsError, setOptionsError] = useState<string | null>(null);
  const [optionsAttempt, setOptionsAttempt] = useState(0);
  const [loadingOptions, setLoadingOptions] = useState(false);
  const [optionsReadyFor, setOptionsReadyFor] = useState<string | null>(null);
  const [defaultModelAcceptedFor, setDefaultModelAcceptedFor] = useState<string | null>(null);
  const [browsing, setBrowsing] = useState(false);
  const bypassMemoryScope = usePrefs((s) => s.bypassMemoryScope);
  const activityDays = usePrefs((s) => s.sidebarActivityDays);
  const reqSeqRef = useRef(0);

  const selectCwd = (next: string | null) => {
    actions.retargetNewDraft(projectPath, next);
    actions.navigate({ view: "new", projectPath: next, agentId: routeAgent }, true);
  };
  useEffect(() => {
    if (routeAgent) setAgentId(routeAgent);
  }, [routeAgent]);

  const agent =
    agents.find((a) => a.id === agentId && isEnabled(a.id) && usable(a)) ??
    agents.find((a) => isEnabled(a.id) && usable(a) && a.auth.state !== "required") ??
    agents.find((a) => isEnabled(a.id) && usable(a)) ??
    agents.find((a) => a.id === agentId && usable(a)) ??
    agents.find((a) => usable(a) && a.auth.state !== "required") ??
    agents.find(usable);
  const canPrepare = agent && (agent.kind !== "acp" || agent.capabilities.sessionManagement.delete);
  const optionsRevision = useStore((s) => (agent ? (s.optionsRevision[agent.id] ?? 0) : 0));
  const visibleProjects = useMemo(() => {
    return projects
      .filter((p) => p.exists && !p.hidden && !isScratchOrTempPath(p.path) && !isQuickChatFolder(p.path, projects, app))
      .sort((a, b) => {
        const pinnedDiff = Number(b.pinned) - Number(a.pinned);
        if (pinnedDiff !== 0) return pinnedDiff;
        const activityDiff = (projectActivityAt(b) ?? 0) - (projectActivityAt(a) ?? 0);
        if (activityDiff !== 0) return activityDiff;
        return a.name.localeCompare(b.name, undefined, { sensitivity: "base" }) || a.path.localeCompare(b.path);
      });
  }, [projects, app]);
  const selectedProject = useMemo(
    () => (projectPath ? projects.find((p) => samePath(p.path, projectPath)) : undefined),
    [projectPath, projects],
  );
  const effectiveCwd = selectedProject?.path ?? projectPath;
  const draftKey = newDraftKey(effectiveCwd);
  const missingFolder = !!selectedProject && !selectedProject.exists;
  const selectedName = effectiveCwd ? (selectedProject?.name ?? (basename(effectiveCwd) || tildePath(effectiveCwd, home))) : null;
  const duplicateProjectName = useMemo(
    () => !!selectedName && visibleProjects.filter((p) => p.name.toLowerCase() === selectedName.toLowerCase()).length > 1,
    [selectedName, visibleProjects],
  );
  const optionContext = JSON.stringify([agent?.id, agent?.version, effectiveCwd]);
  const realProjectCwd = effectiveCwd && !isScratchOrTempPath(effectiveCwd) && !isQuickChatFolder(effectiveCwd, projects, app) ? effectiveCwd : null;
  const worktreeCwd = effectiveCwd && !missingFolder && !isQuickChatFolder(effectiveCwd, projects, app) ? effectiveCwd : null;
  const worktreesResult = useStore((s) => {
    if (!worktreeCwd) return undefined;
    const direct = s.worktrees[worktreeCwd];
    if (direct) return direct;
    return Object.values(s.worktrees).find((result) => result.worktrees.some((wt) => samePath(wt.path, worktreeCwd)));
  });

  // Git keeps listing a worktree whose folder was deleted. Older hosts do not report `exists`.
  const worktrees = worktreesResult?.worktrees.filter((wt) => wt.exists !== false) ?? [];

  useEffect(() => {
    if (worktreeCwd) void actions.refreshWorktrees(worktreeCwd);
  }, [worktreeCwd]);

  const hydrateLoadedOptions = (
    targetAgentId: string,
    targetCwd: string | null,
    targetRealCwd: string | null,
    result: { options: ConfigOption[]; commands: SlashCommand[]; needsSession?: boolean },
    seq: number,
    prepareModel = false,
  ) => {
    setBaseOptions(result.options);
    const baseDefaults = Object.fromEntries(result.options.map((option) => [option.id, option.currentValue]));
    setDefaults(baseDefaults);
    setCommands(result.commands);
    setNeedsSession(!!result.needsSession);
    const saved = resolveSavedAgentOptions(targetAgentId, targetRealCwd, result.options, bypassMemoryScope);
    setOverrides(saved);

    const modelOption = result.options.find((option) => option.category === "model");
    const savedModel = modelOption ? saved[modelOption.id] : undefined;
    if (!modelOption || !savedModel || savedModel === modelOption.currentValue) return;

    return client()
      .request("agents.options", {
        agentId: targetAgentId,
        ...(targetCwd ? { cwd: targetCwd } : {}),
        selected: { [modelOption.id]: savedModel },
        ...(prepareModel ? { prepare: true } : {}),
      })
      .then((modelResult) => {
        if (reqSeqRef.current !== seq) return;
        if (modelResult.needsSession) {
          setNeedsSession(true);
          setBaseOptions((current) => {
            const options = new Map(current.filter((option) => option.category !== "thought_level").map((option) => [option.id, option]));
            for (const option of modelResult.options) {
              if (option.category !== "model") options.set(option.id, option);
            }
            return [...options.values()];
          });
          return;
        }
        const selectedModel = modelResult.options.find((option) => option.category === "model");
        if (selectedModel?.currentValue !== savedModel) {
          setBaseOptions(modelResult.options);
          setDefaults(Object.fromEntries(modelResult.options.map((option) => [option.id, option.currentValue])));
          const available = resolveSavedAgentOptions(targetAgentId, targetRealCwd, modelResult.options, bypassMemoryScope);
          if (selectedModel) delete available[selectedModel.id];
          for (const option of modelResult.options) {
            if (option.category === "thought_level") delete available[option.id];
          }
          setOverrides(available);
          return;
        }
        setBaseOptions(modelResult.options);
        setDefaults((current) => {
          const nextDefaults = { ...current };
          for (const option of modelResult.options) {
            if (option.category !== "model") nextDefaults[option.id] = option.currentValue;
          }
          return nextDefaults;
        });
        const mergedSaved = resolveSavedAgentOptions(targetAgentId, targetRealCwd, modelResult.options, bypassMemoryScope);
        setOverrides((current) => {
          const updated = { ...current };
          for (const option of modelResult.options.filter((option) => option.category === "thought_level")) {
            delete updated[option.id];
            const value = mergedSaved[option.id];
            if (value) updated[option.id] = value;
          }
          return updated;
        });
      })
      .catch((error) => {
        if (reqSeqRef.current !== seq) return;
        setOptionsError(errorMessage(error));
      });
  };

  useEffect(() => {
    const seq = ++reqSeqRef.current;
    setOptionsError(null);
    if (!agent || agent.auth.state === "required" || missingFolder) {
      setBaseOptions([]);
      setDefaults({});
      setCommands([]);
      setOverrides({});
      setNeedsSession(false);
      setLoadingOptions(false);
      return;
    }
    setLoadingOptions(true);
    setBaseOptions([]);
    setDefaults({});
    setCommands([]);
    setNeedsSession(false);
    setOverrides({});
    client()
      .request("agents.options", { agentId: agent.id, ...(effectiveCwd ? { cwd: effectiveCwd } : {}) })
      .then((result) => {
        if (reqSeqRef.current !== seq) return;
        return hydrateLoadedOptions(agent.id, effectiveCwd, realProjectCwd, result, seq);
      })
      .catch((error) => {
        if (reqSeqRef.current === seq) setOptionsError(errorMessage(error));
      })
      .finally(() => {
        if (reqSeqRef.current === seq) {
          setOptionsReadyFor(optionContext);
          setLoadingOptions(false);
        }
      });
  }, [agent?.id, agent?.auth.state, agent?.version, effectiveCwd, realProjectCwd, bypassMemoryScope, missingFolder, optionsAttempt, optionsRevision]);

  const options = useMemo(
    () =>
      baseOptions.map((option) => {
        const value = overrides[option.id];
        return value && option.choices.some((choice) => choice.value === value) ? { ...option, currentValue: value } : option;
      }),
    [baseOptions, overrides],
  );
  const model = options.find((option) => option.category === "model");
  const modelMemory = agent && getPrefs().agentOptions?.[agent.id];
  const savedModel = modelMemory && (modelMemory.model ?? modelMemory.options?.[model?.id ?? "model"]);
  const missingModel = !!savedModel && model?.currentValue !== savedModel && defaultModelAcceptedFor !== optionContext;

  const missingModelMessage = model && savedModel && !model.choices.some((choice) => choice.value === savedModel)
    ? t("composer.modelWithdrawn", { agent: agent?.name ?? "" })
    : t("composer.modelUnavailable");

  const prepareOptions = () => {
    if (!agent) return;
    const seq = ++reqSeqRef.current;
    setLoadingOptions(true);
    client()
      .request("agents.options", { agentId: agent.id, ...(effectiveCwd ? { cwd: effectiveCwd } : {}), prepare: true })
      .then((result) => {
        if (reqSeqRef.current !== seq) return;
        setOptionsError(null);
        return hydrateLoadedOptions(agent.id, effectiveCwd, realProjectCwd, result, seq, true);
      })
      .catch((error) => toast.error(errorMessage(error)))
      .finally(() => {
        if (reqSeqRef.current === seq) setLoadingOptions(false);
      });
  };

  const changeOption = (optionId: string, value: string) => {
    const changed = baseOptions.find((option) => option.id === optionId);
    if (!agent || !changed) return;
    if (changed.category !== "model") {
      setOverrides((current) => ({ ...current, [optionId]: value }));
      rememberAgentOption(agent.id, realProjectCwd, changed, value, defaults[optionId], model?.currentValue, bypassMemoryScope);
      return;
    }
    const seq = ++reqSeqRef.current;
    setLoadingOptions(true);
    client()
      .request("agents.options", {
        agentId: agent.id,
        ...(effectiveCwd ? { cwd: effectiveCwd } : {}),
        selected: { [optionId]: value },
        ...(canPrepare ? { prepare: true } : {}),
      })
      .then((result) => {
        if (reqSeqRef.current !== seq) return;
        if (!canPrepare && result.needsSession) {
          setDefaultModelAcceptedFor(null);
          setNeedsSession(true);
          setBaseOptions((options) => options.filter((option) => option.category !== "thought_level"));
          setOverrides((current) => {
            const next = { ...current, [optionId]: value };
            for (const option of baseOptions) if (option.category === "thought_level") delete next[option.id];
            return next;
          });
          rememberAgentOption(agent.id, realProjectCwd, changed, value, defaults[optionId], value, bypassMemoryScope);
          return;
        }
        const applied = result.options.find((option) => option.id === optionId);
        if (result.needsSession || !applied) throw new Error(t("composer.modelUnavailable"));
        if (applied.currentValue !== value) {
          toast.error(t("composer.modelWithdrawn", { agent: agent.name }));
          return hydrateLoadedOptions(agent.id, effectiveCwd, realProjectCwd, result, seq);
        }
        setDefaultModelAcceptedFor(null);
        rememberAgentOption(agent.id, realProjectCwd, changed, value, defaults[optionId], value, bypassMemoryScope);
        setBaseOptions(result.options);
        setCommands(result.commands);
        setNeedsSession(false);
        setDefaults((current) => {
          const nextDefaults = { ...current };
          for (const option of result.options) {
            if (option.category !== "model" || !(option.id in nextDefaults)) nextDefaults[option.id] = option.currentValue;
          }
          return nextDefaults;
        });
        const rememberedForModel = resolveSavedAgentOptions(agent.id, realProjectCwd, result.options, bypassMemoryScope);
        setOverrides((current) => {
          const kept: Record<string, string> = {};
          for (const [id, chosen] of Object.entries(current)) {
            const option = result.options.find((o) => o.id === id);
            if (option?.choices.some((choice) => choice.value === chosen)) kept[id] = chosen;
          }
          for (const option of result.options) {
            if (option.category === "thought_level") {
              const savedLevel = rememberedForModel[option.id];
              if (savedLevel) kept[option.id] = savedLevel;
              else delete kept[option.id];
            }
          }
          kept[optionId] = value;
          return kept;
        });
      })
      .catch((error) => {
        if (reqSeqRef.current === seq) toast.error(errorMessage(error));
      })
      .finally(() => {
        if (reqSeqRef.current === seq) setLoadingOptions(false);
      });
  };

  const chooseProject = async (path: string) => {
    try {
      const added = await actions.addProject(path);
      selectCwd(added.path);
    } catch (error) {
      toast.error(errorMessage(error));
    }
  };

  const needsSignIn = agent?.auth.state === "required";
  const remoteClient = useStore((s) => s.app?.remoteClient ?? false);
  const unknownFolder = remoteClient && !!effectiveCwd && !selectedProject;
  const sendBlocked = needsSignIn ? t("composer.needsSignIn")
    : unknownFolder ? t("remote.knownProject")
      : missingFolder ? t("sidebar.missing")
        : loadingOptions || optionsReadyFor !== optionContext ? t("common.loading")
          : missingModel ? missingModelMessage : null;
  const agentName = agent?.name ?? "";
  const outgoing = useStore((s) => shownOutgoing(s, draftKey));
  const sidebarCollapsed = useSidebarCollapsed();
  const integratedTitleBar = useIntegratedTitleBar();
  const drag = useWindowDragProps();
  const chromeClass = useHeaderChromeClass("main-full");

  return (
    <div className="flex min-h-0 min-w-0 flex-1 flex-col">
      <header
        {...drag}
        className={cn("flex h-(--workspace-topbar-height) shrink-0 items-center gap-2 px-(--workspace-gutter)", !sidebarCollapsed && !integratedTitleBar && "md:hidden", chromeClass)}
      >
        <MobileSidebarButton />
      </header>
      <div className={cn("flex min-h-0 flex-1 flex-col justify-center overflow-y-auto px-(--workspace-gutter) pb-[calc(1rem+env(safe-area-inset-bottom))] max-sm:justify-end", outgoing && "justify-end")}>
        {outgoing ? (
          <div className="mx-auto min-h-0 w-full max-w-(--chat-content-max-width) flex-1 overflow-y-auto px-(--workspace-gutter) pt-4 pb-8">
            <OutgoingMessage key={outgoing.id} message={outgoing} agentName={agentName} />
          </div>
        ) : null}
        <div className={cn("mx-auto mb-6 w-full max-w-(--chat-content-max-width) text-center max-sm:mb-4 max-sm:text-left", outgoing && "hidden")}>
          {effectiveCwd && selectedName ? (
            <>
              <h1
                title={tildePath(effectiveCwd, home)}
                className="inline-flex max-w-full items-center justify-center gap-2.5 text-2xl font-semibold tracking-tight text-foreground max-sm:justify-start max-sm:text-xl"
              >
                {selectedProject && !selectedProject.exists ? (
                  <FolderXIcon className="size-7 shrink-0 text-muted-foreground/70 max-sm:size-6" />
                ) : (
                  <ProjectMonogram name={selectedName} className="size-7 shrink-0 max-sm:size-6" />
                )}
                <span className="min-w-0 truncate">{selectedName}</span>
              </h1>
              {duplicateProjectName ? (
                <p className="mt-1 truncate font-mono text-xs text-muted-foreground/75">{tildePath(effectiveCwd, home)}</p>
              ) : null}
            </>
          ) : (
            <h1 className="text-2xl font-semibold tracking-tight text-foreground max-sm:text-xl">{t("new.title")}</h1>
          )}
        </div>
        {needsSignIn && agent ? <SignInCard key={agent.id} agent={agent} /> : null}
        <Composer
          key={draftKey}
          draftKey={draftKey}
          agentName={agentName}
          cwd={effectiveCwd}
          options={options}
          defaultOptions={defaults}
          commands={commands}
          onOptionChange={changeOption}
          onSubmit={async (content) => {
            if (!agent) return;
            const changed: Record<string, string> = {};
            for (const [id, value] of Object.entries(overrides)) {
              const option = options.find((o) => o.id === id);
              if (option?.currentValue === value && value !== defaults[id]) changed[id] = value;
            }
            savePrefs({ lastAgent: agent.id, ...(realProjectCwd ? { lastProject: realProjectCwd } : {}) });
            await actions.start(agent.id, effectiveCwd ?? "", content, changed);
          }}
          imageInput={agent?.capabilities.imageInput ?? false}
          agent={agent}
          readOnly={!agent}
          sendBlocked={sendBlocked}
          placeholder={t("composer.placeholderNew", { agent: agentName || t("composer.agent") })}
          autoFocus
          leading={
            <>
              <AgentPicker
                agents={pickerAgents.length > 0 ? pickerAgents : agents}
                current={agent}
                loading={agentsLoading}
                onChange={setAgentId}
                onRefresh={!loadingOptions && !needsSignIn && !missingFolder && !needsSession && canPrepare ? prepareOptions : undefined}
              />
              {loadingOptions ? <Spinner className="mx-1.5 size-3.5 text-muted-foreground" /> : null}
              {optionsError && !loadingOptions && agent ? (
                <button
                  type="button"
                  title={optionsError}
                  onClick={() => setOptionsAttempt((attempt) => attempt + 1)}
                  className={cn(composerControlClass, "text-destructive-foreground")}
                >
                  <RefreshCwIcon />
                  <span>{t("composer.optionsFailed")}</span>
                </button>
              ) : null}
              {needsSession && !loadingOptions && agent && !canPrepare ? (
                <span className="text-xs text-muted-foreground">{t("composer.optionsAfterSend")}</span>
              ) : null}
              {needsSession && !loadingOptions && canPrepare ? (
                <button
                  type="button"
                  onClick={prepareOptions}
                  className={composerControlClass}
                >
                  <SlidersHorizontalIcon />
                  <span>{t("composer.loadOptions")}</span>
                </button>
              ) : null}
              {missingModel && !loadingOptions && !needsSignIn ? (
                <button
                  type="button"
                  title={missingModelMessage}
                  onClick={() => setDefaultModelAcceptedFor(optionContext)}
                  className={composerControlClass}
                >
                  {t("composer.useDefaultModel")}
                </button>
              ) : null}
            </>
          }
          below={
            <div className="flex min-w-0 flex-wrap items-center gap-1">
              <HostTag />
              <ProjectPicker
                projects={visibleProjects}
                allProjects={projects}
                value={effectiveCwd}
                home={home}
                activityDays={activityDays}
                onChange={selectCwd}
                onAddFolder={() => setBrowsing(true)}
              />
              {effectiveCwd && !missingFolder && worktrees.length > 1 ? (
                <WorktreePicker list={worktrees} cwd={effectiveCwd} home={home} onChange={selectCwd} />
              ) : null}
            </div>
          }
        />
      </div>
      <FolderBrowser open={browsing} onOpenChange={setBrowsing} onChoose={(path) => void chooseProject(path)} />
    </div>
  );
}

function AgentPicker({
  agents,
  current,
  loading,
  onRefresh,
  onChange,
}: {
  agents: AgentInfo[];
  current: AgentInfo | undefined;
  onRefresh?: () => void;
  loading: boolean;
  onChange: (id: string) => void;
}) {
  const t = useT();
  return (
    <Menu>
      <MenuTrigger
        className={cn(composerControlClass, "max-w-[min(8rem,31vw)] max-[360px]:max-w-[28vw] max-sm:gap-1 max-sm:px-1 sm:max-w-[11rem]")}
        aria-label={t("composer.agent")}
        title={current?.name}
      >
        {current ? <AgentIcon agentId={current.id} className="size-4 shrink-0" /> : loading ? <Spinner className="size-3.5 shrink-0" /> : null}
        <span className="min-w-0 truncate">{current?.name ?? (loading ? t("composer.detectingAgents") : t("composer.agent"))}</span>
        <ChevronDownIcon className="-me-1 size-3 opacity-70 max-[360px]:hidden" />
      </MenuTrigger>
      <MenuPopup side="top" align="start" className="w-72">
        <MenuGroupLabel>{t("composer.agent")}</MenuGroupLabel>
        {agents.length === 0 ? (
          <div className="flex items-center gap-2 px-2.5 py-2 text-xs text-muted-foreground">
            {loading ? <Spinner className="size-3.5 shrink-0" /> : null}
            <span>{t(loading ? "composer.detectingAgents" : "composer.noAgentsFound")}</span>
          </div>
        ) : (
          <MenuRadioGroup value={current?.id ?? ""} onValueChange={(value) => onChange(String(value))}>
            {agents.map((agent) => {
              const unavailable = !agent.installed || !!agent.error;
              return (
                <MenuRadioItem key={agent.id} value={agent.id} disabled={unavailable} className="items-start py-1.5">
                  <AgentIcon agentId={agent.id} className="mt-0.5" />
                  <span className="flex min-w-0 flex-col">
                    <span className="flex items-center gap-1.5">
                      <span className="truncate">{agent.name}</span>
                      {agent.version ? <span className="truncate text-xs text-muted-foreground tabular-nums" title={agent.version}>{shortVersion(agent.version)}</span> : null}
                    </span>
                    {unavailable ? (
                      <span className="line-clamp-2 text-xs text-muted-foreground">{agent.error ?? t("composer.unavailable")}</span>
                    ) : agent.auth.state === "required" ? (
                      <span className="inline-flex items-center gap-1 text-xs text-warning-foreground">
                        <KeyRoundIcon className="size-3" />
                        {t("composer.needsSignIn")}
                      </span>
                    ) : agent.auth.provider ? (
                      <span className="truncate text-xs text-muted-foreground">
                        {t("settings.via", { provider: agent.auth.provider })}
                        {agent.auth.endpoint ? <span className="font-mono text-[11px]"> · {agent.auth.endpoint}</span> : null}
                      </span>
                    ) : agent.auth.account ? (
                      <span className="text-xs text-muted-foreground">{agent.auth.account}</span>
                    ) : null}
                  </span>
                </MenuRadioItem>
              );
            })}
          </MenuRadioGroup>
        )}
        <MenuSeparator />
        {onRefresh ? <MenuItem onClick={onRefresh}><RefreshCwIcon />{t("composer.refreshOptions")}</MenuItem> : null}
        <MenuItem
          disabled={loading}
          onClick={() => {
            void actions.refreshAgents().catch((error) => toast.error(errorMessage(error)));
          }}
        >
          {loading ? <Spinner className="size-3.5" /> : <RefreshCwIcon />}
          {t("settings.refreshAgents")}
        </MenuItem>
        <MenuItem onClick={() => actions.navigate({ view: "settings", section: "agents" })}>
          <SettingsIcon />
          {t("composer.manageAgents")}
        </MenuItem>
      </MenuPopup>
    </Menu>
  );
}

function WorktreePicker({
  list,
  cwd,
  home,
  onChange,
}: {
  list: WorktreeInfo[];
  cwd: string;
  home: string | undefined;
  onChange: (path: string) => void;
}) {
  const t = useT();
  const current = list.find((wt) => samePath(wt.path, cwd)) ?? list.find((wt) => wt.isCurrent);
  const label = (wt: WorktreeInfo) => wt.branch ?? (wt.detached && wt.head ? wt.head.slice(0, 7) : basename(wt.path));
  return (
    <Menu>
      <MenuTrigger className={cn(composerControlClass, "min-w-0 max-w-[12rem] shrink")} aria-label={t("worktree.switch")}>
        <FolderGit2Icon className="shrink-0" />
        <span className="min-w-0 truncate">{current ? label(current) : t("worktree.badge")}</span>
        {current && !current.isMain ? <span className="shrink-0 text-2xs text-muted-foreground">{t("worktree.badge")}</span> : null}
        <ChevronDownIcon className="-me-1 size-3 opacity-70" />
      </MenuTrigger>
      <MenuPopup side="top" align="start" className="w-80">
        <MenuGroupLabel>{t("worktree.switch")}</MenuGroupLabel>
        <MenuRadioGroup
          value={current?.path ?? ""}
          onValueChange={(value) => {
            const path = String(value);
            if (path && !samePath(path, cwd)) onChange(path);
          }}
        >
          {list.map((wt) => (
            <MenuRadioItem key={wt.path} value={wt.path} className="items-start py-1.5">
              <span className="flex min-w-0 flex-col">
                <span className="flex items-center gap-1.5">
                  <span className="truncate font-mono text-xs">{label(wt)}</span>
                  {wt.isMain ? <span className="shrink-0 text-2xs text-muted-foreground">{t("worktree.main")}</span> : null}
                  {wt.detached ? <span className="shrink-0 text-2xs text-muted-foreground">{t("worktree.detached")}</span> : null}
                </span>
                <span className="truncate font-mono text-[11px] text-muted-foreground" title={wt.path}>
                  {tildePath(wt.path, home)}
                </span>
              </span>
            </MenuRadioItem>
          ))}
        </MenuRadioGroup>
      </MenuPopup>
    </Menu>
  );
}

export function SignInCard({ agent, onDone }: { agent: AgentInfo; onDone?: () => void }) {
  const t = useT();
  return (
    <div className="mx-auto mb-3 w-full max-w-(--chat-content-max-width) rounded-xl border border-warning/40 bg-warning-surface/60 px-4 py-3">
      <div className="flex items-start gap-3">
        <AgentIcon agentId={agent.id} className="mt-0.5 size-5" />
        <div className="min-w-0 flex-1">
          <div className="text-sm font-medium">{t("composer.needsSignIn")}</div>
          <p className="mt-0.5 text-xs text-muted-foreground">{t("composer.signInHint", { agent: agent.name })}</p>
          <div className="mt-2.5">
            <SignInMethods agent={agent} onDone={onDone} />
          </div>
        </div>
      </div>
    </div>
  );
}
