<script>
  import { goto } from "$app/navigation";
  import { Card, Button, Input, Select, Toggle } from "$lib/shared/components";
  import { AI_PROVIDERS, AUTH_METHODS } from "$lib/shared/constants/providers";

  const providerOptions = Object.values(AI_PROVIDERS).map((p) => ({
    value: p.id,
    label: p.name,
  }));

  const authMethodOptions = Object.values(AUTH_METHODS).map((m) => ({
    value: m.id,
    label: m.name,
  }));

  let loading = $state(false);
  let formData = $state({
    provider: "",
    authMethod: "api_key",
    apiKey: "",
    displayName: "",
    isActive: true,
  });
  let errors = $state({});

  const handleChange = (field, value) => {
    formData = { ...formData, [field]: value };
    if (errors[field]) {
      errors = { ...errors, [field]: null };
    }
  };

  const validate = () => {
    const newErrors = {};
    if (!formData.provider) newErrors.provider = "Please select a provider";
    if (formData.authMethod === "api_key" && !formData.apiKey) {
      newErrors.apiKey = "API Key is required";
    }
    errors = newErrors;
    return Object.keys(newErrors).length === 0;
  };

  const handleSubmit = async (e) => {
    e.preventDefault();
    if (!validate()) return;

    loading = true;
    try {
      const response = await fetch("/api/providers", {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify(formData),
      });

      if (response.ok) {
        goto("/dashboard/providers");
      } else {
        const data = await response.json();
        errors = { submit: data.error || "Failed to create provider" };
      }
    } catch {
      errors = { submit: "An error occurred. Please try again." };
    } finally {
      loading = false;
    }
  };

  const selectedProvider = $derived(AI_PROVIDERS[formData.provider]);
</script>

<div class="max-w-2xl mx-auto">
  <!-- Header -->
  <div class="mb-8">
    <a
      href="/dashboard/providers"
      class="inline-flex items-center gap-1 text-sm text-text-muted hover:text-primary transition-colors mb-4"
    >
      <span class="material-symbols-outlined text-lg">arrow_back</span>
      Back to Providers
    </a>
    <h1 class="text-3xl font-semibold tracking-tight">Add New Provider</h1>
    <p class="text-text-muted mt-2">
      Configure a new AI provider to use with your applications.
    </p>
  </div>

  <!-- Form -->
  <Card>
    <form onsubmit={handleSubmit} class="flex flex-col gap-6">
      <!-- Provider Selection -->
      <Select
        label="Provider"
        options={providerOptions}
        value={formData.provider}
        onChange={(e) => handleChange("provider", e.target.value)}
        placeholder="Select a provider"
        error={errors.provider}
        required
      />

      <!-- Provider Info -->
      {#if selectedProvider}
        <Card.Section class="flex items-center gap-3">
          <div
            class="size-10 rounded-lg flex items-center justify-center bg-bg border border-border"
          >
            <span
              class="material-symbols-outlined text-xl"
              style:color={selectedProvider.color}
            >
              {selectedProvider.icon}
            </span>
          </div>
          <div>
            <p class="font-medium">{selectedProvider.name}</p>
            <p class="text-sm text-text-muted">
              Selected provider
            </p>
          </div>
        </Card.Section>
      {/if}

      <!-- Auth Method -->
      <div class="flex flex-col gap-3">
        <label class="text-sm font-medium">
          Authentication Method <span class="text-red-500">*</span>
        </label>
        <div class="flex gap-3">
          {#each authMethodOptions as method (method.value)}
            <button
              type="button"
              onclick={() => handleChange("authMethod", method.value)}
              class={`flex-1 flex items-center justify-center gap-2 p-4 rounded-lg border transition-all ${
                formData.authMethod === method.value
                  ? "border-brand-500 bg-brand-500/5 text-primary"
                  : "border-border hover:border-brand-500/50"
              }`}
            >
              <span class="material-symbols-outlined">
                {method.value === "api_key" ? "key" : "lock"}
              </span>
              <span class="font-medium">{method.label}</span>
            </button>
          {/each}
        </div>
      </div>

      <!-- API Key Input -->
      {#if formData.authMethod === "api_key"}
        <Input
          label="API Key"
          type="password"
          placeholder="Enter your API key"
          value={formData.apiKey}
          onChange={(e) => handleChange("apiKey", e.target.value)}
          error={errors.apiKey}
          hint="Your API key will be encrypted and stored securely."
          required
        />
      {/if}

      <!-- OAuth2 Button -->
      {#if formData.authMethod === "oauth2"}
        <Card.Section>
          <p class="text-sm text-text-muted mb-4">
            Connect your account using OAuth2 authentication.
          </p>
          <Button type="button" variant="secondary" icon="link">
            Connect with OAuth2
          </Button>
        </Card.Section>
      {/if}

      <!-- Display Name -->
      <Input
        label="Display Name"
        placeholder="e.g., Production API, Dev Environment"
        value={formData.displayName}
        onChange={(e) => handleChange("displayName", e.target.value)}
        hint="Optional. A friendly name to identify this configuration."
      />

      <!-- Active Toggle -->
      <Toggle
        checked={formData.isActive}
        onChange={(checked) => handleChange("isActive", checked)}
        label="Active"
        description="Enable this provider for use in your applications"
      />

      <!-- Error Message -->
      {#if errors.submit}
        <div class="p-4 rounded-lg bg-red-50 dark:bg-red-900/20 border border-red-200 dark:border-red-800 text-red-600 dark:text-red-400 text-sm">
          {errors.submit}
        </div>
      {/if}

      <!-- Actions -->
      <div class="flex gap-3 pt-4 border-t border-border">
        <a href="/dashboard/providers" class="flex-1">
          <Button type="button" variant="ghost" fullWidth>
            Cancel
          </Button>
        </a>
        <Button type="submit" {loading} fullWidth class="flex-1">
          Create Provider
        </Button>
      </div>
    </form>
  </Card>
</div>
