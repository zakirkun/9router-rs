<script>
  import { untrack } from "svelte";
  import Modal from "$lib/shared/components/Modal.svelte";
  import Input from "$lib/shared/components/Input.svelte";
  import Button from "$lib/shared/components/Button.svelte";
  import Badge from "$lib/shared/components/Badge.svelte";
  import { isOpenAICompatibleProvider, isAnthropicCompatibleProvider, AI_PROVIDERS } from "$lib/shared/constants/providers";
  import Select from "$lib/shared/components/Select.svelte";
  import AzureDeploymentPoolFields from "$lib/shared/components/AzureDeploymentPoolFields.svelte";
  import { getAzureDeploymentPool, parseAzureDeploymentNames } from "open-sse/providers/azureDeployment.js";

  let {
    isOpen,
    connection = undefined,
    proxyPools = undefined,
    onSave,
    onClose,
    onReconnect = undefined,
  } = $props();

  let formData = $state({
    name: "",
    priority: 1,
    apiKey: "",
  });
  let azureData = $state({
    azureEndpoint: "",
    apiVersion: "2024-10-01-preview",
    deployment: "",
    deploymentMode: "fixed",
    deploymentNames: "",
    organization: "",
  });
  const azurePool = $derived(parseAzureDeploymentNames(azureData.deploymentNames));
  let cloudflareData = $state({ accountId: "" });
  let awsData = $state({ profile: "", region: "", accessKeyId: "", sessionToken: "" });
  let clearAwsSessionToken = $state(false);
  let region = $state("");
  let testing = $state(false);
  let testResult = $state(null);
  let validating = $state(false);
  let validationResult = $state(null);
  let saving = $state(false);

  $effect(() => {
    const conn = connection;
    const open = isOpen;
    void open;
    untrack(() => {
      if (conn) {
        formData = {
          name: conn.name || "",
          priority: conn.priority || 1,
          apiKey: "",
        };
        // Load Azure-specific data if present
        if (conn.provider === "azure" && conn.providerSpecificData) {
          azureData = {
            azureEndpoint: conn.providerSpecificData.azureEndpoint || "",
            apiVersion: conn.providerSpecificData.apiVersion || "2024-10-01-preview",
            deployment: conn.providerSpecificData.deployment || "",
            deploymentMode: conn.providerSpecificData.deploymentMode === "pool" ? "pool" : "fixed",
            deploymentNames: getAzureDeploymentPool(conn.providerSpecificData).join(", "),
            organization: conn.providerSpecificData.organization || "",
          };
        }
        if (conn.provider === "cloudflare-ai" && conn.providerSpecificData) {
          cloudflareData = { accountId: conn.providerSpecificData.accountId || "" };
        }
        if (AI_PROVIDERS?.[conn.provider]?.credentialForm === "aws") {
          const psd = conn.providerSpecificData || {};
          awsData = {
            profile: psd.profile || "",
            region: psd.region || "",
            accessKeyId: psd.accessKeyId || "",
            sessionToken: "",
          };
          clearAwsSessionToken = false;
        }
        // Load region for providers that support it (e.g. xiaomi-tokenplan)
        const providerCfg = AI_PROVIDERS?.[conn.provider];
        if (providerCfg?.regions) {
          const savedRegion = conn.providerSpecificData?.region || providerCfg.defaultRegion || providerCfg.regions[0]?.id || "";
          region = savedRegion;
        }
        testResult = null;
        validationResult = null;
      }
    });
  });

  const isOAuth = $derived(connection?.authType === "oauth");
  const isAzure = $derived(connection?.provider === "azure");
  const isCloudflareAi = $derived(connection?.provider === "cloudflare-ai");
  const usesAwsCredentialForm = $derived(AI_PROVIDERS?.[connection?.provider]?.credentialForm === "aws");
  const isCompatible = $derived(
    connection
      ? (isOpenAICompatibleProvider(connection.provider) || isAnthropicCompatibleProvider(connection.provider))
      : false
  );
  const providerRegions = $derived(connection ? (AI_PROVIDERS?.[connection.provider]?.regions || null) : null);

  // Build providerSpecificData for region-aware providers
  const buildRegionSpecificData = () => {
    if (providerRegions && region) return { ...((connection?.providerSpecificData) || {}), region };
    return undefined;
  };

  // The server keeps a saved session token when this password field is blank. Other empty
  // fields still clear their saved values so a profile can be switched to static keys.
  const buildAwsSpecificData = () => ({
    profile: awsData.profile.trim(),
    region: awsData.region.trim(),
    accessKeyId: awsData.accessKeyId.trim(),
    sessionToken: clearAwsSessionToken ? null : awsData.sessionToken.trim(),
  });

  const handleTest = async () => {
    if (!connection?.provider) return;
    testing = true;
    testResult = null;
    try {
      const res = await fetch(`/api/providers/${connection.id}/test`, { method: "POST" });
      const data = await res.json();
      testResult = data.valid ? "success" : "failed";
    } catch {
      testResult = "failed";
    } finally {
      testing = false;
    }
  };

  const handleValidate = async () => {
    if (!connection?.provider || !formData.apiKey) return;
    validating = true;
    validationResult = null;
    try {
      const res = await fetch("/api/providers/validate", {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({
          provider: connection.provider,
          apiKey: formData.apiKey,
          ...(isAzure ? { providerSpecificData: azureData } : {}),
          ...(isCloudflareAi ? { providerSpecificData: cloudflareData } : {}),
          ...(usesAwsCredentialForm ? { providerSpecificData: buildAwsSpecificData() } : {}),
          ...(providerRegions ? { providerSpecificData: buildRegionSpecificData() } : {}),
        }),
      });
      const data = await res.json();
      validationResult = data.valid ? "success" : "failed";
    } catch {
      validationResult = "failed";
    } finally {
      validating = false;
    }
  };

  const handleSubmit = async () => {
    if (!connection) return;
    saving = true;
    try {
      const updates = {
        name: formData.name,
        priority: formData.priority,
      };
      if (!isOAuth && formData.apiKey) {
        updates.apiKey = formData.apiKey;
        let isValid = validationResult === "success";
        if (!isValid) {
          try {
            validating = true;
            validationResult = null;
            const res = await fetch("/api/providers/validate", {
              method: "POST",
              headers: { "Content-Type": "application/json" },
              body: JSON.stringify({
                provider: connection.provider,
                apiKey: formData.apiKey,
                ...(isAzure ? { providerSpecificData: azureData } : {}),
                ...(isCloudflareAi ? { providerSpecificData: cloudflareData } : {}),
                ...(usesAwsCredentialForm ? { providerSpecificData: buildAwsSpecificData() } : {}),
                ...(providerRegions ? { providerSpecificData: buildRegionSpecificData() } : {}),
              }),
            });
            const data = await res.json();
            isValid = !!data.valid;
            validationResult = isValid ? "success" : "failed";
          } catch {
            validationResult = "failed";
          } finally {
            validating = false;
          }
        }
        if (isValid) {
          updates.testStatus = "active";
          updates.lastError = null;
          updates.lastErrorAt = null;
        }
      }

      // Add Azure-specific data if this is an Azure connection
      if (isAzure) {
        updates.providerSpecificData = {
          ...connection.providerSpecificData,
          azureEndpoint: azureData.azureEndpoint,
          apiVersion: azureData.apiVersion,
          deployment: azureData.deployment,
          deploymentMode: azureData.deploymentMode,
          ...(azureData.deploymentMode === "pool" ? { enabledModels: azurePool } : {}),
          ...(azureData.deploymentMode === "fixed" && connection.providerSpecificData?.deploymentMode === "pool" ? { enabledModels: [] } : {}),
          organization: azureData.organization,
        };
      }
      if (isCloudflareAi) {
        updates.providerSpecificData = { accountId: cloudflareData.accountId };
      }
      if (usesAwsCredentialForm) {
        updates.providerSpecificData = buildAwsSpecificData();
      }
      // Persist updated region for region-aware providers
      if (providerRegions && region) {
        updates.providerSpecificData = buildRegionSpecificData();
      }

      await onSave(updates);
    } finally {
      saving = false;
    }
  };
</script>

{#if connection}
  <Modal {isOpen} title="Edit Connection" {onClose}>
    <div class="flex flex-col gap-4">
      <Input
        label="Name"
        value={formData.name}
        onChange={(e) => (formData = { ...formData, name: e.target.value })}
        placeholder={isOAuth ? "Account name" : "Production Key"}
      />
      {#if isOAuth && connection.email}
        <div class="bg-sidebar/50 p-3 rounded-lg">
          <p class="text-sm text-text-muted mb-1">Email</p>
          <p class="font-medium">{connection.email}</p>
        </div>
      {/if}
      <Input
        label="Priority"
        type="number"
        value={formData.priority}
        onChange={(e) => (formData = { ...formData, priority: Number.parseInt(e.target.value, 10) || 1 })}
      />

      {#if !isOAuth}
        <div class="flex gap-2">
          <Input
            label="API Key"
            type="password"
            value={formData.apiKey}
            onChange={(e) => (formData = { ...formData, apiKey: e.target.value })}
            placeholder="Enter new API key"
            hint="Leave blank to keep the current API key."
            class="flex-1"
          />
          <div class="pt-6">
            <Button onClick={handleValidate} disabled={!formData.apiKey || validating || saving} variant="secondary">
              {validating ? "Checking..." : "Check"}
            </Button>
          </div>
        </div>
        {#if validationResult}
          <Badge variant={validationResult === "success" ? "success" : "error"}>
            {validationResult === "success" ? "Valid" : "Invalid"}
          </Badge>
        {/if}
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
              hint="Your Azure OpenAI resource endpoint URL"
            />
            <Input
              label="Deployment Name"
              value={azureData.deployment}
              onChange={(e) => (azureData = { ...azureData, deployment: e.target.value })}
              placeholder="gpt-4"
              hint="The deployment name in your Azure resource"
            />
            <Input
              label="API Version"
              value={azureData.apiVersion}
              onChange={(e) => (azureData = { ...azureData, apiVersion: e.target.value })}
              placeholder="2024-10-01-preview"
              hint="Azure OpenAI API version to use"
            />
            <AzureDeploymentPoolFields data={azureData} onChange={(next) => (azureData = next)} />
            <Input
              label="Organization"
              value={azureData.organization}
              onChange={(e) => (azureData = { ...azureData, organization: e.target.value })}
              placeholder="Organization ID"
              hint="Required for billing"
            />
          </div>
        </div>
      {/if}

      {#if usesAwsCredentialForm}
        <div class="bg-sidebar/50 p-4 rounded-lg border border-accent/20">
          <h3 class="font-semibold mb-3 text-sm">AWS Bedrock Credentials</h3>
          <div class="flex flex-col gap-3">
            <Input
              label="AWS Profile (SSO — recommended)"
              value={awsData.profile}
              onChange={(e) => (awsData = { ...awsData, profile: e.target.value })}
              placeholder="my-sso-profile"
              hint="Clear this to use static keys instead; a profile takes precedence."
            />
            <Input
              label="Region"
              value={awsData.region}
              onChange={(e) => (awsData = { ...awsData, region: e.target.value })}
              placeholder="us-east-1"
            />
            <Input
              label="Access Key ID (only for static keys)"
              value={awsData.accessKeyId}
              onChange={(e) => (awsData = { ...awsData, accessKeyId: e.target.value })}
              placeholder="AKIA..."
            />
            <Input
              label="Session Token (only for temporary ASIA… keys)"
              type="password"
              value={awsData.sessionToken}
              onChange={(e) => (awsData = { ...awsData, sessionToken: e.target.value })}
              placeholder="FwoGZXIvYXdz..."
              hint="Leave blank to keep the saved token. Enter a new token to replace it."
              disabled={clearAwsSessionToken}
            />
            <label class="flex items-center gap-2 text-sm text-text-muted">
              <input
                type="checkbox"
                checked={clearAwsSessionToken}
                onchange={(e) => {
                  clearAwsSessionToken = e.target.checked;
                  if (e.target.checked) awsData = { ...awsData, sessionToken: "" };
                }}
              />
              Remove saved session token
            </label>
          </div>
        </div>
      {/if}

      {#if providerRegions}
        <Select
          label="Region"
          value={region}
          onChange={(e) => (region = e.target.value)}
          options={providerRegions.map((r) => ({ value: r.id, label: r.label }))}
        />
      {/if}

      {#if !isCompatible && !isAzure && !isCloudflareAi}
        <div class="flex items-center gap-3">
          <Button onClick={handleTest} variant="secondary" disabled={testing}>
            {testing ? "Testing..." : "Test Connection"}
          </Button>
          {#if isOAuth && onReconnect}
            <Button onClick={() => onReconnect(connection)} variant="secondary" icon="sync" disabled={saving}>
              Reconnect
            </Button>
          {/if}
          {#if testResult}
            <Badge variant={testResult === "success" ? "success" : "error"}>
              {testResult === "success" ? "Valid" : "Failed"}
            </Badge>
          {/if}
        </div>
      {/if}

      <div class="flex gap-2">
        <Button onClick={handleSubmit} fullWidth disabled={saving || (isAzure && azureData.deploymentMode === "pool" && !azurePool.length)}>
          {saving ? "Saving..." : "Save"}
        </Button>
        <Button onClick={onClose} variant="ghost" fullWidth>Cancel</Button>
      </div>
    </div>
  </Modal>
{/if}
