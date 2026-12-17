<script>
  import { untrack } from "svelte";
  import { Button, Badge, Input, Modal, Select } from "$lib/shared/components";
  import { AI_PROVIDERS } from "$lib/shared/constants/providers";
  import { nextConnectionName, planBulkAdd } from "$lib/shared/utils/bulkAdd";
  import AzureDeploymentPoolFields from "$lib/shared/components/AzureDeploymentPoolFields.svelte";
  import { parseAzureDeploymentNames } from "open-sse/providers/azureDeployment.js";

  const BULK_PLACEHOLDER = `name1|sk-key1\nname2|sk-key2\nsk-key-only-auto-named`;
  const NONE_PROXY_POOL_VALUE = "__none__";

  let {
    isOpen = false,
    provider = "",
    providerName = "",
    isCompatible = false,
    isAnthropic = false,
    authType = "",
    authHint = "",
    website = "",
    proxyPools = [],
    error = "",
    existingNames = [],
    onSave,
    onBulkDone,
    onClose,
  } = $props();

  let isOllamaLocal = $derived(provider === "ollama-local");
  let isCookie = $derived(authType === "cookie");
  let isXaiApiKey = $derived(provider === "xai" && !isCookie);
  let credentialLabel = $derived(
    isCookie
      ? "Cookie Value"
      : provider === "qoder" || provider === "qoder-cn"
        ? "Personal Access Token (PAT)"
        : "API Key"
  );
  let credentialPlaceholder = $derived(
    isCookie
      ? provider === "grok-web"
        ? "sso=xxxxx... or just the raw value"
        : "eyJhbGciOi..."
      : isXaiApiKey
        ? "xai-..."
        : provider === "qoder" || provider === "qoder-cn"
          ? "pt-..."
          : ""
  );

  let isAzure = $derived(provider === "azure");
  let isCloudflareAi = $derived(provider === "cloudflare-ai");
  let usesAwsCredentialForm = $derived(AI_PROVIDERS?.[provider]?.credentialForm === "aws");
  let apiKeyOptionalWith = $derived(AI_PROVIDERS?.[provider]?.apiKeyOptionalWith || null);
  let providerRegions = $derived(AI_PROVIDERS?.[provider]?.regions || null);
  let defaultRegion = $derived(AI_PROVIDERS?.[provider]?.defaultRegion || providerRegions?.[0]?.id || "");

  let formData = $state({
    name: "",
    apiKey: "",
    defaultModel: "",
    priority: 1,
    proxyPoolId: NONE_PROXY_POOL_VALUE,
    ollamaHostUrl: "",
  });
  let azureData = $state({
    azureEndpoint: "",
    apiVersion: "2024-10-01-preview",
    deployment: "",
    deploymentMode: "fixed",
    deploymentNames: "",
    organization: "",
  });
  let azurePool = $derived(parseAzureDeploymentNames(azureData.deploymentNames));
  let cloudflareData = $state({ accountId: "" });
  let bedrockData = $state({
    profile: "",
    region: "",
    accessKeyId: "",
    sessionToken: "",
  });
  let region = $state("");
  let validating = $state(false);
  let validationResult = $state(null);
  let saving = $state(false);
  let cliDetecting = $state(false);
  let cliDetectError = $state(null);
  let mode = $state("single");
  let bulkText = $state("");
  let bulkResult = $state(null);

  $effect(() => {
    const def = defaultRegion;
    untrack(() => {
      if (!region && def) region = def;
    });
  });

  let existingNamesKey = $derived((existingNames || []).join("\n"));
  $effect(() => {
    if (!isOpen) return;
    const pName = providerName;
    const prov = provider;
    const key = existingNamesKey;
    untrack(() => {
      const names = key ? key.split("\n") : [];
      formData = { ...formData, name: nextConnectionName(pName || prov, names) };
    });
  });

  async function handleCommandCodeAutoImport() {
    cliDetecting = true;
    cliDetectError = null;
    try {
      const res = await fetch("/api/oauth/commandcode/auto-import");
      const data = await res.json();
      if (data.found && data.apiKey) {
        formData = {
          ...formData,
          name: formData.name || data.userName || data.keyName || "CommandCode CLI",
          apiKey: data.apiKey,
        };
      } else {
        cliDetectError = data.error || "Could not find Command Code credentials";
      }
    } catch {
      cliDetectError = "Failed to auto-import from Command Code CLI";
    } finally {
      cliDetecting = false;
    }
  }

  let bulkPlaceholder = $derived(
    isCloudflareAi
      ? `name1|sk-key1|acc123456\nname2|sk-key2|def789012\nsk-key-only-auto-named`
      : provider === "qoder" || provider === "qoder-cn"
        ? `name1|pt-xxxxx\nname2|pt-yyyyy\npt-only-auto-named`
        : BULK_PLACEHOLDER
  );

  function buildProviderSpecificData() {
    if (isOllamaLocal && formData.ollamaHostUrl.trim()) {
      return { baseUrl: formData.ollamaHostUrl.trim() };
    }
    if (isAzure) {
      return {
        azureEndpoint: azureData.azureEndpoint,
        apiVersion: azureData.apiVersion,
        deployment: azureData.deployment,
        deploymentMode: azureData.deploymentMode,
        ...(azureData.deploymentMode === "pool" ? { enabledModels: azurePool } : {}),
        organization: azureData.organization,
      };
    }
    if (isCloudflareAi) {
      return { accountId: cloudflareData.accountId };
    }
    if (usesAwsCredentialForm) {
      const data = {};
      if (bedrockData.profile.trim()) data.profile = bedrockData.profile.trim();
      if (bedrockData.region.trim()) data.region = bedrockData.region.trim();
      if (bedrockData.accessKeyId.trim()) data.accessKeyId = bedrockData.accessKeyId.trim();
      if (bedrockData.sessionToken.trim()) data.sessionToken = bedrockData.sessionToken.trim();
      return Object.keys(data).length ? data : undefined;
    }
    if (providerRegions && region) {
      return { region };
    }
    return undefined;
  }

  let isApiKeySatisfied = $derived.by(() => {
    const psd = buildProviderSpecificData();
    if (apiKeyOptionalWith && psd?.[apiKeyOptionalWith]) return true;
    if (usesAwsCredentialForm) return !!formData.apiKey && !!psd?.accessKeyId;
    return !!formData.apiKey;
  });

  async function handleValidate() {
    validating = true;
    try {
      const res = await fetch("/api/providers/validate", {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({ provider, apiKey: formData.apiKey, providerSpecificData: buildProviderSpecificData() }),
      });
      const data = await res.json();
      validationResult = data.valid ? "success" : "failed";
    } catch {
      validationResult = "failed";
    } finally {
      validating = false;
    }
  }

  async function handleSubmit() {
    if (!provider) return;
    if (!isOllamaLocal && !isApiKeySatisfied) return;
    if (!isOllamaLocal && !formData.name) return;
    if (isCompatible && !formData.defaultModel.trim()) return;

    saving = true;
    try {
      let isValid = false;
      try {
        validating = true;
        validationResult = null;
        const res = await fetch("/api/providers/validate", {
          method: "POST",
          headers: { "Content-Type": "application/json" },
          body: JSON.stringify({ provider, apiKey: formData.apiKey, providerSpecificData: buildProviderSpecificData() }),
        });
        const data = await res.json();
        isValid = !!data.valid;
        validationResult = isValid ? "success" : "failed";
      } catch {
        validationResult = "failed";
      } finally {
        validating = false;
      }

      await onSave?.({
        name: formData.name || (isOllamaLocal ? "Ollama Local" : ""),
        apiKey: formData.apiKey,
        defaultModel: isCompatible ? formData.defaultModel.trim() : undefined,
        priority: formData.priority,
        proxyPoolId: formData.proxyPoolId === NONE_PROXY_POOL_VALUE ? null : formData.proxyPoolId,
        testStatus: isValid ? "active" : "unknown",
        providerSpecificData: buildProviderSpecificData(),
      });
    } finally {
      saving = false;
    }
  }

  async function handleBulkSubmit() {
    const lines = bulkText.split("\n");
    if (!lines.length) return;
    const plan = planBulkAdd(lines, existingNames, { isCloudflareAi });
    if (!plan.length) return;
    saving = true;
    bulkResult = null;
    let success = 0;
    let failed = 0;
    for (const entry of plan) {
      try {
        let isValid = false;
        try {
          const vres = await fetch("/api/providers/validate", {
            method: "POST",
            headers: { "Content-Type": "application/json" },
            body: JSON.stringify({ provider, apiKey: entry.apiKey }),
          });
          const vdata = await vres.json().catch(() => ({}));
          isValid = !!vdata.valid;
        } catch {
          isValid = false;
        }
        const res = await fetch("/api/providers", {
          method: "POST",
          headers: { "Content-Type": "application/json" },
          body: JSON.stringify({
            provider,
            apiKey: entry.apiKey,
            name: entry.name,
            priority: 1,
            testStatus: isValid ? "active" : "unknown",
            ...(entry.providerSpecificData ? { providerSpecificData: entry.providerSpecificData } : {}),
          }),
        });
        if (res.ok) success++;
        else failed++;
      } catch {
        failed++;
      }
    }
    saving = false;
    bulkResult = { success, failed };
    if (success > 0 && onBulkDone) onBulkDone();
  }
</script>

{#if provider}
  <Modal {isOpen} title={`Add ${providerName || provider} ${credentialLabel}`} {onClose}>
    <div class="flex flex-col gap-4">
      {#if !usesAwsCredentialForm}
        <div class="flex gap-2">
          <Button size="sm" variant={mode === "single" ? "primary" : "ghost"} onClick={() => { mode = "single"; bulkResult = null; }}>Single</Button>
          <Button size="sm" variant={mode === "bulk" ? "primary" : "ghost"} onClick={() => { mode = "bulk"; bulkResult = null; }}>Bulk Add</Button>
        </div>
      {/if}

      {#if mode === "bulk"}
        <div class="flex flex-col gap-3">
          <p class="text-xs text-text-muted">
            {#if isCloudflareAi}
              One key per line. Format: <code>name|apiKey|accountId</code> or just <code>apiKey</code> (auto-named by index).
            {:else if provider === "qoder" || provider === "qoder-cn"}
              One PAT per line. Format: <code>name|pt-...</code> or just <code>pt-...</code> (auto-named by index).
            {:else}
              One key per line. Format: <code>name|apiKey</code> or just <code>apiKey</code> (auto-named by index).
            {/if}
          </p>
          <textarea
            class="w-full rounded border border-accent/30 bg-sidebar p-2 text-sm font-mono resize-y min-h-[140px] focus:outline-none focus:ring-1 focus:ring-primary"
            placeholder={bulkPlaceholder}
            value={bulkText}
            oninput={(e) => (bulkText = e.currentTarget.value)}
          ></textarea>
          {#if bulkResult}
            <div class={`text-sm font-medium ${bulkResult.failed > 0 ? "text-amber-600 dark:text-amber-400" : "text-green-600 dark:text-green-400"}`}>
              ✓ {bulkResult.success} added{bulkResult.failed > 0 ? `, ✗ ${bulkResult.failed} failed` : ""}
            </div>
          {/if}
          <div class="flex gap-2">
            <Button onClick={handleBulkSubmit} fullWidth disabled={saving || !bulkText.trim()}>
              {saving ? "Adding..." : "Add All Keys"}
            </Button>
            <Button onClick={onClose} variant="ghost" fullWidth>Cancel</Button>
          </div>
        </div>
      {/if}

      {#if mode === "single"}
        <Input
          label="Name"
          value={formData.name}
          onChange={(e) => (formData = { ...formData, name: e.target.value })}
          placeholder={isOllamaLocal ? "Ollama Local" : "Production Key"}
        />
        {#if isOllamaLocal}
          <div class="flex gap-2">
            <Input
              label="Ollama Host URL"
              value={formData.ollamaHostUrl}
              onChange={(e) => (formData = { ...formData, ollamaHostUrl: e.target.value })}
              placeholder="http://localhost:11434"
              class="flex-1"
            />
            <div class="pt-7">
              <Button onClick={handleValidate} disabled={validating || saving} variant="secondary">
                {validating ? "Checking..." : "Check"}
              </Button>
            </div>
          </div>
        {/if}
        {#if provider === "commandcode"}
          <div class="flex items-center justify-between p-3 rounded bg-accent/10 border border-accent/20">
            <div>
              <div class="text-xs font-medium text-text-main">Command Code CLI detected?</div>
              <div class="text-xs text-text-muted">Import API key directly from ~/.commandcode/auth.json</div>
              {#if cliDetectError}
                <div class="text-xs text-red-700 dark:text-red-400 mt-1">{cliDetectError}</div>
              {/if}
            </div>
            <Button
              size="sm"
              variant="secondary"
              onClick={handleCommandCodeAutoImport}
              disabled={cliDetecting || saving}
            >
              {cliDetecting ? "Importing..." : "Import from CLI"}
            </Button>
          </div>
        {/if}
        {#if !isOllamaLocal}
          <div class="flex gap-2">
            <Input
              label={credentialLabel}
              type={isCookie ? "text" : "password"}
              value={formData.apiKey}
              onChange={(e) => (formData = { ...formData, apiKey: e.target.value })}
              placeholder={credentialPlaceholder}
              class="flex-1"
            />
            <div class="pt-7">
              <Button onClick={handleValidate} disabled={!isApiKeySatisfied || validating || saving} variant="secondary">
                {validating ? "Checking..." : "Check"}
              </Button>
            </div>
          </div>
        {/if}
        {#if isXaiApiKey}
          <p class="text-xs text-text-muted">
            Use a direct xAI API key from console.x.ai. This is separate from Grok Build OAuth.
          </p>
        {/if}
        {#if isCookie && authHint}
          <p class="text-xs text-text-muted">
            {authHint}
            {#if website}
              {" "}
              <a href={website} target="_blank" rel="noopener noreferrer" class="text-primary underline">
                Open {website.replace(/^https?:\/\//, "")}
              </a>
            {/if}
          </p>
        {/if}
        {#if providerRegions}
          <Select
            label="Region"
            value={region}
            onChange={(e) => (region = e.target.value)}
            options={providerRegions.map((r) => ({ value: r.id, label: r.label }))}
          />
        {/if}
        {#if isCompatible}
          <Input
            label="Default Model"
            value={formData.defaultModel}
            onChange={(e) => (formData = { ...formData, defaultModel: e.target.value })}
            placeholder={isAnthropic ? "claude-3-5-sonnet-latest" : "gpt-4o-mini"}
          />
        {/if}
        {#if isOllamaLocal}
          <p class="text-xs text-text-muted">
            Leave blank to use <code>http://localhost:11434</code>. For remote Ollama, enter the full host URL (e.g. <code>http://192.168.1.10:11434</code>).
          </p>
        {/if}
        {#if validationResult}
          <Badge variant={validationResult === "success" ? "success" : "error"}>
            {validationResult === "success" ? "Valid" : "Invalid"}
          </Badge>
        {/if}
        {#if error}
          <p class="text-xs text-red-500 break-words">{error}</p>
        {/if}
        {#if isCompatible}
          <p class="text-xs text-text-muted">
            Enter the model ID exactly as your compatible endpoint expects it. This model will be saved as the connection default.
          </p>
        {/if}
        {#if isCloudflareAi}
          <div class="bg-sidebar/50 p-4 rounded-lg border border-accent/20">
            <h3 class="font-semibold mb-3 text-sm">Cloudflare Workers AI</h3>
            <Input
              label="Account ID"
              value={cloudflareData.accountId}
              onChange={(e) => (cloudflareData = { ...cloudflareData, accountId: e.target.value })}
              placeholder="abc123def456..."
            />
            <p class="text-xs text-text-muted mt-2">
              Find your Account ID in the right sidebar of <a href="https://dash.cloudflare.com" target="_blank" rel="noopener noreferrer" class="text-primary underline">dash.cloudflare.com</a>
            </p>
          </div>
        {/if}
        {#if usesAwsCredentialForm}
          <div class="bg-sidebar/50 p-4 rounded-lg border border-accent/20">
            <h3 class="font-semibold mb-3 text-sm">AWS Bedrock Credentials</h3>
            <div class="flex flex-col gap-3">
              <Input
                label="AWS Profile (SSO — recommended)"
                value={bedrockData.profile}
                onChange={(e) => (bedrockData = { ...bedrockData, profile: e.target.value })}
                placeholder="my-sso-profile"
              />
              <Input
                label="Region"
                value={bedrockData.region}
                onChange={(e) => (bedrockData = { ...bedrockData, region: e.target.value })}
                placeholder="us-east-1"
              />
            </div>
            <p class="text-xs text-text-muted mt-2">
              Set a profile from <code>~/.aws/config</code> and leave the API key empty, then run
              {" "}<code>aws sso login --profile {bedrockData.profile || "my-sso-profile"}</code>.
              Credentials refresh automatically.
            </p>
            <div class="flex flex-col gap-3 mt-4">
              <Input
                label="Access Key ID (only for static keys)"
                value={bedrockData.accessKeyId}
                onChange={(e) => (bedrockData = { ...bedrockData, accessKeyId: e.target.value })}
                placeholder="AKIA..."
              />
              <Input
                label="Session Token (only for temporary ASIA… keys)"
                type="password"
                value={bedrockData.sessionToken}
                onChange={(e) => (bedrockData = { ...bedrockData, sessionToken: e.target.value })}
                placeholder="FwoGZXIvYXdz..."
              />
            </div>
            <p class="text-xs text-text-muted mt-2">
              For static keys instead: put the AWS <strong>secret</strong> access key in the API Key
              field above and the access key id here. A profile, if set, takes precedence.
            </p>
          </div>
        {/if}
        {#if isAzure}
          <div class="bg-sidebar/50 p-4 rounded-lg border border-accent/20">
            <h3 class="font-semibold mb-3 text-sm">Azure OpenAI Configuration</h3>
            <div class="flex flex-col gap-3">
              <Input
                label="Azure Endpoint"
                value={azureData.azureEndpoint}
                onChange={(e) => (azureData = { ...azureData, azureEndpoint: e.target.value })}
                placeholder="https://your-resource.openai.azure.com"
              />
              <Input
                label="Deployment Name"
                value={azureData.deployment}
                onChange={(e) => (azureData = { ...azureData, deployment: e.target.value })}
                placeholder="gpt-4"
              />
              <Input
                label="API Version"
                value={azureData.apiVersion}
                onChange={(e) => (azureData = { ...azureData, apiVersion: e.target.value })}
                placeholder="2024-10-01-preview"
              />
              <AzureDeploymentPoolFields data={azureData} onChange={(next) => (azureData = next)} />
              <Input
                label="Organization"
                value={azureData.organization}
                onChange={(e) => (azureData = { ...azureData, organization: e.target.value })}
                placeholder="Organization ID"
              />
            </div>
          </div>
        {/if}

        <Input
          label="Priority"
          type="number"
          value={formData.priority}
          onChange={(e) => (formData = { ...formData, priority: Number.parseInt(e.target.value) || 1 })}
        />

        <Select
          label="Proxy Pool"
          value={formData.proxyPoolId}
          onChange={(e) => (formData = { ...formData, proxyPoolId: e.target.value })}
          options={[
            { value: NONE_PROXY_POOL_VALUE, label: "None" },
            ...(proxyPools || []).map((pool) => ({ value: pool.id, label: pool.name })),
          ]}
          placeholder="None"
        />

        {#if (proxyPools || []).length === 0}
          <p class="text-xs text-text-muted">
            No active proxy pools available. Create one in Proxy Pools page first.
          </p>
        {/if}

        <p class="text-xs text-text-muted">
          Legacy manual proxy fields are still accepted by API for backward compatibility.
        </p>

        <div class="flex gap-2">
          <Button
            onClick={handleSubmit}
            fullWidth
            disabled={saving ||
              (!isOllamaLocal && (!formData.name || !isApiKeySatisfied)) ||
              (isCompatible && !formData.defaultModel.trim()) ||
              (isAzure &&
                (!azureData.azureEndpoint ||
                  !azureData.deployment ||
                  !azureData.organization ||
                  (azureData.deploymentMode === "pool" && !azurePool.length))) ||
              (isCloudflareAi && !cloudflareData.accountId)}
          >
            {saving ? "Saving..." : "Save"}
          </Button>
          <Button onClick={onClose} variant="ghost" fullWidth>
            Cancel
          </Button>
        </div>
      {/if}
    </div>
  </Modal>
{/if}
