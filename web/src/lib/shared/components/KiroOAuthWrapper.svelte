<script>
  import OAuthModal from "./OAuthModal.svelte";
  import KiroAuthModal from "./KiroAuthModal.svelte";
  import KiroSocialOAuthModal from "./KiroSocialOAuthModal.svelte";

  /**
   * Kiro OAuth Wrapper
   * Orchestrates between method selection, device code flow, and social login flow
   */
  let {
    isOpen = false,
    providerInfo = undefined,
    onSuccess = undefined,
    onClose = undefined,
  } = $props();

  let authMethod = $state(null); // null | "builder-id" | "idc" | "social" | "import"
  let socialProvider = $state(null); // "google" | "github"
  let idcConfig = $state(null);

  const handleMethodSelect = (method, config) => {
    if (method === "builder-id") {
      // Use device code flow (AWS Builder ID)
      authMethod = "builder-id";
    } else if (method === "idc") {
      // Use device code flow with IDC config
      authMethod = "idc";
      idcConfig = config;
    } else if (method === "social") {
      // Use social login with manual callback
      authMethod = "social";
      socialProvider = config.provider;
    } else if (method === "import" || method === "api-key") {
      // Import / API-key handled in KiroAuthModal, just close
      onSuccess?.();
    }
  };

  const handleBack = () => {
    authMethod = null;
    socialProvider = null;
    idcConfig = null;
  };

  const handleSocialSuccess = () => {
    authMethod = null;
    socialProvider = null;
    onSuccess?.();
    onClose?.(); // Close modal after success
  };

  const handleDeviceSuccess = () => {
    authMethod = null;
    idcConfig = null;
    onSuccess?.();
    onClose?.(); // Close modal after success
  };
</script>

<!-- Show method selection first -->
{#if !authMethod}
  <KiroAuthModal
    {isOpen}
    onMethodSelect={handleMethodSelect}
    {onClose}
  />
{:else if authMethod === "builder-id" || authMethod === "idc"}
  <!-- Show device code flow (Builder ID or IDC) -->
  <OAuthModal
    {isOpen}
    provider="kiro"
    {providerInfo}
    onSuccess={handleDeviceSuccess}
    onClose={handleBack}
    {idcConfig}
  />
{:else if authMethod === "social" && socialProvider}
  <!-- Show social login flow (Google/GitHub with manual callback) -->
  <KiroSocialOAuthModal
    {isOpen}
    provider={socialProvider}
    onSuccess={handleSocialSuccess}
    onClose={handleBack}
  />
{/if}
