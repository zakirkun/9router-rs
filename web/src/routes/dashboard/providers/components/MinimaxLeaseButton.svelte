<script>
  import { Button } from "$lib/shared/components";
  import { translate } from "$lib/i18n/runtime";

  // "Use Desktop App" for MiniMax Code: creates a lease connection that borrows
  // the signed-in MiniMax Code desktop app's credentials over its local
  // named-pipe broker. No browser login, no stored refresh token — the desktop
  // app keeps owning token refresh, so the official CLI and 9router can share
  // the same subscription without their single-use refresh tokens fighting.
  let { providerId, onConnected = undefined, size = "sm" } = $props();

  let busy = $state(false);
  let error = $state("");

  const handleConnect = async () => {
    busy = true;
    error = "";
    try {
      const res = await fetch(`/api/oauth/${providerId}/lease-connect`, {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({}),
      });
      const data = await res.json().catch(() => ({}));
      if (!res.ok) {
        error = data.error || "Could not reach the MiniMax Code desktop app";
        return;
      }
      if (typeof onConnected === "function") onConnected();
    } catch (err) {
      error = err?.message || "Could not reach the MiniMax Code desktop app";
    } finally {
      busy = false;
    }
  };
</script>

<Button
  {size}
  icon="desktop_windows"
  variant="secondary"
  disabled={busy}
  onClick={handleConnect}
  title={translate("Borrow the signed-in MiniMax Code desktop app's login — no second sign-in, refresh stays with the desktop app")}
>
  {busy ? translate("Connecting...") : translate("Use Desktop App")}
</Button>
{#if error}
  <p class="w-full text-xs text-red-500 break-words">{error}</p>
{/if}
