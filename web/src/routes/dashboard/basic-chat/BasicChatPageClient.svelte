<script>
  import { onMount, untrack } from "svelte";
  import { Badge, Button } from "$lib/shared/components";
  import { getModelsByProviderId } from "$lib/shared/constants/models";
  import { isAnthropicCompatibleProvider, isOpenAICompatibleProvider } from "$lib/shared/constants/providers";

  const STORAGE_KEYS = {
    sessions: "basic-chat.sessions",
    activeSessionId: "basic-chat.activeSessionId",
    activeProviderId: "basic-chat.activeProviderId",
    draft: "basic-chat.draft",
  };

  function createId() {
    if (globalThis.crypto?.randomUUID) return globalThis.crypto.randomUUID();
    return `chat_${Date.now()}_${Math.random().toString(16).slice(2)}`;
  }

  function safeParse(value, fallback) {
    try {
      return JSON.parse(value);
    } catch {
      return fallback;
    }
  }

  function textValue(value) {
    if (typeof value === "string") return value;
    if (value == null) return "";
    if (Array.isArray(value)) return value.map(textValue).filter(Boolean).join(" ");
    if (typeof value === "object") {
      if (typeof value.message === "string") return value.message;
      if (typeof value.error === "string") return value.error;
      try {
        return JSON.stringify(value);
      } catch {
        return String(value);
      }
    }
    return String(value);
  }

  function humanize(value = "") {
    return (
      String(value)
        .replace(/[-_]/g, " ")
        .replace(/\b\w/g, (char) => char.toUpperCase())
        .trim() || "Unknown"
    );
  }

  function formatRelativeTime(value) {
    if (!value) return "Now";
    const time = new Date(value).getTime();
    if (Number.isNaN(time)) return "Now";
    const diffMinutes = Math.max(1, Math.round((Date.now() - time) / 60000));
    if (diffMinutes < 60) return `${diffMinutes}m`;
    const diffHours = Math.round(diffMinutes / 60);
    if (diffHours < 24) return `${diffHours}h`;
    return `${Math.round(diffHours / 24)}d`;
  }

  function makeSessionTitle(text = "") {
    const normalized = textValue(text).replace(/\s+/g, " ").trim();
    if (!normalized) return "New chat";
    return normalized.length > 52 ? `${normalized.slice(0, 52).trimEnd()}…` : normalized;
  }

  function buildUserContent(message) {
    const text = textValue(message.content).trim();
    const attachments = Array.isArray(message.attachments) ? message.attachments : [];

    if (attachments.length === 0) return text;

    const content = [];
    if (text) content.push({ type: "text", text });

    for (const attachment of attachments) {
      if (attachment?.dataUrl) {
        content.push({ type: "image_url", image_url: { url: attachment.dataUrl } });
      }
    }

    return content.length > 0 ? content : text;
  }

  function readAssistantText(chunk) {
    if (!chunk || typeof chunk !== "object") return "";
    const choice = chunk.choices?.[0];
    const delta = choice?.delta || {};
    const pieces = [delta.content, choice?.message?.content, chunk.output_text, chunk.text]
      .map(textValue)
      .filter(Boolean);
    return pieces[0] || "";
  }

  async function fileToDataUrl(file) {
    return await new Promise((resolve, reject) => {
      const reader = new FileReader();
      reader.onload = () => resolve(String(reader.result || ""));
      reader.onerror = () => reject(reader.error || new Error("Failed to read file"));
      reader.readAsDataURL(file);
    });
  }

  function cloneSession(session) {
    return {
      ...session,
      messages: Array.isArray(session.messages) ? session.messages.map((message) => ({ ...message })) : [],
    };
  }

  function getProviderLabel(connection) {
    return connection?.name || humanize(connection?.provider || connection?.id || "provider");
  }

  function normalizeStaticModel(model, connection) {
    if (!model?.id) return null;
    return {
      id: `${connection.provider}/${model.id}`,
      requestModel: `${connection.provider}/${model.id}`,
      name: model.name || model.id,
      providerId: connection.provider,
      providerName: getProviderLabel(connection),
      source: "static",
    };
  }

  function normalizeLiveModel(model, connection) {
    const rawId = typeof model === "string" ? model : model?.id || model?.name || model?.model || "";
    if (!rawId) return null;

    const displayName =
      typeof model === "string" ? model : model?.name || model?.displayName || rawId;

    let requestModel = rawId;
    const isCompatible =
      isOpenAICompatibleProvider(connection.provider) ||
      isAnthropicCompatibleProvider(connection.provider);
    if (isCompatible && !rawId.includes("/")) {
      requestModel = `${connection.provider}/${rawId}`;
    }

    return {
      id: requestModel,
      requestModel,
      name: displayName,
      providerId: connection.provider,
      providerName: getProviderLabel(connection),
      source: "live",
    };
  }

  function parseProviderModelsPayload(data) {
    if (Array.isArray(data?.models)) return data.models;
    if (Array.isArray(data?.data)) return data.data;
    if (Array.isArray(data?.results)) return data.results;
    if (Array.isArray(data)) return data;
    return [];
  }

  function dedupeModels(models) {
    const map = new Map();
    for (const model of models) {
      if (!model?.id) continue;
      if (!map.has(model.id)) map.set(model.id, model);
    }
    return Array.from(map.values());
  }

  function loadInitialSessions() {
    if (typeof window === "undefined") return [];
    try {
      const saved = safeParse(globalThis.localStorage.getItem(STORAGE_KEYS.sessions), []);
      return Array.isArray(saved)
        ? saved.map((session) => ({
            ...session,
            messages: Array.isArray(session.messages) ? session.messages : [],
          }))
        : [];
    } catch {
      return [];
    }
  }

  let providerGroups = $state([]);
  let loadingData = $state(true);
  let loadError = $state("");
  let sessions = $state(loadInitialSessions());
  let activeSessionId = $state(
    typeof window === "undefined" ? "" : globalThis.localStorage.getItem(STORAGE_KEYS.activeSessionId) || ""
  );
  let activeProviderId = $state(
    typeof window === "undefined" ? "" : globalThis.localStorage.getItem(STORAGE_KEYS.activeProviderId) || ""
  );
  let activeModelId = $state("");
  let draft = $state(
    typeof window === "undefined" ? "" : globalThis.localStorage.getItem(STORAGE_KEYS.draft) || ""
  );
  let attachments = $state([]);
  let isSending = $state(false);
  let streamingMessageId = $state("");
  let streamingText = $state("");
  let isHydrated = $state(false);
  let modelMenuOpen = $state(false);
  let historyOpen = $state(false);
  let fileInputEl = $state(null);
  let modelMenuEl = $state(null);
  let historyMenuEl = $state(null);

  let abortController = null;
  let initialized = false;

  onMount(() => {
    isHydrated = true;
    let cancelled = false;

    async function loadData() {
      loadingData = true;
      loadError = "";

      try {
        const providersRes = await fetch("/api/providers", { cache: "no-store" });
        const providersData = await providersRes.json().catch(() => ({}));
        const connections = Array.isArray(providersData.connections)
          ? providersData.connections.filter((connection) => connection?.isActive !== false)
          : [];

        if (connections.length === 0) {
          if (!cancelled) {
            providerGroups = [];
            loadError = "No providers connected yet.";
          }
          return;
        }

        const providerMap = new Map();

        for (const connection of connections) {
          const providerId = connection.provider || connection.id;
          const providerName = getProviderLabel(connection);
          const providerType = isOpenAICompatibleProvider(providerId)
            ? "openai-compatible"
            : isAnthropicCompatibleProvider(providerId)
              ? "anthropic-compatible"
              : providerId;

          if (!providerMap.has(providerId)) {
            providerMap.set(providerId, {
              providerId,
              providerName,
              providerType,
              connections: [],
              models: [],
            });
          }

          const group = providerMap.get(providerId);
          group.providerName = group.providerName || providerName;
          group.providerType = group.providerType || providerType;
          group.connections.push(connection);

          const staticModels = getModelsByProviderId(providerId)
            .map((model) => normalizeStaticModel(model, connection))
            .filter(Boolean);
          group.models.push(...staticModels);
        }

        const liveResults = await Promise.all(
          connections.map(async (connection) => {
            try {
              const response = await fetch(`/api/providers/${connection.id}/models`, { cache: "no-store" });
              const data = await response.json().catch(() => ({}));
              if (!response.ok) return { connection, models: [] };
              const models = parseProviderModelsPayload(data)
                .map((model) => normalizeLiveModel(model, connection))
                .filter(Boolean);
              return { connection, models };
            } catch {
              return { connection, models: [] };
            }
          })
        );

        for (const result of liveResults) {
          const providerId = result.connection.provider || result.connection.id;
          const group = providerMap.get(providerId);
          if (!group) continue;
          group.models.push(...result.models);
        }

        const normalized = Array.from(providerMap.values())
          .map((group) => ({
            ...group,
            models: dedupeModels(group.models).sort((a, b) => a.name.localeCompare(b.name)),
          }))
          .filter((group) => group.models.length > 0)
          .sort((a, b) => a.providerName.localeCompare(b.providerName));

        if (!cancelled) {
          providerGroups = normalized;
          if (normalized.length === 0) {
            loadError = "Providers connected but no models available.";
          }
        }
      } catch (error) {
        if (!cancelled) {
          loadError = textValue(error?.message) || "Failed to load providers/models.";
          providerGroups = [];
        }
      } finally {
        if (!cancelled) loadingData = false;
      }
    }

    loadData();

    const handleClickOutside = (event) => {
      if (modelMenuEl && !modelMenuEl.contains(event.target)) {
        modelMenuOpen = false;
      }
      if (historyMenuEl && !historyMenuEl.contains(event.target)) {
        historyOpen = false;
      }
    };
    document.addEventListener("mousedown", handleClickOutside);

    return () => {
      cancelled = true;
      document.removeEventListener("mousedown", handleClickOutside);
    };
  });

  const modelIndex = $derived.by(() => {
    const map = new Map();
    for (const group of providerGroups) {
      for (const model of group.models) {
        map.set(model.id, {
          ...model,
          providerId: group.providerId,
          providerName: group.providerName,
        });
      }
    }
    return map;
  });

  const activeProviderGroup = $derived(
    providerGroups.find((group) => group.providerId === activeProviderId) || providerGroups[0] || null
  );

  const activeModel = $derived.by(() => {
    if (activeModelId && modelIndex.has(activeModelId)) return modelIndex.get(activeModelId);
    if (activeSessionId) {
      const session = sessions.find((item) => item.id === activeSessionId);
      if (session?.modelId && modelIndex.has(session.modelId)) return modelIndex.get(session.modelId);
    }
    return activeProviderGroup?.models?.[0] || null;
  });

  const currentSession = $derived(sessions.find((session) => session.id === activeSessionId) || null);
  const currentMessages = $derived(currentSession?.messages || []);
  const sessionItems = $derived(
    [...sessions].sort((a, b) => new Date(b.updatedAt).getTime() - new Date(a.updatedAt).getTime())
  );
  const canSend = $derived(!isSending && !!activeModel && (draft.trim().length > 0 || attachments.length > 0));

  $effect(() => {
    if (!isHydrated) return;
    const s = sessions;
    const sid = activeSessionId;
    const pid = activeProviderId;
    const d = draft;
    try {
      globalThis.localStorage.setItem(STORAGE_KEYS.sessions, JSON.stringify(s));
      globalThis.localStorage.setItem(STORAGE_KEYS.activeSessionId, sid);
      globalThis.localStorage.setItem(STORAGE_KEYS.activeProviderId, pid);
      globalThis.localStorage.setItem(STORAGE_KEYS.draft, d);
    } catch {
      // Ignore storage errors.
    }
  });

  $effect(() => {
    const hydrated = isHydrated;
    const loading = loadingData;
    const groups = providerGroups;
    const index = modelIndex;
    if (!hydrated || loading || initialized) return;
    if (groups.length === 0) return;

    untrack(() => {
      const savedProvider = groups.find((group) => group.providerId === activeProviderId) || groups[0];
      const savedModel =
        activeModelId && index.has(activeModelId)
          ? index.get(activeModelId)
          : savedProvider.models[0];

      if (sessions.length > 0) {
        const session = sessions.find((item) => item.id === activeSessionId) || sessions[0];
        const sessionModel =
          session?.modelId && index.has(session.modelId)
            ? index.get(session.modelId)
            : savedModel;
        initialized = true;
        activeSessionId = session.id;
        activeProviderId = sessionModel?.providerId || savedProvider.providerId;
        activeModelId = sessionModel?.id || savedModel.id;
        return;
      }

      const session = {
        id: createId(),
        title: "New chat",
        providerId: savedProvider.providerId,
        providerName: savedProvider.providerName,
        modelId: savedModel.id,
        modelName: savedModel.name,
        createdAt: new Date().toISOString(),
        updatedAt: new Date().toISOString(),
        messages: [],
      };

      initialized = true;
      sessions = [session];
      activeSessionId = session.id;
      activeProviderId = savedProvider.providerId;
      activeModelId = savedModel.id;
    });
  });

  function updateSession(sessionId, updater) {
    sessions = sessions.map((session) => (session.id === sessionId ? updater(cloneSession(session)) : session));
  }

  function ensureSessionForModel(model) {
    if (!model) return null;
    return {
      id: createId(),
      title: "New chat",
      providerId: model.providerId,
      providerName: model.providerName,
      modelId: model.id,
      modelName: model.name,
      createdAt: new Date().toISOString(),
      updatedAt: new Date().toISOString(),
      messages: [],
    };
  }

  function handleSelectSession(sessionId) {
    const session = sessions.find((item) => item.id === sessionId);
    if (!session) return;
    activeSessionId = sessionId;
    activeProviderId = session.providerId || activeProviderId;
    activeModelId = session.modelId || activeModelId;
    historyOpen = false;
  }

  function handleDeleteCurrentChat() {
    if (!activeSessionId) return;
    const nextSessions = sessions.filter((session) => session.id !== activeSessionId);
    const fallback = nextSessions[0] || null;
    sessions = nextSessions;
    if (fallback) {
      activeSessionId = fallback.id;
      activeProviderId = fallback.providerId;
      activeModelId = fallback.modelId;
    } else {
      activeSessionId = "";
      activeProviderId = "";
      activeModelId = "";
    }
  }

  function handleSelectModel(modelId) {
    const model = modelIndex.get(modelId);
    if (!model) return;

    const current = sessions.find((session) => session.id === activeSessionId);
    if (current && current.messages.length > 0) {
      const session = ensureSessionForModel(model);
      if (!session) return;
      sessions = [session, ...sessions];
      activeSessionId = session.id;
    } else if (current) {
      sessions = sessions.map((item) =>
        item.id === current.id
          ? {
              ...item,
              providerId: model.providerId,
              providerName: model.providerName,
              modelId: model.id,
              modelName: model.name,
            }
          : item
      );
      activeSessionId = current.id;
    } else {
      const session = ensureSessionForModel(model);
      if (!session) return;
      sessions = [session, ...sessions];
      activeSessionId = session.id;
    }

    activeProviderId = model.providerId;
    activeModelId = model.id;
    modelMenuOpen = false;
  }

  async function handleAttachFiles(event) {
    const files = Array.from(event.target.files || []);
    if (files.length === 0) return;

    const images = files.filter((file) => file.type.startsWith("image/"));
    if (images.length === 0) {
      event.target.value = "";
      return;
    }

    const converted = await Promise.all(
      images.map(async (file) => ({
        id: createId(),
        name: file.name,
        type: file.type,
        size: file.size,
        dataUrl: await fileToDataUrl(file),
      }))
    );

    attachments = [...attachments, ...converted];
    event.target.value = "";
  }

  function removeAttachment(attachmentId) {
    attachments = attachments.filter((attachment) => attachment.id !== attachmentId);
  }

  function handleStop() {
    abortController?.abort();
  }

  function finalizeSessionTitle(sessionId, titleSeed) {
    const title = makeSessionTitle(titleSeed);
    updateSession(sessionId, (session) => ({
      ...session,
      title: session.title === "New chat" ? title : session.title,
      updatedAt: new Date().toISOString(),
    }));
  }

  async function sendMessage() {
    const model = activeModel || activeProviderGroup?.models?.[0] || null;
    if (!model) return;

    const userText = draft.trim();
    if (!userText && attachments.length === 0) return;

    let sessionId = activeSessionId;
    let session = sessions.find((item) => item.id === sessionId);
    if (!session) {
      session = ensureSessionForModel(model);
      if (!session) return;
      sessionId = session.id;
      sessions = [session, ...sessions];
      activeSessionId = sessionId;
    }

    const userMessage = {
      id: createId(),
      role: "user",
      content: userText,
      attachments: attachments.map((attachment) => ({
        id: attachment.id,
        name: attachment.name,
        type: attachment.type,
        dataUrl: attachment.dataUrl,
      })),
      createdAt: new Date().toISOString(),
    };

    const assistantMessageId = createId();
    const assistantMessage = {
      id: assistantMessageId,
      role: "assistant",
      content: "",
      createdAt: new Date().toISOString(),
      status: "streaming",
    };

    const nextMessages = [...(session.messages || []), userMessage, assistantMessage];
    sessions = sessions.map((item) =>
      item.id === sessionId
        ? {
            ...item,
            providerId: model.providerId,
            providerName: model.providerName,
            modelId: model.id,
            modelName: model.name,
            messages: nextMessages,
            updatedAt: new Date().toISOString(),
            title: item.title === "New chat" ? makeSessionTitle(userText) : item.title,
          }
        : item
    );
    draft = "";
    attachments = [];
    isSending = true;
    streamingMessageId = assistantMessageId;
    streamingText = "";
    abortController?.abort();
    abortController = new AbortController();

    const requestMessages = nextMessages
      .filter((message) => !(message.role === "assistant" && message.id === assistantMessageId))
      .map((message) => ({
        role: message.role,
        content: message.role === "user" ? buildUserContent(message) : message.content,
      }));

    try {
      const response = await fetch("/api/dashboard/chat/completions", {
        method: "POST",
        headers: {
          "Content-Type": "application/json",
          Accept: "text/event-stream",
        },
        body: JSON.stringify({
          model: model.requestModel || model.id,
          messages: requestMessages,
          stream: true,
        }),
        signal: abortController.signal,
      });

      if (!response.ok) {
        const errorData = await response.json().catch(() => ({}));
        throw new Error(textValue(errorData.error || errorData.message || `Request failed (${response.status})`));
      }

      const reader = response.body?.getReader();
      if (!reader) {
        const data = await response.json().catch(() => ({}));
        const fallbackText = textValue(
          data?.choices?.[0]?.message?.content || data?.output_text || data?.error || data?.message || ""
        );
        updateSession(sessionId, (curr) => ({
          ...curr,
          messages: curr.messages.map((message) =>
            message.id === assistantMessageId ? { ...message, content: fallbackText, status: "done" } : message
          ),
          updatedAt: new Date().toISOString(),
        }));
        return;
      }

      const decoder = new TextDecoder();
      let buffer = "";
      let assistantText = "";

      while (true) {
        const { value, done } = await reader.read();
        if (done) break;

        buffer += decoder.decode(value, { stream: true });
        const lines = buffer.split(/\r?\n/);
        buffer = lines.pop() || "";

        for (const line of lines) {
          const trimmed = line.trim();
          if (!trimmed.startsWith("data:")) continue;

          const payload = trimmed.slice(5).trim();
          if (!payload || payload === "[DONE]") continue;

          try {
            const chunk = JSON.parse(payload);
            const text = readAssistantText(chunk);
            if (!text) continue;

            assistantText += text;
            streamingText = assistantText;
            updateSession(sessionId, (curr) => ({
              ...curr,
              messages: curr.messages.map((message) =>
                message.id === assistantMessageId
                  ? { ...message, content: assistantText, status: "streaming" }
                  : message
              ),
              updatedAt: new Date().toISOString(),
            }));
          } catch {
            // Ignore malformed chunks.
          }
        }
      }

      updateSession(sessionId, (curr) => ({
        ...curr,
        messages: curr.messages.map((message) =>
          message.id === assistantMessageId
            ? { ...message, content: assistantText || message.content, status: "done" }
            : message
        ),
        updatedAt: new Date().toISOString(),
      }));
      finalizeSessionTitle(sessionId, userText);
    } catch (error) {
      if (error.name !== "AbortError") {
        const errorText = textValue(error?.message || error);
        updateSession(sessionId, (curr) => ({
          ...curr,
          messages: curr.messages.map((message) =>
            message.id === assistantMessageId
              ? { ...message, content: message.content || `Error: ${errorText}`, status: "error" }
              : message
          ),
          updatedAt: new Date().toISOString(),
        }));
        loadError = errorText || "Failed to send message.";
      }
    } finally {
      isSending = false;
      streamingMessageId = "";
      streamingText = "";
      abortController = null;
    }
  }

  function handleKeyDown(event) {
    if (event.key === "Enter" && !event.shiftKey) {
      event.preventDefault();
      if (canSend) sendMessage();
    }
  }

  const modelLabel = $derived(activeModel ? `${activeModel.name}` : "Select model");
  const modelSubLabel = $derived(activeModel ? activeModel.requestModel : "Choose from connected providers");
</script>

<div class="relative flex-1 flex flex-col h-full min-h-0 min-w-0 bg-bg text-text-main overflow-hidden">
  <div class="relative mx-auto flex flex-1 h-full min-h-0 w-full max-w-4xl flex-col">
    <div class="flex shrink-0 items-center justify-between gap-3 px-4 py-3 lg:px-6">
      <div bind:this={modelMenuEl} class="relative">
        <button
          type="button"
          aria-expanded={modelMenuOpen}
          aria-haspopup="menu"
          aria-controls="chat-model-menu"
          onclick={() => (modelMenuOpen = !modelMenuOpen)}
          class="flex items-center gap-3 rounded-2xl border border-border bg-surface-2 px-4 py-3 text-left transition hover:bg-surface-3"
        >
          <div class="min-w-0">
            <div class="flex items-center gap-2">
              <span class="text-sm font-semibold text-text-main">{modelLabel}</span>
              <span class="material-symbols-outlined text-[18px] text-text-muted">expand_more</span>
            </div>
            <p class="truncate text-xs text-text-muted">{modelSubLabel}</p>
          </div>
        </button>

        {#if modelMenuOpen}
          <div id="chat-model-menu" role="menu" class="absolute left-0 top-[calc(100%+10px)] z-30 w-[min(520px,calc(100vw-2rem))] overflow-hidden rounded-[20px] border border-border bg-surface shadow-[var(--lg-shadow)]">
            <div class="border-b border-border px-4 py-3">
              <p class="text-xs uppercase tracking-[0.22em] text-text-muted">Models</p>
              <p class="text-sm text-text-muted">Only from connected providers</p>
            </div>
            <div class="max-h-[60vh] overflow-y-auto p-2 custom-scrollbar">
              {#each providerGroups as group (group.providerId)}
                <div class="mb-2 rounded-[16px] border border-border bg-surface-2 p-2">
                  <div class="flex items-center justify-between px-2 py-2">
                    <p class="text-sm font-semibold text-text-main">{group.providerName}</p>
                    <Badge size="sm" variant="default">{group.models.length}</Badge>
                  </div>
                  <div class="grid gap-2 sm:grid-cols-2">
                    {#each group.models as model (model.id)}
                      {@const isActive = model.id === activeModelId}
                      <button
                        type="button"
                        onclick={() => handleSelectModel(model.id)}
                        class={`rounded-[14px] border px-3 py-3 text-left transition ${isActive ? "border-primary/40 bg-primary/10" : "border-border bg-surface-2 hover:bg-surface-2"}`}
                      >
                        <div class="flex items-start justify-between gap-3">
                          <div class="min-w-0">
                            <p class="truncate text-sm font-medium text-text-main">{model.name}</p>
                            <p class="truncate text-[11px] text-text-muted">{model.requestModel}</p>
                          </div>
                          {#if isActive}
                            <span class="material-symbols-outlined text-[18px] text-blue-300">check_circle</span>
                          {/if}
                        </div>
                      </button>
                    {/each}
                  </div>
                </div>
              {/each}
            </div>
          </div>
        {/if}
      </div>

      <div class="flex items-center gap-2">
        <button
          type="button"
          aria-expanded={historyOpen}
          aria-haspopup="dialog"
          aria-controls="chat-history-menu"
          onclick={() => (historyOpen = !historyOpen)}
          class="rounded-2xl border border-border bg-surface-2 px-4 py-3 text-sm text-text-main transition hover:bg-surface-3"
        >
          History
        </button>
        <Button variant="ghost" size="sm" icon="delete" onClick={handleDeleteCurrentChat} disabled={!activeSessionId || sessions.length === 0}>
          Clear
        </Button>
      </div>
    </div>

    {#if historyOpen}
      <div id="chat-history-menu" bind:this={historyMenuEl} role="dialog" aria-label="Recent chats" class="absolute right-4 top-[72px] z-20 w-[min(360px,calc(100vw-2rem))] rounded-[20px] border border-border bg-surface p-2 shadow-[var(--lg-shadow)] lg:right-6">
        <div class="px-3 py-2">
          <p class="text-xs uppercase tracking-[0.22em] text-text-muted">Recent chats</p>
        </div>
        <div class="max-h-[48vh] space-y-2 overflow-y-auto p-1 custom-scrollbar">
          {#if sessionItems.length === 0}
            <div class="rounded-[16px] border border-dashed border-border bg-surface-2 p-4 text-sm text-text-muted">
              No conversations yet.
            </div>
          {:else}
            {#each sessionItems as session (session.id)}
              {@const isActive = session.id === activeSessionId}
              {@const latestMessage = [...(session.messages || [])].reverse().find((message) => message.role === "user") || session.messages?.[0]}
              <button
                type="button"
                onclick={() => handleSelectSession(session.id)}
                class={`w-full rounded-[16px] border px-3 py-3 text-left transition ${isActive ? "border-primary/40 bg-primary/10" : "border-border bg-surface-2 hover:bg-surface-2"}`}
              >
                <div class="flex items-start justify-between gap-3">
                  <div class="min-w-0 flex-1">
                    <p class="truncate text-sm font-medium text-text-main">{session.title}</p>
                    <p class="mt-1 truncate text-xs text-text-muted">{textValue(latestMessage?.content) || "Empty chat"}</p>
                  </div>
                  <span class="text-[10px] text-text-muted shrink-0">{formatRelativeTime(session.updatedAt)}</span>
                </div>
              </button>
            {/each}
          {/if}
        </div>
      </div>
    {/if}

    {#if loadError}
      <div class="mt-4 rounded-[18px] border border-rose-500/20 bg-rose-500/10 px-4 py-3 text-rose-100">
        <div class="flex items-start gap-3">
          <span class="material-symbols-outlined text-[20px]">error</span>
          <p class="text-sm leading-6">{loadError}</p>
        </div>
      </div>
    {/if}

    <div class="flex flex-1 flex-col min-h-0">
      <div class="flex-1 overflow-y-auto py-4 custom-scrollbar">
        {#if currentMessages.length === 0}
          <div class="flex min-h-[50vh] items-center justify-center px-4 text-center">
            <div class="max-w-xl space-y-4">
              <div class="mx-auto flex size-16 items-center justify-center rounded-[20px] border border-border bg-surface-2 text-text-main">
                <span class="material-symbols-outlined text-[30px]">chat</span>
              </div>
              <div class="space-y-2">
                <h2 class="text-2xl font-semibold text-text-main">Start a conversation</h2>
                <p class="text-sm leading-6 text-text-main/60">
                  Simple chat interface to interact with any AI model from connected providers. Select a model and start chatting!
                </p>
              </div>
            </div>
          </div>
        {/if}

        <div class="mx-auto flex w-full max-w-3xl flex-col gap-4 px-4">
          {#each currentMessages as message (message.id)}
            {@const isUser = message.role === "user"}
            {@const isAssistant = message.role === "assistant"}
            {@const isStreaming = isAssistant && message.id === streamingMessageId && message.status === "streaming"}
            {@const content = textValue(message.content) || (isAssistant ? streamingText : "")}

            <div class={`flex w-full ${isUser ? "justify-end" : "justify-start"} mb-6`}>
              <div class={`max-w-[min(88%,42rem)] ${isUser ? "rounded-3xl bg-surface-2 px-5 py-3.5 text-text-main" : "text-text-main"}`}>
                <div class="mb-1 flex items-center justify-between gap-3">
                  <span class="text-xs font-semibold">{isUser ? "You" : activeModel?.name || "Assistant"}</span>
                </div>

                {#if message.attachments?.length}
                  <div class="mb-3 grid grid-cols-2 gap-2 sm:grid-cols-3 mt-2">
                    {#each message.attachments as attachment (attachment.id)}
                      <a href={attachment.dataUrl} target="_blank" rel="noreferrer" class="overflow-hidden rounded-[18px] border border-border bg-surface-2">
                        <img src={attachment.dataUrl} alt={attachment.name} class="h-28 w-full object-cover" loading="lazy" decoding="async" />
                      </a>
                    {/each}
                  </div>
                {/if}

                <div class="whitespace-pre-wrap break-words text-[15px] leading-7">
                  {content}{#if isAssistant && isStreaming && !streamingText}<span class="inline-block animate-pulse">▋</span>{/if}
                </div>
              </div>
            </div>
          {/each}
        </div>
      </div>

      <div class="shrink-0 pt-2">
        {#if attachments.length > 0}
          <div class="mx-auto mb-3 flex w-full max-w-3xl flex-wrap gap-2 px-4">
            {#each attachments as attachment (attachment.id)}
              <div class="flex items-center gap-2 rounded-full border border-border bg-surface-2 px-3 py-2">
                <span class="text-xs text-text-main max-w-[12rem] truncate">{attachment.name}</span>
                <button type="button" onclick={() => removeAttachment(attachment.id)} class="text-text-muted hover:text-text-main" aria-label="Remove attachment">
                  <span class="material-symbols-outlined text-[18px]">close</span>
                </button>
              </div>
            {/each}
          </div>
        {/if}

        <div class="mx-auto w-full max-w-3xl px-4 pb-2">
          <div class="rounded-[26px] bg-surface-2 px-3 pt-3 pb-2 shadow-[var(--lg-shadow)] ring-1 ring-border">
            <textarea
              value={draft}
              oninput={(event) => (draft = event.target.value)}
              onkeydown={handleKeyDown}
              placeholder="Message AI"
              rows={1}
              class="w-full resize-none bg-transparent px-2 text-[15px] leading-6 text-text-main outline-none placeholder:text-text-muted custom-scrollbar max-h-[25vh] overflow-y-auto"
            ></textarea>

            <div class="mt-2 flex items-center justify-between gap-3">
              <div class="flex items-center gap-2">
                <button type="button" aria-label="Attach files" onclick={() => fileInputEl?.click()} disabled={!activeModel || loadingData} class="p-2 text-text-muted hover:text-text-main transition rounded-full hover:bg-surface-2">
                  <span class="material-symbols-outlined text-[20px]">attach_file</span>
                </button>
                <input bind:this={fileInputEl} type="file" accept="image/*" multiple class="hidden" onchange={handleAttachFiles} />
                <span class="text-xs font-medium text-text-muted truncate max-w-[120px]">{activeModel ? activeModel.name : "No model"}</span>
              </div>

              <div class="flex items-center gap-2">
                {#if isSending}
                  <button type="button" aria-label="Stop generating" onclick={handleStop} class="p-2 text-text-main bg-surface-2 hover:bg-surface-3 transition rounded-full h-8 w-8 flex items-center justify-center">
                    <span class="material-symbols-outlined text-[16px]">stop</span>
                  </button>
                {/if}
                <button type="button" aria-label="Send message" onclick={sendMessage} disabled={!canSend} class={`h-8 w-8 rounded-full flex items-center justify-center transition ${canSend ? "bg-primary text-white hover:bg-primary/90" : "bg-surface-2 text-text-muted cursor-not-allowed"}`}>
                  <span class="material-symbols-outlined text-[16px]">arrow_upward</span>
                </button>
              </div>
            </div>
          </div>
        </div>
      </div>

      <p class="mx-auto mt-2 max-w-3xl px-4 pb-4 text-center text-[11px] text-text-muted">
        Model list is filtered from connected providers.
      </p>
    </div>
  </div>
</div>
