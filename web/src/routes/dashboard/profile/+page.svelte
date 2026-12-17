<script>
  import { onMount } from "svelte";
  import { Card, Button, Toggle, Input, ConfirmModal } from "$lib/shared/components";
  import Modal from "$lib/shared/components/Modal.svelte";
  import LanguageSwitcher from "$lib/shared/components/LanguageSwitcher.svelte";
  import { useTheme } from "$lib/shared/hooks/useTheme.svelte.js";
  import { cn } from "$lib/shared/utils/cn";
  import { APP_CONFIG } from "$lib/shared/constants/config";
  import { getPreferredLocale } from "$lib/i18n/preference";
  import { LOCALE_FLAGS } from "$lib/shared/constants/locales";

  const themeState = useTheme();

  let locale = $state("en");
  let langOpen = $state(false);
  let shutdownOpen = $state(false);
  let isShuttingDown = $state(false);
  let settings = $state({ fallbackStrategy: "fill-first" });
  let loading = $state(true);
  let passwords = $state({ current: "", new: "", confirm: "" });
  let passStatus = $state({ type: "", message: "" });
  let passLoading = $state(false);
  let dbLoading = $state(false);
  let dbStatus = $state({ type: "", message: "" });
  let dbAuth = $state({ open: false, mode: "", password: "" });
  let pendingImportFile = null;

  let oidcForm = $state({
    authMode: "password",
    oidcIssuerUrl: "",
    oidcClientId: "",
    oidcScopes: "openid profile email",
    oidcLoginLabel: "Sign in with OIDC",
  });
  let oidcClientSecret = $state("");
  let oidcStatus = $state({ type: "", message: "" });
  let oidcLoading = $state(false);
  let oidcTestLoading = $state(false);
  let oidcTestStatus = $state({ type: "", message: "" });
  let oidcExpanded = $state(false);

  const origin = typeof window !== "undefined" ? window.location.origin : "";
  const oidcRedirectUri = origin ? `${origin}/api/auth/oidc/callback` : "/api/auth/oidc/callback";
  const samlAcsUrl = origin ? `${origin}/api/auth/saml/acs` : "/api/auth/saml/acs";
  const samlMetadataUrl = origin ? `${origin}/api/auth/saml/metadata` : "/api/auth/saml/metadata";

  // SAML State
  let ssoTypeTab = $state("saml");
  let samlForm = $state({
    samlEntryPoint: "",
    samlIssuer: "urn:9router:sp",
    samlCert: "",
    samlLoginLabel: "Sign in with SAML SSO",
    samlAttributeEmail: "email",
    samlAttributeName: "name",
  });
  let samlStatus = $state({ type: "", message: "" });
  let samlLoading = $state(false);
  let samlTestLoading = $state(false);
  let samlTestStatus = $state({ type: "", message: "" });
  let showSamlGuide = $state(false);
  let idpMetadataFileEl = $state(null);
  let certFileEl = $state(null);

  let importFileEl = $state(null);
  let proxyForm = $state({
    outboundProxyEnabled: false,
    outboundProxyUrl: "",
    outboundNoProxy: "",
  });
  let proxyStatus = $state({ type: "", message: "" });
  let proxyLoading = $state(false);
  let proxyTestLoading = $state(false);

  let isRemoteHost = $state(false);

  onMount(() => {
    locale = getPreferredLocale();
    if (typeof window !== "undefined") {
      isRemoteHost = !["localhost", "127.0.0.1", "::1"].includes(window.location.hostname);
    }

    fetch("/api/settings")
      .then((res) => res.json())
      .then((data) => {
        settings = data;
        oidcForm = {
          authMode: data?.authMode || "password",
          oidcIssuerUrl: data?.oidcIssuerUrl || "",
          oidcClientId: data?.oidcClientId || "",
          oidcScopes: data?.oidcScopes || "openid profile email",
          oidcLoginLabel: data?.oidcLoginLabel || "Sign in with OIDC",
        };
        oidcClientSecret = "";
        ssoTypeTab = data?.ssoType || "saml";
        samlForm = {
          samlEntryPoint: data?.samlEntryPoint || "",
          samlIssuer: data?.samlIssuer || "urn:9router:sp",
          samlCert: data?.samlCert || "",
          samlLoginLabel: data?.samlLoginLabel || "Sign in with SAML SSO",
          samlAttributeEmail: data?.samlAttributeEmail || "email",
          samlAttributeName: data?.samlAttributeName || "name",
        };
        if (
          data?.authMode === "sso" ||
          data?.authMode === "saml" ||
          data?.authMode === "oidc" ||
          data?.authMode === "both"
        ) {
          oidcExpanded = true;
        }
        proxyForm = {
          outboundProxyEnabled: data?.outboundProxyEnabled === true,
          outboundProxyUrl: data?.outboundProxyUrl || "",
          outboundNoProxy: data?.outboundNoProxy || "",
        };
        loading = false;
      })
      .catch((err) => {
        console.error("Failed to fetch settings:", err);
        loading = false;
      });
  });

  async function updateOutboundProxy(e) {
    e.preventDefault();
    if (settings.outboundProxyEnabled !== true) return;
    proxyLoading = true;
    proxyStatus = { type: "", message: "" };

    try {
      const res = await fetch("/api/settings", {
        method: "PATCH",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({
          outboundProxyUrl: proxyForm.outboundProxyUrl,
          outboundNoProxy: proxyForm.outboundNoProxy,
        }),
      });

      const data = await res.json();
      if (res.ok) {
        settings = { ...settings, ...data };
        proxyStatus = { type: "success", message: "Proxy settings applied" };
      } else {
        proxyStatus = { type: "error", message: data.error || "Failed to update proxy settings" };
      }
    } catch {
      proxyStatus = { type: "error", message: "An error occurred" };
    } finally {
      proxyLoading = false;
    }
  }

  async function testOutboundProxy() {
    if (settings.outboundProxyEnabled !== true) return;

    const proxyUrl = (proxyForm.outboundProxyUrl || "").trim();
    if (!proxyUrl) {
      proxyStatus = { type: "error", message: "Please enter a Proxy URL to test" };
      return;
    }

    proxyTestLoading = true;
    proxyStatus = { type: "", message: "" };

    try {
      const res = await fetch("/api/settings/proxy-test", {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({ proxyUrl }),
      });

      const data = await res.json();
      if (res.ok && data?.ok) {
        proxyStatus = {
          type: "success",
          message: `Proxy test OK (${data.status}) in ${data.elapsedMs}ms`,
        };
      } else {
        proxyStatus = {
          type: "error",
          message: data?.error || "Proxy test failed",
        };
      }
    } catch {
      proxyStatus = { type: "error", message: "An error occurred" };
    } finally {
      proxyTestLoading = false;
    }
  }

  async function updateOutboundProxyEnabled(outboundProxyEnabled) {
    proxyLoading = true;
    proxyStatus = { type: "", message: "" };

    try {
      const res = await fetch("/api/settings", {
        method: "PATCH",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({ outboundProxyEnabled }),
      });

      const data = await res.json();
      if (res.ok) {
        settings = { ...settings, ...data };
        proxyForm = { ...proxyForm, outboundProxyEnabled: data?.outboundProxyEnabled === true };
        proxyStatus = {
          type: "success",
          message: outboundProxyEnabled ? "Proxy enabled" : "Proxy disabled",
        };
      } else {
        proxyStatus = { type: "error", message: data.error || "Failed to update proxy settings" };
      }
    } catch {
      proxyStatus = { type: "error", message: "An error occurred" };
    } finally {
      proxyLoading = false;
    }
  }

  async function handlePasswordChange(e) {
    e.preventDefault();
    if (passwords.new !== passwords.confirm) {
      passStatus = { type: "error", message: "Passwords do not match" };
      return;
    }

    passLoading = true;
    passStatus = { type: "", message: "" };

    try {
      const res = await fetch("/api/settings", {
        method: "PATCH",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({
          currentPassword: passwords.current,
          newPassword: passwords.new,
        }),
      });

      const data = await res.json();

      if (res.ok) {
        passStatus = { type: "success", message: "Password updated successfully" };
        passwords = { current: "", new: "", confirm: "" };
      } else {
        passStatus = { type: "error", message: data.error || "Failed to update password" };
      }
    } catch {
      passStatus = { type: "error", message: "An error occurred" };
    } finally {
      passLoading = false;
    }
  }

  async function updateFallbackStrategy(strategy) {
    try {
      const res = await fetch("/api/settings", {
        method: "PATCH",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({ fallbackStrategy: strategy }),
      });
      if (res.ok) {
        settings = { ...settings, fallbackStrategy: strategy };
      }
    } catch (err) {
      console.error("Failed to update settings:", err);
    }
  }

  async function updateComboStrategy(strategy) {
    try {
      const res = await fetch("/api/settings", {
        method: "PATCH",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({ comboStrategy: strategy }),
      });
      if (res.ok) {
        settings = { ...settings, comboStrategy: strategy };
      }
    } catch (err) {
      console.error("Failed to update combo strategy:", err);
    }
  }

  async function updateStickyLimit(limit) {
    const numLimit = parseInt(limit);
    if (isNaN(numLimit) || numLimit < 1) return;

    try {
      const res = await fetch("/api/settings", {
        method: "PATCH",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({ stickyRoundRobinLimit: numLimit }),
      });
      if (res.ok) {
        settings = { ...settings, stickyRoundRobinLimit: numLimit };
      }
    } catch (err) {
      console.error("Failed to update sticky limit:", err);
    }
  }

  async function updateComboStickyLimit(limit) {
    const numLimit = parseInt(limit);
    if (isNaN(numLimit) || numLimit < 1) return;

    try {
      const res = await fetch("/api/settings", {
        method: "PATCH",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({ comboStickyRoundRobinLimit: numLimit }),
      });
      if (res.ok) {
        settings = { ...settings, comboStickyRoundRobinLimit: numLimit };
      }
    } catch (err) {
      console.error("Failed to update combo sticky limit:", err);
    }
  }

  async function updateRequireLogin(requireLogin) {
    try {
      const res = await fetch("/api/settings", {
        method: "PATCH",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({ requireLogin }),
      });
      if (res.ok) {
        settings = { ...settings, requireLogin };
      }
    } catch (err) {
      console.error("Failed to update require login:", err);
    }
  }

  function updateOidcForm(field, value) {
    oidcForm = { ...oidcForm, [field]: value };
  }

  async function saveOidcSettings(authMode = oidcForm.authMode || "password") {
    const issuerUrl = oidcForm.oidcIssuerUrl.trim();
    const clientId = oidcForm.oidcClientId.trim();
    const scopes = oidcForm.oidcScopes.trim();
    const loginLabel = oidcForm.oidcLoginLabel.trim();
    const secret = oidcClientSecret.trim();

    if (authMode !== "password" && (!issuerUrl || !clientId || !secret) && !settings.oidcConfigured) {
      oidcStatus = { type: "error", message: "Issuer URL, client ID, and client secret are required to enable OIDC." };
      return;
    }

    oidcLoading = true;
    oidcStatus = { type: "", message: "" };
    oidcTestStatus = { type: "", message: "" };

    try {
      const payload = {
        authMode,
        ssoType: "oidc",
        oidcIssuerUrl: issuerUrl,
        oidcClientId: clientId,
        oidcScopes: scopes || "openid profile email",
        oidcLoginLabel: loginLabel || "Sign in with OIDC",
      };
      if (secret) {
        payload.oidcClientSecret = secret;
      }

      const res = await fetch("/api/settings", {
        method: "PATCH",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify(payload),
      });

      const data = await res.json();
      if (res.ok) {
        settings = { ...settings, ...data };
        oidcForm = {
          authMode: data?.authMode || authMode,
          oidcIssuerUrl: data?.oidcIssuerUrl || issuerUrl,
          oidcClientId: data?.oidcClientId || clientId,
          oidcScopes: data?.oidcScopes || scopes || "openid profile email",
          oidcLoginLabel: data?.oidcLoginLabel || loginLabel || "Sign in with OIDC",
        };
        oidcClientSecret = "";
        oidcStatus = {
          type: "success",
          message:
            authMode === "oidc"
              ? "OIDC login enabled"
              : authMode === "both"
                ? "Password and OIDC login enabled"
                : "OIDC settings saved",
        };
      } else {
        oidcStatus = { type: "error", message: data.error || "Failed to save OIDC settings" };
      }
    } catch {
      oidcStatus = { type: "error", message: "An error occurred" };
    } finally {
      oidcLoading = false;
    }
  }

  async function testOidcConnection() {
    const issuerUrl = oidcForm.oidcIssuerUrl.trim();
    const clientId = oidcForm.oidcClientId.trim();
    const scopes = oidcForm.oidcScopes.trim();
    const secret = oidcClientSecret.trim();

    if (!issuerUrl || !clientId) {
      oidcTestStatus = { type: "error", message: "Issuer URL and client ID are required to test the connection." };
      return;
    }

    oidcTestLoading = true;
    oidcStatus = { type: "", message: "" };
    oidcTestStatus = { type: "", message: "" };

    try {
      const saveRes = await fetch("/api/settings", {
        method: "PATCH",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({
          authMode: oidcForm.authMode || settings.authMode || "password",
          oidcIssuerUrl: issuerUrl,
          oidcClientId: clientId,
          oidcScopes: scopes || "openid profile email",
          oidcLoginLabel: oidcForm.oidcLoginLabel.trim() || "Sign in with OIDC",
          ...(secret ? { oidcClientSecret: secret } : {}),
        }),
      });

      const saved = await saveRes.json().catch(() => ({}));
      if (!saveRes.ok) {
        oidcTestStatus = {
          type: "error",
          message: saved.error || "Failed to save OIDC settings before testing",
        };
        return;
      }

      const res = await fetch("/api/auth/oidc/test", {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({
          issuerUrl: saved.oidcIssuerUrl || issuerUrl,
          clientId: saved.oidcClientId || clientId,
          scopes: saved.oidcScopes || scopes || "openid profile email",
        }),
      });

      const data = await res.json().catch(() => ({}));
      if (res.ok && data?.ok) {
        const statusMessage = data.clientSecretTested
          ? data.clientSecretValid === true
            ? `Connection OK. Discovery loaded from ${data.issuerUrl}. Client secret validated too.`
            : `Connection OK. Discovery loaded from ${data.issuerUrl}. Client secret was not checked.`
          : `Connection OK. Discovery loaded from ${data.issuerUrl}.`;
        oidcTestStatus = {
          type: "success",
          message: statusMessage,
        };
      } else {
        oidcTestStatus = { type: "error", message: data.error || "OIDC connection test failed" };
      }
    } catch {
      oidcTestStatus = { type: "error", message: "An error occurred" };
    } finally {
      oidcTestLoading = false;
    }
  }

  function updateSamlForm(field, value) {
    samlForm = { ...samlForm, [field]: value };
  }

  function handleIdpMetadataUpload(event) {
    const file = event.target.files?.[0];
    if (idpMetadataFileEl) idpMetadataFileEl.value = "";
    if (!file) return;

    const reader = new FileReader();
    reader.onload = (e) => {
      try {
        const xmlText = e.target?.result || "";
        const parser = new DOMParser();
        const doc = parser.parseFromString(String(xmlText), "text/xml");
        const parserError = doc.querySelector("parsererror");
        if (parserError) {
          samlStatus = { type: "error", message: "Unable to parse valid SAML IdP metadata from XML file" };
          return;
        }

        const entityID = doc.documentElement.getAttribute("entityID") || "";
        const ssoNodes = Array.from(doc.querySelectorAll("SingleSignOnService, *|SingleSignOnService"));
        let ssoUrl = "";
        for (const node of ssoNodes) {
          const binding = node.getAttribute("Binding") || "";
          const location = node.getAttribute("Location") || "";
          if (location) {
            ssoUrl = location;
            if (binding.includes("HTTP-Redirect")) break;
          }
        }

        const certNodes = Array.from(doc.querySelectorAll("X509Certificate, *|X509Certificate"));
        let certStr = "";
        if (certNodes.length > 0) {
          certStr = certNodes[0].textContent.trim();
        }

        samlForm = {
          ...samlForm,
          samlEntryPoint: ssoUrl || samlForm.samlEntryPoint,
          samlIssuer: samlForm.samlIssuer || "urn:9router:sp",
          samlCert: certStr || samlForm.samlCert,
        };

        samlStatus = {
          type: "success",
          message: `IdP Metadata imported! (SSO URL: ${ssoUrl ? "found" : "not found"}, EntityID: ${entityID ? "found" : "not found"}, Cert: ${certStr ? "found" : "not found"})`,
        };
      } catch {
        samlStatus = { type: "error", message: "Error reading IdP Metadata XML file" };
      }
    };
    reader.readAsText(file);
  }

  function handleCertFileUpload(event) {
    const file = event.target.files?.[0];
    if (certFileEl) certFileEl.value = "";
    if (!file) return;

    const reader = new FileReader();
    reader.onload = (e) => {
      const text = String(e.target?.result || "");
      samlForm = { ...samlForm, samlCert: text.trim() };
      samlStatus = { type: "success", message: "Certificate file loaded into configuration." };
    };
    reader.readAsText(file);
  }

  async function saveSamlSettings(targetAuthMode = oidcForm.authMode || "password") {
    samlLoading = true;
    samlStatus = { type: "", message: "" };
    samlTestStatus = { type: "", message: "" };

    try {
      const payload = {
        authMode: targetAuthMode,
        ssoType: "saml",
        samlEntryPoint: samlForm.samlEntryPoint.trim(),
        samlIssuer: samlForm.samlIssuer.trim() || "urn:9router:sp",
        samlCert: samlForm.samlCert.trim(),
        samlLoginLabel: samlForm.samlLoginLabel.trim() || "Sign in with SAML SSO",
        samlAttributeEmail: samlForm.samlAttributeEmail.trim() || "email",
        samlAttributeName: samlForm.samlAttributeName.trim() || "name",
      };

      const res = await fetch("/api/settings", {
        method: "PATCH",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify(payload),
      });

      const data = await res.json();
      if (res.ok) {
        settings = { ...settings, ...data };
        samlForm = {
          samlEntryPoint: data?.samlEntryPoint || payload.samlEntryPoint,
          samlIssuer: data?.samlIssuer || payload.samlIssuer,
          samlCert: data?.samlCert || payload.samlCert,
          samlLoginLabel: data?.samlLoginLabel || payload.samlLoginLabel,
          samlAttributeEmail: data?.samlAttributeEmail || payload.samlAttributeEmail,
          samlAttributeName: data?.samlAttributeName || payload.samlAttributeName,
        };
        samlStatus = {
          type: "success",
          message:
            targetAuthMode === "sso" || targetAuthMode === "saml"
              ? "SAML SSO login enabled"
              : targetAuthMode === "both"
                ? "Password and SAML SSO login enabled"
                : "SAML 2.0 settings saved",
        };
      } else {
        samlStatus = { type: "error", message: data.error || "Failed to save SAML settings" };
      }
    } catch {
      samlStatus = { type: "error", message: "An error occurred while saving SAML settings" };
    } finally {
      samlLoading = false;
    }
  }

  async function testSamlConnection() {
    samlTestLoading = true;
    samlStatus = { type: "", message: "" };
    samlTestStatus = { type: "", message: "" };

    try {
      const res = await fetch("/api/auth/saml/test", {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({
          samlEntryPoint: samlForm.samlEntryPoint.trim(),
          samlIssuer: samlForm.samlIssuer.trim(),
          samlCert: samlForm.samlCert.trim(),
        }),
      });

      const data = await res.json();
      if (res.ok && data.ok) {
        samlTestStatus = { type: "success", message: data.message || "SAML configuration verified!" };
      } else {
        samlTestStatus = { type: "error", message: data.error || "SAML configuration test failed" };
      }
    } catch {
      samlTestStatus = { type: "error", message: "An error occurred while testing SAML configuration" };
    } finally {
      samlTestLoading = false;
    }
  }

  async function updateObservabilityEnabled(enabled) {
    try {
      const res = await fetch("/api/settings", {
        method: "PATCH",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({ enableObservability: enabled }),
      });
      if (res.ok) {
        settings = { ...settings, enableObservability: enabled };
      }
    } catch (err) {
      console.error("Failed to update enableObservability:", err);
    }
  }

  async function reloadSettings() {
    try {
      const res = await fetch("/api/settings");
      if (!res.ok) return;
      const data = await res.json();
      settings = data;
    } catch (err) {
      console.error("Failed to reload settings:", err);
    }
  }

  async function handleExportDatabase(password) {
    dbLoading = true;
    dbStatus = { type: "", message: "" };
    try {
      const res = await fetch("/api/settings/database", {
        headers: { "x-9r-password": password },
      });
      if (!res.ok) {
        const data = await res.json().catch(() => ({}));
        throw new Error(data.error || "Failed to export database");
      }

      const payload = await res.json();
      const content = JSON.stringify(payload, null, 2);
      const blob = new Blob([content], { type: "application/json" });
      const url = URL.createObjectURL(blob);
      const anchor = document.createElement("a");
      const stamp = new Date().toISOString().replace(/[.:]/g, "-");
      anchor.href = url;
      anchor.download = `9router-backup-${stamp}.json`;
      document.body.appendChild(anchor);
      anchor.click();
      document.body.removeChild(anchor);
      URL.revokeObjectURL(url);

      dbStatus = { type: "success", message: "Database backup downloaded" };
    } catch (err) {
      dbStatus = { type: "error", message: err.message || "Failed to export database" };
    } finally {
      dbLoading = false;
    }
  }

  function handleImportDatabase(event) {
    const file = event.target.files?.[0];
    if (importFileEl) importFileEl.value = "";
    if (!file) return;
    pendingImportFile = file;
    dbStatus = { type: "", message: "" };
    dbAuth = { open: true, mode: "import", password: "" };
  }

  async function runImportDatabase(password) {
    const file = pendingImportFile;
    if (!file) return;
    dbLoading = true;
    try {
      const raw = await file.text();
      const payload = JSON.parse(raw);

      const res = await fetch("/api/settings/database", {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({ ...payload, password }),
      });

      const data = await res.json().catch(() => ({}));
      if (!res.ok) {
        throw new Error(data.error || "Failed to import database");
      }

      await reloadSettings();
      dbStatus = { type: "success", message: "Database imported successfully" };
    } catch (err) {
      dbStatus = { type: "error", message: err.message || "Invalid backup file" };
    } finally {
      pendingImportFile = null;
      dbLoading = false;
    }
  }

  // Confirm password modal, then run export or import.
  async function handleDbAuthConfirm() {
    const { mode, password } = dbAuth;
    dbAuth = { open: false, mode: "", password: "" };
    if (mode === "export") await handleExportDatabase(password);
    else if (mode === "import") await runImportDatabase(password);
  }

  const observabilityEnabled = $derived(settings.enableObservability === true);

  async function handleShutdown() {
    isShuttingDown = true;
    try {
      await fetch("/api/version/shutdown", { method: "POST" });
    } catch {
      // Expected to fail as server shuts down; ignore error
    }
    isShuttingDown = false;
    shutdownOpen = false;
  }

  async function handleLogout() {
    try {
      const res = await fetch("/api/auth/logout", { method: "POST" });
      if (res.ok) {
        window.location.assign("/login");
      }
    } catch (err) {
      console.error("Failed to logout:", err);
    }
  }

  const authModeOptions = $derived([
    {
      value: "password",
      title: "Password only",
      desc: "Keep legacy password login.",
    },
    {
      value: "sso",
      title: `${ssoTypeTab === "saml" ? "SAML" : "OIDC"} only`,
      desc: "Require SSO for dashboard access.",
    },
    {
      value: "both",
      title: "Both",
      desc: "Allow password or SSO login.",
    },
  ]);
</script>

<div class="max-w-2xl mx-auto px-4 sm:px-0">
  <div class="flex flex-col gap-6">
    <!-- Local Mode Info -->
    <Card>
      <div class="flex flex-col sm:flex-row sm:items-center sm:justify-between gap-4 mb-4">
        <div class="flex items-center gap-3 sm:gap-4">
          <div class="size-10 sm:size-12 rounded-lg bg-green-500/10 text-green-500 flex items-center justify-center shrink-0">
            <span class="material-symbols-outlined text-xl sm:text-2xl">computer</span>
          </div>
          <div>
            <h2 class="text-lg sm:text-xl font-semibold">Local Mode</h2>
            <p class="text-sm text-text-muted">Running on your machine</p>
          </div>
        </div>
        <div class="inline-flex p-1 rounded-full lg-inset w-full sm:w-auto">
          {#each ["light", "dark", "system"] as option (option)}
            <button
              type="button"
              aria-pressed={themeState.theme === option}
              onclick={() => themeState.setTheme(option)}
              class={cn(
                "flex items-center justify-center gap-1 sm:gap-1.5 px-2 sm:px-3 py-1.5 rounded-full font-medium transition-all flex-1 sm:flex-initial",
                themeState.theme === option
                  ? "bg-[#e56a4a] text-white shadow-sm"
                  : "text-text-muted hover:text-text-main"
              )}
            >
              <span class="material-symbols-outlined text-[18px]">
                {option === "light" ? "light_mode" : option === "dark" ? "dark_mode" : "contrast"}
              </span>
              <span class="capitalize text-xs sm:text-sm">{option}</span>
            </button>
          {/each}
        </div>
      </div>
      <div class="flex flex-col gap-3 pt-4 border-t border-border">
        <div class="flex flex-col sm:flex-row sm:items-center sm:justify-between p-3 rounded-lg bg-bg border border-border gap-2">
          <div>
            <p class="font-medium text-sm sm:text-base">Database Location</p>
            <p class="text-xs sm:text-sm text-text-muted font-mono break-all">~/.9router/db/data.sqlite</p>
          </div>
        </div>
        <div class="flex flex-col sm:flex-row gap-2">
          <Button
            variant="secondary"
            icon="download"
            onClick={() => (dbAuth = { open: true, mode: "export", password: "" })}
            loading={dbLoading}
            className="w-full sm:w-auto"
          >
            Download Backup
          </Button>
          <Button
            variant="outline"
            icon="upload"
            onClick={() => importFileEl?.click()}
            disabled={dbLoading}
            className="w-full sm:w-auto"
          >
            Import Backup
          </Button>
          <input
            bind:this={importFileEl}
            type="file"
            accept="application/json,.json"
            class="hidden"
            onchange={handleImportDatabase}
          />
        </div>
        {#if dbStatus.message}
          <p class={`text-sm ${dbStatus.type === "error" ? "text-red-500" : "text-green-600 dark:text-green-400"}`}>
            {dbStatus.message}
          </p>
        {/if}
      </div>
    </Card>

    <!-- Language -->
    <Card>
      <div class="flex items-center gap-3 mb-4">
        <div class="size-10 rounded-lg bg-blue-500/10 text-blue-500 flex items-center justify-center shrink-0">
          <span class="material-symbols-outlined text-[20px]">language</span>
        </div>
        <h3 class="text-base sm:text-lg font-semibold">Language</h3>
      </div>
      <button
        type="button"
        onclick={() => (langOpen = true)}
        class="flex items-center justify-between w-full p-3 rounded-lg bg-bg border border-border hover:border-brand-500/50 transition-colors"
        data-i18n-skip="true"
      >
        <span class="text-sm text-text-muted">Display language</span>
        <span class="text-2xl">{LOCALE_FLAGS[locale] || "🌐"}</span>
      </button>
    </Card>

    <!-- Security -->
    <Card>
      <div class="flex items-center gap-3 mb-4">
        <div class="p-2 rounded-lg bg-brand-500/10 text-primary shrink-0">
          <span class="material-symbols-outlined text-[20px]">shield</span>
        </div>
        <h3 class="text-base sm:text-lg font-semibold">Security</h3>
      </div>
      <div class="flex flex-col gap-4">
        <div class="flex items-start sm:items-center justify-between gap-4">
          <div class="flex-1 min-w-0">
            <p class="font-medium text-sm sm:text-base">Require login</p>
            <p class="text-xs sm:text-sm text-text-muted">
              When ON, dashboard requires password. When OFF, access without login.
            </p>
          </div>
          <Toggle
            checked={settings.requireLogin === true}
            onChange={() => updateRequireLogin(!settings.requireLogin)}
            disabled={loading}
          />
        </div>
        {#if settings.requireLogin === true}
          <form onsubmit={handlePasswordChange} class="flex flex-col gap-4 pt-4 border-t border-border/50">
            {#if settings.hasPassword}
              <div class="flex flex-col gap-2">
                <!-- svelte-ignore a11y_label_has_associated_control -->
                <label class="text-xs sm:text-sm font-medium">Current Password</label>
                <Input
                  type="password"
                  placeholder="Enter current password"
                  value={passwords.current}
                  onChange={(e) => (passwords = { ...passwords, current: e.target.value })}
                  required
                />
              </div>
            {/if}
            <div class="grid grid-cols-1 sm:grid-cols-2 gap-4">
              <div class="flex flex-col gap-2">
                <!-- svelte-ignore a11y_label_has_associated_control -->
                <label class="text-xs sm:text-sm font-medium">New Password</label>
                <Input
                  type="password"
                  placeholder="Enter new password"
                  value={passwords.new}
                  onChange={(e) => (passwords = { ...passwords, new: e.target.value })}
                  required
                />
              </div>
              <div class="flex flex-col gap-2">
                <!-- svelte-ignore a11y_label_has_associated_control -->
                <label class="text-xs sm:text-sm font-medium">Confirm New Password</label>
                <Input
                  type="password"
                  placeholder="Confirm new password"
                  value={passwords.confirm}
                  onChange={(e) => (passwords = { ...passwords, confirm: e.target.value })}
                  required
                />
              </div>
            </div>

            {#if passStatus.message}
              <p class={`text-xs sm:text-sm ${passStatus.type === "error" ? "text-red-500" : "text-green-500"}`}>
                {passStatus.message}
              </p>
            {/if}

            <div class="pt-2">
              <Button type="submit" variant="primary" loading={passLoading} className="w-full sm:w-auto">
                {settings.hasPassword ? "Update Password" : "Set Password"}
              </Button>
            </div>
          </form>
        {/if}
      </div>
    </Card>

    <!-- Single Sign-On (SSO) -->
    <Card>
      <button
        type="button"
        onclick={() => (oidcExpanded = !oidcExpanded)}
        class="w-full flex items-center gap-3 text-left"
      >
        <div class="p-2 rounded-lg bg-indigo-500/10 text-indigo-500 shrink-0">
          <span class="material-symbols-outlined text-[20px]">lock_open</span>
        </div>
        <div class="flex-1 min-w-0">
          <h3 class="text-base sm:text-lg font-semibold">Single Sign-On (SSO)</h3>
          <p class="text-xs text-text-muted">
            {settings.authMode === "sso" || settings.authMode === "oidc" || settings.authMode === "saml"
              ? `${settings.ssoType === "saml" ? "SAML 2.0" : "OIDC"} SSO active`
              : settings.authMode === "both"
                ? `Password + ${settings.ssoType === "saml" ? "SAML 2.0" : "OIDC"} active`
                : "Optional SSO via Okta, Entra ID, Keycloak, or OIDC"}
          </p>
        </div>
        <span class="material-symbols-outlined text-text-muted shrink-0">
          {oidcExpanded ? "expand_less" : "expand_more"}
        </span>
      </button>
      {#if oidcExpanded}
        <div class="flex flex-col gap-4 mt-4">
          <p class="text-xs sm:text-sm text-text-muted">
            Configure enterprise Single Sign-On (SSO) for dashboard access using SAML 2.0 or OIDC.
          </p>

          <!-- SSO Protocol Switcher Tabs -->
          <div class="flex flex-col gap-2">
            <!-- svelte-ignore a11y_label_has_associated_control -->
            <label class="font-medium text-sm sm:text-base">SSO Protocol</label>
            <div class="flex p-1 rounded-full lg-inset">
              <button
                type="button"
                aria-pressed={ssoTypeTab === "saml"}
                onclick={() => (ssoTypeTab = "saml")}
                class={cn(
                  "flex-1 py-1.5 px-3 rounded-full font-medium text-xs sm:text-sm transition-all text-center",
                  ssoTypeTab === "saml"
                    ? "bg-[#e56a4a] text-white shadow-sm"
                    : "text-text-muted hover:text-text-main"
                )}
              >
                SAML 2.0
              </button>
              <button
                type="button"
                aria-pressed={ssoTypeTab === "oidc"}
                onclick={() => (ssoTypeTab = "oidc")}
                class={cn(
                  "flex-1 py-1.5 px-3 rounded-full font-medium text-xs sm:text-sm transition-all text-center",
                  ssoTypeTab === "oidc"
                    ? "bg-[#e56a4a] text-white shadow-sm"
                    : "text-text-muted hover:text-text-main"
                )}
              >
                OIDC
              </button>
            </div>
          </div>

          <!-- Auth Mode selection -->
          <div class="flex flex-col gap-2">
            <!-- svelte-ignore a11y_label_has_associated_control -->
            <label class="font-medium text-sm sm:text-base">Auth Mode</label>
            <div class="grid grid-cols-1 sm:grid-cols-3 gap-2">
              {#each authModeOptions as option (option.value)}
                {@const currentMode = oidcForm.authMode}
                {@const active =
                  option.value === "password"
                    ? currentMode === "password"
                    : option.value === "sso"
                      ? currentMode === "sso" || currentMode === "saml" || currentMode === "oidc"
                      : currentMode === "both"}
                <button
                  type="button"
                  onclick={() => updateOidcForm("authMode", option.value)}
                  class={cn(
                    "text-left rounded-lg border p-3 transition-colors",
                    active
                      ? "border-brand-500 bg-brand-500/5"
                      : "border-border bg-bg hover:bg-black/5 dark:hover:bg-white/5"
                  )}
                  disabled={loading || oidcLoading || samlLoading}
                >
                  <p class="font-medium text-sm sm:text-base">{option.title}</p>
                  <p class="text-xs sm:text-sm text-text-muted mt-1">{option.desc}</p>
                </button>
              {/each}
            </div>
          </div>

          {#if ssoTypeTab === "saml"}
            <!-- SAML Configuration Panel -->
            <div class="flex flex-col gap-4 pt-2 border-t border-border/50">
              <!-- IdP Setup Guidelines Banner & Collapsible Drawer -->
              <div class="rounded-lg border border-border bg-bg/80 overflow-hidden">
                <button
                  type="button"
                  onclick={() => (showSamlGuide = !showSamlGuide)}
                  class="w-full p-3 flex items-center justify-between gap-2 text-left hover:bg-surface/50 transition-colors"
                >
                  <div class="flex items-center gap-2">
                    <span class="material-symbols-outlined text-primary text-lg">menu_book</span>
                    <div>
                      <p class="font-semibold text-xs sm:text-sm text-text-main">
                        IdP Setup Guidelines & Provider Configuration Instructions
                      </p>
                      <p class="text-[11px] text-text-muted">
                        Click to view setup steps for AWS IAM Identity Center, Okta, Entra ID, Keycloak, & Authentik
                      </p>
                    </div>
                  </div>
                  <span
                    class="material-symbols-outlined text-text-muted transition-transform text-lg"
                    style:transform={showSamlGuide ? "rotate(180deg)" : "none"}
                  >
                    expand_more
                  </span>
                </button>

                {#if showSamlGuide}
                  <div class="p-4 border-t border-border bg-surface/30 text-xs text-text-main flex flex-col gap-3">
                    <div class="p-2.5 rounded border border-brand-500/20 bg-brand-500/5 text-primary text-xs">
                      <p class="font-semibold mb-1">🔑 Required Service Provider (SP) Values for your IdP Setup:</p>
                      <ul class="list-disc pl-4 space-y-1 font-mono text-[11px]">
                        <li>
                          <b>Assertion Consumer Service (ACS) URL:</b>{" "}
                          <code class="bg-bg px-1 py-0.5 rounded break-all">{samlAcsUrl}</code>
                        </li>
                        <li>
                          <b>SP Entity ID / Audience URI:</b>{" "}
                          <code class="bg-bg px-1 py-0.5 rounded break-all">{samlForm.samlIssuer || "urn:9router:sp"}</code>
                        </li>
                        <li>
                          <b>NameID Format:</b>{" "}
                          <code class="bg-bg px-1 py-0.5 rounded">EmailAddress</code> or <code class="bg-bg px-1 py-0.5 rounded">Unspecified</code>
                        </li>
                      </ul>
                    </div>

                    <div class="grid grid-cols-1 md:grid-cols-2 gap-3 pt-1">
                      <div class="p-3 rounded border border-border bg-bg/50 flex flex-col gap-1.5">
                        <p class="font-semibold text-text-main flex items-center gap-1.5">
                          <span>☁️</span> AWS IAM Identity Center
                        </p>
                        <ol class="list-decimal pl-4 text-text-muted space-y-1">
                          <li>Applications → <b>Add application</b> → Select <b>Add custom SAML 2.0 application</b>.</li>
                          <li>Set <b>Application ACS URL</b> to <code class="text-text-main font-mono">{samlAcsUrl}</code>.</li>
                          <li>Set <b>Application SAML audience</b> to <code class="text-text-main font-mono">{samlForm.samlIssuer || "urn:9router:sp"}</code>.</li>
                          <li>Under <i>Attribute mappings</i>, map <code class="text-text-main font-mono">Subject</code> or <code class="text-text-main font-mono">email</code> to <code class="text-text-main font-mono">{"${user:email}"}</code>.</li>
                          <li>Download <b>IAM Identity Center SAML metadata XML</b> file and use 1-Click Import below!</li>
                        </ol>
                      </div>

                      <div class="p-3 rounded border border-border bg-bg/50 flex flex-col gap-1.5">
                        <p class="font-semibold text-text-main flex items-center gap-1.5">
                          <span>🔷</span> Microsoft Entra ID (Azure AD)
                        </p>
                        <ol class="list-decimal pl-4 text-text-muted space-y-1">
                          <li>Enterprise Applications → <b>New application</b> → <b>Create your own application</b>.</li>
                          <li>Select <b>Single sign-on</b> → <b>SAML</b>.</li>
                          <li><b>Identifier (Entity ID):</b> <code class="text-text-main font-mono">{samlForm.samlIssuer || "urn:9router:sp"}</code></li>
                          <li><b>Reply URL (ACS):</b> <code class="text-text-main font-mono">{samlAcsUrl}</code></li>
                          <li>Download <b>Federation Metadata XML</b> and import or copy X.509 Certificate.</li>
                        </ol>
                      </div>

                      <div class="p-3 rounded border border-border bg-bg/50 flex flex-col gap-1.5">
                        <p class="font-semibold text-text-main flex items-center gap-1.5">
                          <span>🟢</span> Okta / Auth0
                        </p>
                        <ol class="list-decimal pl-4 text-text-muted space-y-1">
                          <li>Applications → <b>Create App Integration</b> → Select <b>SAML 2.0</b>.</li>
                          <li><b>Single Sign-On URL:</b> <code class="text-text-main font-mono">{samlAcsUrl}</code></li>
                          <li><b>Audience URI (SP Entity ID):</b> <code class="text-text-main font-mono">{samlForm.samlIssuer || "urn:9router:sp"}</code></li>
                          <li>Name ID format: <i>EmailAddress</i>.</li>
                          <li>Download Identity Provider metadata XML or copy the X.509 cert.</li>
                        </ol>
                      </div>

                      <div class="p-3 rounded border border-border bg-bg/50 flex flex-col gap-1.5">
                        <p class="font-semibold text-text-main flex items-center gap-1.5">
                          <span>🛡️</span> Keycloak / Authentik
                        </p>
                        <ol class="list-decimal pl-4 text-text-muted space-y-1">
                          <li>Clients → <b>Create client</b> → Select <b>SAML</b>.</li>
                          <li><b>Client ID:</b> <code class="text-text-main font-mono">{samlForm.samlIssuer || "urn:9router:sp"}</code></li>
                          <li><b>Master SAML Processing URL:</b> <code class="text-text-main font-mono">{samlAcsUrl}</code></li>
                          <li>Export SAML Descriptor XML or copy IDP Certificate PEM.</li>
                        </ol>
                      </div>
                    </div>
                  </div>
                {/if}
              </div>

              <!-- Quick Import Card -->
              <div class="p-3 rounded-lg border border-dashed border-brand-500/40 bg-brand-500/5 flex flex-col sm:flex-row sm:items-center justify-between gap-3">
                <div>
                  <p class="font-medium text-sm text-text-main">1-Click IdP Metadata XML Import</p>
                  <p class="text-xs text-text-muted">Auto-fill SSO URL, Issuer & Cert from XML metadata</p>
                </div>
                <Button
                  type="button"
                  variant="outline"
                  size="sm"
                  icon="upload_file"
                  onClick={() => idpMetadataFileEl?.click()}
                >
                  Upload Metadata XML
                </Button>
                <input
                  bind:this={idpMetadataFileEl}
                  type="file"
                  accept=".xml,application/xml,text/xml"
                  class="hidden"
                  onchange={handleIdpMetadataUpload}
                />
              </div>

              <div class="grid grid-cols-1 gap-4">
                <div class="flex flex-col gap-2">
                  <!-- svelte-ignore a11y_label_has_associated_control -->
                  <label class="font-medium text-sm sm:text-base">Single Sign-On Service URL (samlEntryPoint)</label>
                  <Input
                    placeholder="https://idp.example.com/app/saml/sso/..."
                    value={samlForm.samlEntryPoint}
                    onChange={(e) => updateSamlForm("samlEntryPoint", e.target.value)}
                    disabled={loading || samlLoading}
                  />
                </div>

                <div class="flex flex-col gap-2">
                  <!-- svelte-ignore a11y_label_has_associated_control -->
                  <label class="font-medium text-sm sm:text-base">SP Entity ID / Audience (samlIssuer)</label>
                  <Input
                    placeholder="urn:9router:sp"
                    value={samlForm.samlIssuer}
                    onChange={(e) => updateSamlForm("samlIssuer", e.target.value)}
                    disabled={loading || samlLoading}
                  />
                </div>

                <div class="flex flex-col gap-2">
                  <div class="flex items-center justify-between">
                    <!-- svelte-ignore a11y_label_has_associated_control -->
                    <label class="font-medium text-sm sm:text-base">IdP X.509 Certificate (samlCert)</label>
                    <Button
                      type="button"
                      variant="outline"
                      size="sm"
                      icon="file_upload"
                      onClick={() => certFileEl?.click()}
                    >
                      Upload Certificate
                    </Button>
                    <input
                      bind:this={certFileEl}
                      type="file"
                      accept=".crt,.pem,.cer,text/plain"
                      class="hidden"
                      onchange={handleCertFileUpload}
                    />
                  </div>
                  <textarea
                    rows={4}
                    placeholder={"-----BEGIN CERTIFICATE-----\nMIIC...\n-----END CERTIFICATE-----"}
                    value={samlForm.samlCert}
                    oninput={(e) => updateSamlForm("samlCert", e.target.value)}
                    class="w-full p-2.5 rounded-lg border border-border bg-bg text-xs font-mono text-text-main focus:outline-none focus:border-primary"
                    disabled={loading || samlLoading}
                  ></textarea>
                  <p class="text-xs text-text-muted">Paste raw Base64 certificate or PEM block.</p>
                </div>

                <div class="grid grid-cols-1 sm:grid-cols-3 gap-4">
                  <div class="flex flex-col gap-2">
                    <!-- svelte-ignore a11y_label_has_associated_control -->
                    <label class="font-medium text-sm sm:text-base">Login Button Label</label>
                    <Input
                      placeholder="Sign in with SAML SSO"
                      value={samlForm.samlLoginLabel}
                      onChange={(e) => updateSamlForm("samlLoginLabel", e.target.value)}
                      disabled={loading || samlLoading}
                    />
                  </div>

                  <div class="flex flex-col gap-2">
                    <!-- svelte-ignore a11y_label_has_associated_control -->
                    <label class="font-medium text-sm sm:text-base">Email Claim Attribute</label>
                    <Input
                      placeholder="email"
                      value={samlForm.samlAttributeEmail}
                      onChange={(e) => updateSamlForm("samlAttributeEmail", e.target.value)}
                      disabled={loading || samlLoading}
                    />
                  </div>

                  <div class="flex flex-col gap-2">
                    <!-- svelte-ignore a11y_label_has_associated_control -->
                    <label class="font-medium text-sm sm:text-base">Display Name Claim</label>
                    <Input
                      placeholder="name"
                      value={samlForm.samlAttributeName}
                      onChange={(e) => updateSamlForm("samlAttributeName", e.target.value)}
                      disabled={loading || samlLoading}
                    />
                  </div>
                </div>
              </div>

              <div class="flex flex-col gap-2 p-3 rounded-lg border border-border bg-bg text-xs sm:text-sm text-text-muted">
                <div class="flex items-center justify-between gap-2">
                  <div>
                    <p class="font-medium text-text-main">ACS Callback URL</p>
                    <code class="block break-all font-mono text-xs">{samlAcsUrl}</code>
                  </div>
                  <Button
                    type="button"
                    variant="outline"
                    size="sm"
                    icon="content_copy"
                    onClick={() => {
                      navigator.clipboard.writeText(samlAcsUrl);
                      samlStatus = { type: "success", message: "ACS URL copied to clipboard!" };
                    }}
                  >
                    Copy
                  </Button>
                </div>
                <div class="flex items-center justify-between gap-2 pt-2 border-t border-border/50">
                  <div>
                    <p class="font-medium text-text-main">SP XML Metadata</p>
                    <code class="block break-all font-mono text-xs">{samlMetadataUrl}</code>
                  </div>
                  <a
                    href={samlMetadataUrl}
                    target="_blank"
                    rel="noopener noreferrer"
                    download="9router-sp-metadata.xml"
                    class="inline-flex items-center gap-1 text-xs font-medium text-primary hover:underline"
                  >
                    <span class="material-symbols-outlined text-[16px]">download</span>
                    Download XML
                  </a>
                </div>
              </div>

              <div class="flex flex-col sm:flex-row gap-2 pt-2 border-t border-border/50">
                <Button
                  type="button"
                  variant="primary"
                  loading={samlLoading}
                  onClick={() => saveSamlSettings(oidcForm.authMode)}
                  className="w-full sm:w-auto"
                >
                  Save SAML settings
                </Button>
                <Button
                  type="button"
                  variant="outline"
                  loading={samlTestLoading}
                  onClick={testSamlConnection}
                  className="w-full sm:w-auto"
                >
                  Test SAML settings
                </Button>
              </div>

              {#if samlTestStatus.message}
                <p class={`text-xs sm:text-sm ${samlTestStatus.type === "error" ? "text-red-500" : "text-green-500"}`}>
                  {samlTestStatus.message}
                </p>
              {/if}

              {#if samlStatus.message}
                <p class={`text-xs sm:text-sm ${samlStatus.type === "error" ? "text-red-500" : "text-green-500"}`}>
                  {samlStatus.message}
                </p>
              {/if}
            </div>
          {:else}
            <!-- OIDC Panel -->
            <div class="flex flex-col gap-4 pt-2 border-t border-border/50">
              <div class="grid grid-cols-1 gap-4">
                <div class="flex flex-col gap-2">
                  <!-- svelte-ignore a11y_label_has_associated_control -->
                  <label class="font-medium text-sm sm:text-base">Issuer URL</label>
                  <Input
                    placeholder="https://auth.example.com/application/o/9router/"
                    value={oidcForm.oidcIssuerUrl}
                    onChange={(e) => updateOidcForm("oidcIssuerUrl", e.target.value)}
                    disabled={loading || oidcLoading}
                  />
                </div>

                <div class="flex flex-col gap-2">
                  <!-- svelte-ignore a11y_label_has_associated_control -->
                  <label class="font-medium text-sm sm:text-base">Client ID</label>
                  <Input
                    placeholder="9router-dashboard"
                    value={oidcForm.oidcClientId}
                    onChange={(e) => updateOidcForm("oidcClientId", e.target.value)}
                    disabled={loading || oidcLoading}
                  />
                </div>

                <div class="flex flex-col gap-2">
                  <!-- svelte-ignore a11y_label_has_associated_control -->
                  <label class="font-medium text-sm sm:text-base">Client Secret</label>
                  <Input
                    type="password"
                    placeholder="Leave blank to keep existing secret"
                    value={oidcClientSecret}
                    onChange={(e) => (oidcClientSecret = e.target.value)}
                    disabled={loading || oidcLoading}
                  />
                  <p class="text-xs sm:text-sm text-text-muted">This value is write-only after saving.</p>
                </div>

                <div class="flex flex-col gap-2">
                  <!-- svelte-ignore a11y_label_has_associated_control -->
                  <label class="font-medium text-sm sm:text-base">Scopes</label>
                  <Input
                    placeholder="openid profile email"
                    value={oidcForm.oidcScopes}
                    onChange={(e) => updateOidcForm("oidcScopes", e.target.value)}
                    disabled={loading || oidcLoading}
                  />
                </div>

                <div class="flex flex-col gap-2">
                  <!-- svelte-ignore a11y_label_has_associated_control -->
                  <label class="font-medium text-sm sm:text-base">Login Button Label</label>
                  <Input
                    placeholder="Sign in with OIDC"
                    value={oidcForm.oidcLoginLabel}
                    onChange={(e) => updateOidcForm("oidcLoginLabel", e.target.value)}
                    disabled={loading || oidcLoading}
                  />
                </div>
              </div>

              <div class="rounded-lg border border-border bg-bg p-3 text-xs sm:text-sm text-text-muted">
                <p class="font-medium text-text-main mb-1">Redirect URI</p>
                <code class="block break-all font-mono">{oidcRedirectUri}</code>
              </div>

              <div class="flex flex-col sm:flex-row gap-2 pt-2 border-t border-border/50">
                <Button type="button" variant="primary" loading={oidcLoading} onClick={() => saveOidcSettings()} className="w-full sm:w-auto">
                  Save OIDC settings
                </Button>
                <Button type="button" variant="outline" loading={oidcTestLoading} onClick={testOidcConnection} className="w-full sm:w-auto">
                  Test connection
                </Button>
              </div>

              {#if oidcTestStatus.message}
                <p class={`text-xs sm:text-sm ${oidcTestStatus.type === "error" ? "text-red-500" : "text-green-500"}`}>
                  {oidcTestStatus.message}
                </p>
              {/if}

              {#if oidcStatus.message}
                <p class={`text-xs sm:text-sm ${oidcStatus.type === "error" ? "text-red-500" : "text-green-500"}`}>
                  {oidcStatus.message}
                </p>
              {/if}
            </div>
          {/if}

          {#if settings.authMode === "oidc" || settings.authMode === "saml" || settings.authMode === "sso"}
            <p class="text-xs sm:text-sm text-amber-600 dark:text-amber-400">
              SSO login ({settings.ssoType === "saml" ? "SAML 2.0" : "OIDC"}) is currently active. Password login is disabled until you switch back.
            </p>
          {/if}

          {#if settings.authMode === "both"}
            <p class="text-xs sm:text-sm text-amber-600 dark:text-amber-400">
              Password and SSO login ({settings.ssoType === "saml" ? "SAML 2.0" : "OIDC"}) are both active.
            </p>
          {/if}
        </div>
      {/if}
    </Card>

    <!-- Routing Preferences -->
    <Card>
      <div class="flex items-center gap-3 mb-4">
        <div class="p-2 rounded-lg bg-blue-500/10 text-blue-500 shrink-0">
          <span class="material-symbols-outlined text-[20px]">route</span>
        </div>
        <h3 class="text-base sm:text-lg font-semibold">Routing Strategy</h3>
      </div>
      <div class="flex flex-col gap-4">
        <div class="flex items-start sm:items-center justify-between gap-4">
          <div class="flex-1 min-w-0">
            <p class="font-medium text-sm sm:text-base">Round Robin</p>
            <p class="text-xs sm:text-sm text-text-muted">
              Cycle through accounts to distribute load
            </p>
          </div>
          <Toggle
            checked={settings.fallbackStrategy === "round-robin"}
            onChange={() => updateFallbackStrategy(settings.fallbackStrategy === "round-robin" ? "fill-first" : "round-robin")}
            disabled={loading}
          />
        </div>

        <!-- Sticky Round Robin Limit -->
        {#if settings.fallbackStrategy === "round-robin"}
          <div class="flex items-start sm:items-center justify-between gap-4 pt-2 border-t border-border/50">
            <div class="flex-1 min-w-0">
              <p class="font-medium text-sm sm:text-base">Sticky Limit</p>
              <p class="text-xs sm:text-sm text-text-muted">
                Calls per account before switching
              </p>
            </div>
            <Input
              type="number"
              min="1"
              max="10"
              value={settings.stickyRoundRobinLimit || 3}
              onChange={(e) => updateStickyLimit(e.target.value)}
              disabled={loading}
              className="w-16 sm:w-20 text-center shrink-0"
            />
          </div>
        {/if}

        <!-- Combo Round Robin -->
        <div class="flex items-start sm:items-center justify-between gap-4 pt-4 border-t border-border/50">
          <div class="flex-1 min-w-0">
            <p class="font-medium text-sm sm:text-base">Combo Round Robin</p>
            <p class="text-xs sm:text-sm text-text-muted">
              Cycle through providers in combos instead of always starting with first
            </p>
          </div>
          <Toggle
            checked={settings.comboStrategy === "round-robin"}
            onChange={() => updateComboStrategy(settings.comboStrategy === "round-robin" ? "fallback" : "round-robin")}
            disabled={loading}
          />
        </div>

        <!-- Combo Sticky Round Robin Limit -->
        {#if settings.comboStrategy === "round-robin"}
          <div class="flex items-center justify-between pt-2 border-t border-border/50">
            <div>
              <p class="font-medium">Combo Sticky Limit</p>
              <p class="text-sm text-text-muted">
                Calls per combo model before switching
              </p>
            </div>
            <Input
              type="number"
              min="1"
              max="100"
              value={settings.comboStickyRoundRobinLimit || 1}
              onChange={(e) => updateComboStickyLimit(e.target.value)}
              disabled={loading}
              className="w-20 text-center"
            />
          </div>
        {/if}

        <p class="text-xs text-text-muted italic pt-2 border-t border-border/50">
          {settings.fallbackStrategy === "round-robin"
            ? `Currently distributing requests across all available accounts with ${settings.stickyRoundRobinLimit || 3} calls per account.`
            : "Currently using accounts in priority order (Fill First)."}
          {settings.comboStrategy === "round-robin"
            ? ` Combos rotate after ${settings.comboStickyRoundRobinLimit || 1} call${(settings.comboStickyRoundRobinLimit || 1) === 1 ? "" : "s"} per model.`
            : " Combos always start with their first model."}
        </p>
      </div>
    </Card>

    <!-- Network -->
    <Card>
      <div class="flex items-center gap-3 mb-4">
        <div class="p-2 rounded-lg bg-purple-500/10 text-purple-500 shrink-0">
          <span class="material-symbols-outlined text-[20px]">wifi</span>
        </div>
        <h3 class="text-base sm:text-lg font-semibold">Network</h3>
      </div>

      <div class="flex flex-col gap-4">
        <div class="flex items-start sm:items-center justify-between gap-4">
          <div class="flex-1 min-w-0">
            <p class="font-medium text-sm sm:text-base">Outbound Proxy</p>
            <p class="text-xs sm:text-sm text-text-muted">Enable proxy for OAuth + provider outbound requests.</p>
          </div>
          <Toggle
            checked={settings.outboundProxyEnabled === true}
            onChange={() => updateOutboundProxyEnabled(!(settings.outboundProxyEnabled === true))}
            disabled={loading || proxyLoading}
          />
        </div>

        {#if settings.outboundProxyEnabled === true}
          <form onsubmit={updateOutboundProxy} class="flex flex-col gap-4 pt-2 border-t border-border/50">
            <div class="flex flex-col gap-2">
              <!-- svelte-ignore a11y_label_has_associated_control -->
              <label class="font-medium text-sm sm:text-base">Proxy URL</label>
              <Input
                placeholder="http://127.0.0.1:7897"
                value={proxyForm.outboundProxyUrl}
                onChange={(e) => (proxyForm = { ...proxyForm, outboundProxyUrl: e.target.value })}
                disabled={loading || proxyLoading}
              />
              <p class="text-xs sm:text-sm text-text-muted">Leave empty to inherit existing env proxy (if any).</p>
            </div>

            <div class="flex flex-col gap-2 pt-2 border-t border-border/50">
              <!-- svelte-ignore a11y_label_has_associated_control -->
              <label class="font-medium text-sm sm:text-base">No Proxy</label>
              <Input
                placeholder="localhost,127.0.0.1"
                value={proxyForm.outboundNoProxy}
                onChange={(e) => (proxyForm = { ...proxyForm, outboundNoProxy: e.target.value })}
                disabled={loading || proxyLoading}
              />
              <p class="text-xs sm:text-sm text-text-muted">Comma-separated hostnames/domains to bypass the proxy.</p>
            </div>

            <div class="pt-2 border-t border-border/50 flex flex-col sm:flex-row items-stretch sm:items-center gap-2">
              <Button
                type="button"
                variant="secondary"
                loading={proxyTestLoading}
                disabled={loading || proxyLoading}
                onClick={testOutboundProxy}
                className="w-full sm:w-auto"
              >
                Test proxy URL
              </Button>
              <Button type="submit" variant="primary" loading={proxyLoading} className="w-full sm:w-auto">
                Apply
              </Button>
            </div>
          </form>
        {/if}

        {#if proxyStatus.message}
          <p class={`text-xs sm:text-sm ${proxyStatus.type === "error" ? "text-red-500" : "text-green-500"} pt-2 border-t border-border/50`}>
            {proxyStatus.message}
          </p>
        {/if}
      </div>
    </Card>

    <!-- Observability Settings -->
    <Card>
      <div class="flex items-center gap-3 mb-4">
        <div class="p-2 rounded-lg bg-orange-500/10 text-orange-500 shrink-0">
          <span class="material-symbols-outlined text-[20px]">monitoring</span>
        </div>
        <h3 class="text-base sm:text-lg font-semibold">Observability</h3>
      </div>
      <div class="flex items-start sm:items-center justify-between gap-4">
        <div class="flex-1 min-w-0">
          <p class="font-medium text-sm sm:text-base">Enable Observability</p>
          <p class="text-xs sm:text-sm text-text-muted">
            Record request details for inspection in the logs view
          </p>
        </div>
        <Toggle
          checked={observabilityEnabled}
          onChange={updateObservabilityEnabled}
          disabled={loading}
        />
      </div>
    </Card>

    <!-- Account actions -->
    <div class="flex flex-col sm:flex-row gap-2">
      <Button
        variant="outline"
        fullWidth
        icon="power_settings_new"
        onClick={() => (shutdownOpen = true)}
        className="text-red-500 border-red-200 hover:bg-red-50 hover:border-red-300"
      >
        Shutdown
      </Button>
      <Button
        variant="outline"
        fullWidth
        icon="logout"
        onClick={handleLogout}
      >
        Logout
      </Button>
    </div>

    <!-- App Info -->
    <div class="text-center text-xs sm:text-sm text-text-muted py-4">
      <p>{APP_CONFIG.name} v{APP_CONFIG.version}</p>
      <p class="mt-1">{isRemoteHost ? "Remote Mode" : "Local Mode - All data stored on your machine"}</p>
    </div>
  </div>

  <LanguageSwitcher
    hideTrigger
    isOpen={langOpen}
    onClose={(next) => {
      langOpen = false;
      locale = next;
    }}
  />
  <ConfirmModal
    isOpen={shutdownOpen}
    onClose={() => (shutdownOpen = false)}
    onConfirm={handleShutdown}
    title="Close Proxy"
    message="Are you sure you want to close the proxy server?"
    confirmText="Close"
    cancelText="Cancel"
    variant="danger"
    loading={isShuttingDown}
  />

  <Modal
    isOpen={dbAuth.open}
    onClose={() => (dbAuth = { open: false, mode: "", password: "" })}
    title="Confirm Password"
    size="sm"
  >
    {#snippet footer()}
      <Button variant="ghost" onClick={() => (dbAuth = { open: false, mode: "", password: "" })} disabled={dbLoading}>
        Cancel
      </Button>
      <Button variant="primary" onClick={handleDbAuthConfirm} loading={dbLoading} disabled={!dbAuth.password}>
        Confirm
      </Button>
    {/snippet}
    <p class="text-text-muted mb-3 text-sm">
      Enter your current password to {dbAuth.mode === "export" ? "export" : "import"} the database.
    </p>
    <Input
      type="password"
      value={dbAuth.password}
      onChange={(e) => (dbAuth = { ...dbAuth, password: e.target.value })}
      onkeydown={(e) => {
        if (e.key === "Enter" && dbAuth.password) handleDbAuthConfirm();
      }}
      placeholder="Current password"
      autofocus
    />
  </Modal>
</div>
